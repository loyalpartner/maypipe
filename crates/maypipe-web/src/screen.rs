//! Understands what programs send through waypipe: pictures stay here and their changed parts are
//! sent to the page separately; everything else is passed on unchanged.
//!
//! Pictures do not travel with the Wayland messages, so frames can be skipped on slow networks.
//! Only when a window's size changes is the full picture sent first, followed by that commit.
//! Pictures for the page use the `PICTURE` message, which waypipe leaves unused: surface number,
//! width, height, flags, number of areas, each area (x, y, width, height), then the content.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
};

use bytes::{Buf, Bytes, BytesMut};
use tokio::time::Instant;

use crate::{
    picture::{Picture, Rect, Update},
    video::Encoder,
};

const PROTOCOL: u32 = 0;
const INJECT: u32 = 1;
const OPEN_FILE: u32 = 2;
const EXTEND_FILE: u32 = 3;
const OPEN_DMABUF: u32 = 4;
const FILL: u32 = 5;
const DIFF: u32 = 6;
const PICTURE: u32 = 31;

const OPAQUE: u32 = 1;
const VIDEO: u32 = 2;
/// The first frame of a new video stream
const KEY: u32 = 4;

const GREETING: usize = 16;
const ZSTD: u32 = 3;
const LEVEL: i32 = 3;
const XRGB8888: [u32; 2] = [1, u32::from_le_bytes(*b"XR24")];

/// At most this many pictures may be unacknowledged by the page; more would only add latency.
const MAX_IN_FLIGHT: usize = 4;
const MAX_BYTES_IN_FLIGHT: usize = 256 * 1024;
/// waypipe message lengths have only 27 bits.
const MAX_MESSAGE: usize = 1 << 27;

/// Messages from the page that are not meant for the program.
#[derive(Debug, PartialEq)]
pub enum Control {
    /// One picture has been shown
    Shown,
    /// Whether video can be played
    Video(bool),
    /// All pictures were lost, send them again
    Refresh,
    /// The page created a buffer at the program's request; the program's own data does not include
    /// its number
    Buffer { params: u32, buffer: u32 },
}

impl Control {
    pub fn parse(mut data: Bytes) -> Option<Self> {
        let kind = data.try_get_u32_le().ok()?;
        let mut word = || data.try_get_u32_le().ok();
        Some(match kind {
            1 => Self::Shown,
            2 => Self::Video(word()? != 0),
            3 => Self::Refresh,
            4 => Self::Buffer { params: word()?, buffer: word()? },
            _ => return None,
        })
    }
}

struct File {
    content: Vec<u8>,
    /// How many pools and buffers are using it
    users: usize,
}

#[derive(Clone, Copy)]
struct Buffer {
    file: i32,
    offset: usize,
    width: usize,
    height: usize,
    stride: usize,
    opaque: bool,
}

/// Only objects related to pictures are tracked.
enum Object {
    Registry,
    Compositor,
    Shm,
    Dmabuf,
    Pool { file: i32 },
    Params { file: i32, offset: usize, stride: usize, created: Option<(usize, usize, bool)> },
    Buffer(Buffer),
    Surface(Surface),
}

impl Object {
    fn picture(&mut self) -> Option<&mut Picture> {
        match self {
            Self::Surface(surface) => surface.picture.as_mut(),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Surface {
    /// The next commit switches to this buffer; 0 means stop showing anything
    attached: Option<u32>,
    picture: Option<Picture>,
}

pub struct Screen {
    input: BytesMut,
    greeted: bool,
    files: HashMap<i32, File>,
    /// Files received but not yet claimed by a Wayland message
    queue: VecDeque<i32>,
    objects: BTreeMap<u32, Object>,
    /// The surface whose picture was sent last
    last_sent: u32,
    /// Socket of the encoding service
    encoder: Option<PathBuf>,
    page_plays_video: bool,
    in_flight: VecDeque<usize>,
    compressor: zstd::bulk::Compressor<'static>,
}

impl Screen {
    pub fn new(encoder: Option<PathBuf>) -> io::Result<Self> {
        Ok(Self {
            input: BytesMut::new(),
            greeted: false,
            files: HashMap::new(),
            queue: VecDeque::new(),
            objects: BTreeMap::new(),
            last_sent: 0,
            encoder,
            page_plays_video: false,
            in_flight: VecDeque::new(),
            compressor: zstd::bulk::Compressor::new(LEVEL)?,
        })
    }

    /// Handles a chunk of data from the program and returns what must be passed on to the page
    /// right away.
    pub fn receive(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        self.input.extend_from_slice(data);
        let mut output = Vec::new();
        if !self.greeted {
            if self.input.len() < GREETING {
                return Ok(output);
            }
            if word(&self.input, 0)? >> 8 & 7 != ZSTD {
                return Err(invalid("the remote waypipe does not use zstd"));
            }
            output.extend_from_slice(&self.input.split_to(GREETING));
            self.greeted = true;
        }
        while let Ok(header) = word(&self.input, 0) {
            let length = (header >> 5) as usize;
            let padded = length.next_multiple_of(4);
            if length < 4 {
                return Err(invalid("wrong length of a waypipe message"));
            }
            if self.input.len() < padded {
                break;
            }
            let message = self.input.split_to(padded).freeze();
            self.handle(header & 31, &message[4..length], &message, &mut output)?;
        }
        Ok(output)
    }

    fn handle(&mut self, kind: u32, body: &[u8], message: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
        match kind {
            PROTOCOL => return self.protocol(body, output),
            INJECT => {
                for id in body.as_chunks::<4>().0 {
                    self.queue.push_back(word(id, 0)? as i32);
                }
            }
            OPEN_FILE | OPEN_DMABUF => {
                let content = vec![0; word(body, 1)? as usize];
                self.files.insert(word(body, 0)? as i32, File { content, users: 0 });
            }
            EXTEND_FILE => {
                if let Some(file) = self.files.get_mut(&(word(body, 0)? as i32)) {
                    file.content.resize(word(body, 1)? as usize, 0);
                }
            }
            FILL | DIFF => {
                if let Some(file) = self.files.get_mut(&(word(body, 0)? as i32)) {
                    let (a, b) = (word(body, 1)? as usize, word(body, 2)? as usize);
                    let compressed = body.get(12..).unwrap_or_default();
                    if kind == FILL {
                        fill(&mut file.content, compressed, a, b)?;
                    } else {
                        apply_diff(&mut file.content, compressed, a, b)?;
                    }
                }
                // The page does not need this content, but older versions of waypipe expect it to
                // count the messages it received. A few too many do no harm; too few do.
                push_message(output, kind, &[&body[..4]]);
                return Ok(());
            }
            _ => {}
        }
        output.extend_from_slice(message);
        Ok(())
    }

    /// A run of Wayland messages.
    fn protocol(&mut self, body: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
        let mut forwarded = 0;
        let mut at = 0;
        while at < body.len() {
            let length = (word(&body[at..], 1)? >> 16) as usize;
            let message = body.get(at..at + length).filter(|message| message.len() >= 8);
            let message = message.ok_or_else(|| invalid("wrong length of a Wayland message"))?;
            if let Some(picture) = self.request(message)? {
                if forwarded < at {
                    push_message(output, PROTOCOL, &[&body[forwarded..at]]);
                    forwarded = at;
                }
                self.in_flight.push_back(picture.len());
                output.extend(picture);
            }
            at += length;
        }
        push_message(output, PROTOCOL, &[&body[forwarded..]]);
        Ok(())
    }

    /// One Wayland request. If the window's size changed, returns the full picture, which must
    /// reach the page before this request.
    fn request(&mut self, message: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let id = word(message, 0)?;
        let header = word(message, 1)?;
        // waypipe borrows the top 5 bits of the opcode for the number of attached files.
        let opcode = header & 0x7ff;
        let files = header >> 11 & 31;
        let file = (0..files).map(|_| self.queue.pop_front()).last().flatten();
        let body = &message[8..];
        let arg = |index| word(body, index);
        let size = |index| arg(index).map(|value| value as usize);

        if id == 1 {
            if opcode == 1 {
                self.objects.insert(arg(0)?, Object::Registry);
            }
            return Ok(None);
        }
        match (self.objects.get_mut(&id), opcode) {
            (Some(Object::Registry), 0) => {
                let length = size(1)?;
                let name = body.get(8..(8 + length).saturating_sub(1)).unwrap_or_default();
                let object = match name {
                    b"wl_compositor" => Object::Compositor,
                    b"wl_shm" => Object::Shm,
                    b"zwp_linux_dmabuf_v1" => Object::Dmabuf,
                    _ => return Ok(None),
                };
                self.objects.insert(arg(3 + length.div_ceil(4))?, object);
            }
            (Some(Object::Compositor), 0) => {
                self.objects.insert(arg(0)?, Object::Surface(Surface::default()));
            }
            (Some(Object::Shm), 0) => {
                let file = file.ok_or_else(|| invalid("shared memory without a file"))?;
                self.hold(file);
                self.objects.insert(arg(0)?, Object::Pool { file });
            }
            (Some(Object::Pool { file }), 0) => {
                let buffer = Buffer {
                    file: *file,
                    offset: size(1)?,
                    width: size(2)?,
                    height: size(3)?,
                    stride: size(4)?,
                    opaque: XRGB8888.contains(&arg(5)?),
                };
                self.add_buffer(arg(0)?, buffer);
            }
            (Some(Object::Pool { .. }), 1) => self.remove(id),
            (Some(Object::Dmabuf), 1) => {
                let params = Object::Params { file: 0, offset: 0, stride: 0, created: None };
                self.objects.insert(arg(0)?, params);
            }
            (Some(Object::Params { file: added, offset, stride, .. }), 1) => {
                *added = file.ok_or_else(|| invalid("dmabuf without a file"))?;
                (*offset, *stride) = (size(1)?, size(2)?);
                let added = *added;
                self.hold(added);
            }
            (Some(Object::Params { created, .. }), 2) => {
                *created = Some((size(0)?, size(1)?, XRGB8888.contains(&arg(2)?)));
            }
            (Some(Object::Params { file, offset, stride, .. }), 3) => {
                let (file, offset, stride) = (*file, *offset, *stride);
                let (width, height, opaque) = (size(1)?, size(2)?, XRGB8888.contains(&arg(3)?));
                self.add_buffer(arg(0)?, Buffer { file, offset, width, height, stride, opaque });
            }
            (Some(Object::Shm), 1)
            | (Some(Object::Compositor), 2)
            | (Some(Object::Dmabuf | Object::Params { .. } | Object::Buffer(_) | Object::Surface(_)), 0) => {
                self.remove(id);
            }
            (Some(Object::Surface(surface)), 1) => surface.attached = Some(arg(0)?),
            (Some(Object::Surface(_)), 6) => return self.commit(id),
            _ => {}
        }
        Ok(None)
    }

    fn commit(&mut self, id: u32) -> io::Result<Option<Vec<u8>>> {
        let Some(Object::Surface(surface)) = self.objects.get_mut(&id) else { return Ok(None) };
        let Some(attached) = surface.attached.take() else { return Ok(None) };
        let mut picture = surface.picture.take();
        let Some(&Object::Buffer(buffer)) = self.objects.get(&attached) else { return Ok(None) };
        let source = self.files.get(&buffer.file).and_then(|file| buffer.content(&file.content));
        let source =
            source.ok_or_else(|| invalid("the picture has a wrong size or exceeds its shared memory"))?;
        let Buffer { width, height, stride, opaque, .. } = buffer;
        let now = Instant::now();
        let mut first = None;
        match &mut picture {
            Some(picture) if (picture.width, picture.height, picture.opaque) == (width, height, opaque) => {
                picture.update(source, stride, now);
            }
            _ => {
                let new = Picture::new(width, height, opaque, source, stride, now);
                first = Some(lossless(&mut self.compressor, id, &new, &[new.whole()])?);
                picture = Some(new);
            }
        }
        if let Some(Object::Surface(surface)) = self.objects.get_mut(&id) {
            surface.picture = picture;
        }
        Ok(first)
    }

    pub fn control(&mut self, control: Control) {
        match control {
            Control::Shown => _ = self.in_flight.pop_front(),
            Control::Video(playable) => self.page_plays_video = playable,
            Control::Refresh => {
                self.objects.values_mut().filter_map(Object::picture).for_each(Picture::forget_shown)
            }
            Control::Buffer { params, buffer } => {
                if let Some(&Object::Params {
                    file,
                    offset,
                    stride,
                    created: Some((width, height, opaque)),
                }) = self.objects.get(&params)
                {
                    self.add_buffer(buffer, Buffer { file, offset, width, height, stride, opaque });
                }
            }
        }
    }

    /// The next picture for the page, or else when to look again.
    pub async fn next(&mut self) -> io::Result<Result<Vec<u8>, Option<Instant>>> {
        let waiting = self.in_flight.iter().sum::<usize>();
        if self.in_flight.len() >= MAX_IN_FLIGHT || waiting >= MAX_BYTES_IN_FLIGHT {
            return Ok(Err(None));
        }
        let now = Instant::now();
        let mut later: Option<Instant> = None;
        // Start after the last one, so that a window that keeps changing does not take every turn.
        let after = self.objects.range(self.last_sent + 1..).chain(self.objects.range(..=self.last_sent));
        let surfaces: Vec<u32> =
            after.filter(|(_, object)| matches!(object, Object::Surface(_))).map(|(&id, _)| id).collect();
        for id in surfaces {
            let Some(picture) = self.objects.get_mut(&id).and_then(Object::picture) else { continue };
            let encoder = self.encoder.as_deref().filter(|_| self.page_plays_video);
            let message = loop {
                match picture.next(now, encoder.is_some()) {
                    Update::Nothing => break None,
                    Update::Later(at) => {
                        later = Some(later.map_or(at, |later| later.min(at)));
                        break None;
                    }
                    Update::Lossless(rects) => {
                        break Some(lossless(&mut self.compressor, id, picture, &rects)?)
                    }
                    Update::Video(rects) => match encode(picture, encoder).await {
                        Ok((frame, flags)) => break Some(message(id, picture, flags, &rects, &frame)),
                        Err(err) => {
                            eprintln!("video encoding: {err}; using lossless updates for now");
                            picture.video_failed(now);
                        }
                    },
                }
            };
            if let Some(message) = message {
                self.last_sent = id;
                self.in_flight.push_back(message.len());
                return Ok(Ok(message));
            }
        }
        Ok(Err(later))
    }

    fn add_buffer(&mut self, id: u32, buffer: Buffer) {
        self.hold(buffer.file);
        self.objects.insert(id, Object::Buffer(buffer));
    }

    fn hold(&mut self, file: i32) {
        if let Some(file) = self.files.get_mut(&file) {
            file.users += 1;
        }
    }

    /// Deletes an object, along with any file nobody uses any more.
    fn remove(&mut self, id: u32) {
        let file = match self.objects.remove(&id) {
            Some(
                Object::Pool { file } | Object::Params { file, .. } | Object::Buffer(Buffer { file, .. }),
            ) => file,
            _ => return,
        };
        if let Some(held) = self.files.get_mut(&file) {
            held.users = held.users.saturating_sub(1);
            if held.users == 0 {
                self.files.remove(&file);
            }
        }
    }
}

impl Buffer {
    fn content<'a>(&self, file: &'a [u8]) -> Option<&'a [u8]> {
        let row = self.width.checked_mul(4).filter(|&row| row > 0 && row <= self.stride)?;
        let length = self.stride.checked_mul(self.height.checked_sub(1)?)?.checked_add(row)?;
        file.get(self.offset..self.offset.checked_add(length)?)
    }
}

async fn encode(picture: &mut Picture, path: Option<&Path>) -> io::Result<(Vec<u8>, u32)> {
    let (mut encoder, flags) = match picture.encoder.take() {
        Some(encoder) => (encoder, VIDEO),
        None => {
            let path = path.ok_or(io::ErrorKind::NotFound)?;
            (Encoder::connect(path, picture.width, picture.height).await?, VIDEO | KEY)
        }
    };
    let frame = encoder.encode(&picture.pixels).await?;
    picture.encoder = Some(encoder);
    Ok((frame, flags))
}

fn lossless(
    compressor: &mut zstd::bulk::Compressor,
    id: u32,
    picture: &Picture,
    rects: &[Rect],
) -> io::Result<Vec<u8>> {
    let message = message(id, picture, 0, rects, &compressor.compress(&picture.copy(rects))?);
    if message.len() >= MAX_MESSAGE {
        return Err(invalid("the picture is too large"));
    }
    Ok(message)
}

fn message(id: u32, picture: &Picture, flags: u32, rects: &[Rect], content: &[u8]) -> Vec<u8> {
    let flags = flags | if picture.opaque { OPAQUE } else { 0 };
    let mut words = vec![id, picture.width as u32, picture.height as u32, flags, rects.len() as u32];
    words.extend(
        rects.iter().flat_map(|rect| [rect.x, rect.y, rect.width, rect.height].map(|value| value as u32)),
    );
    let words: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let mut output = Vec::new();
    push_message(&mut output, PICTURE, &[&words, content]);
    output
}

fn push_message(output: &mut Vec<u8>, kind: u32, parts: &[&[u8]]) {
    let length = 4 + parts.iter().map(|part| part.len()).sum::<usize>();
    output.reserve(length + 3);
    output.extend_from_slice(&((length as u32) << 5 | kind).to_le_bytes());
    parts.iter().for_each(|part| output.extend_from_slice(part));
    output.resize(output.len() + length.next_multiple_of(4) - length, 0);
}

fn fill(content: &mut [u8], compressed: &[u8], start: usize, end: usize) -> io::Result<()> {
    let target = content.get_mut(start..end).ok_or_else(|| invalid("the content exceeds the file"))?;
    if zstd::bulk::decompress_to_buffer(compressed, target)? != target.len() {
        return Err(invalid("wrong length after decompression"));
    }
    Ok(())
}

/// A diff consists of segments, each with start and end positions (in units of 4 bytes) and the new
/// content, followed by the tail of the file that does not fill a whole unit.
fn apply_diff(content: &mut [u8], compressed: &[u8], length: usize, trailing: usize) -> io::Result<()> {
    let out_of_range = || invalid("the diff exceeds the file");
    if length > content.len().saturating_mul(3).saturating_add(64) || trailing > content.len() {
        return Err(out_of_range());
    }
    let diff = zstd::bulk::decompress(compressed, length + trailing)?;
    if diff.len() != length + trailing {
        return Err(invalid("wrong length after decompression"));
    }
    let (mut diff, tail) = diff.split_at(length);
    while !diff.is_empty() {
        let (start, end) = (word(diff, 0)? as usize * 4, word(diff, 1)? as usize * 4);
        let target = content.get_mut(start..end).ok_or_else(out_of_range)?;
        let (source, rest) = diff[8..].split_at_checked(target.len()).ok_or_else(out_of_range)?;
        target.copy_from_slice(source);
        diff = rest;
    }
    let start = content.len() - tail.len();
    content[start..].copy_from_slice(tail);
    Ok(())
}

fn word(data: &[u8], index: usize) -> io::Result<u32> {
    let bytes = data.get(index * 4..index * 4 + 4).ok_or_else(|| invalid("incomplete message"))?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: u32 = 300;
    const HEIGHT: u32 = 260;
    const SIZE: u32 = WIDTH * HEIGHT * 4;

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn frame(kind: u32, parts: &[&[u8]]) -> Vec<u8> {
        let mut output = Vec::new();
        push_message(&mut output, kind, parts);
        output
    }

    /// One Wayland request; `files` is the number of attached files.
    fn request(id: u32, opcode: u32, files: u32, body: &[u32]) -> Vec<u8> {
        let length = 8 + body.len() as u32 * 4;
        [words(&[id, length << 16 | files << 11 | opcode]), words(body)].concat()
    }

    fn bind(name: &[u8], id: u32) -> Vec<u8> {
        let mut text = [name, b"\0"].concat();
        let length = text.len() as u32;
        text.resize(text.len().next_multiple_of(4), 0);
        let body = [words(&[0, length]), text, words(&[1, id])].concat();
        [words(&[2, (8 + body.len() as u32) << 16]), body].concat()
    }

    const COMMIT: u32 = 6;
    const SURFACE: u32 = 10;
    const POOL: u32 = 11;
    const BUFFER: u32 = 12;

    /// Has one window whose content is all 1s.
    fn start() -> (Screen, Vec<(u32, Vec<u8>)>) {
        let mut screen = Screen::new(None).unwrap();
        let mut stream = words(&[ZSTD << 8, 0, 0, 0]);
        stream.extend(frame(OPEN_FILE, &[&words(&[7, SIZE])]));
        let content = zstd::bulk::compress(&vec![1; SIZE as usize], 1).unwrap();
        stream.extend(frame(FILL, &[&words(&[7, 0, SIZE]), &content]));
        stream.extend(frame(INJECT, &[&words(&[7])]));
        let messages = [
            request(1, 1, 0, &[2]),
            bind(b"wl_compositor", 3),
            bind(b"wl_shm", 4),
            request(3, 0, 0, &[SURFACE]),
            request(4, 0, 1, &[POOL, SIZE]),
            request(POOL, 0, 0, &[BUFFER, 0, WIDTH, HEIGHT, WIDTH * 4, 1]),
            request(POOL, 1, 0, &[]),
            request(SURFACE, 1, 0, &[BUFFER, 0, 0]),
            request(SURFACE, COMMIT, 0, &[]),
        ];
        stream.extend(frame(PROTOCOL, &[&messages.concat()]));
        // The result is the same however the data is split
        let output = stream.chunks(7).flat_map(|part| screen.receive(part).unwrap()).collect::<Vec<_>>();
        (screen, split(&output[GREETING..]))
    }

    fn split(mut output: &[u8]) -> Vec<(u32, Vec<u8>)> {
        let mut messages = Vec::new();
        while !output.is_empty() {
            let header = word(output, 0).unwrap();
            let length = (header >> 5) as usize;
            messages.push((header & 31, output[4..length].to_vec()));
            output = &output[length.next_multiple_of(4)..];
        }
        messages
    }

    fn draw(screen: &mut Screen, first_pixel: u32) {
        let diff = zstd::bulk::compress(&words(&[0, 1, first_pixel]), 1).unwrap();
        let again = [request(SURFACE, 1, 0, &[BUFFER, 0, 0]), request(SURFACE, COMMIT, 0, &[])].concat();
        let update = [frame(DIFF, &[&words(&[7, 12, 0]), &diff]), frame(PROTOCOL, &[&again])].concat();
        let kinds: Vec<_> =
            split(&screen.receive(&update).unwrap()).into_iter().map(|(kind, _)| kind).collect();
        assert_eq!(kinds, [DIFF, PROTOCOL]);
    }

    #[test]
    fn new_window_is_complete_before_its_commit() {
        let (screen, messages) = start();
        let kinds: Vec<_> = messages.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [OPEN_FILE, FILL, INJECT, PROTOCOL, PICTURE, PROTOCOL]);
        assert_eq!(messages[1].1, words(&[7])); // the content is no longer forwarded
        assert_eq!(messages[5].1, request(SURFACE, COMMIT, 0, &[]));
        let (head, content) = messages[4].1.split_at(36);
        assert_eq!(head, words(&[SURFACE, WIDTH, HEIGHT, OPAQUE, 1, 0, 0, WIDTH, HEIGHT]));
        assert_eq!(zstd::bulk::decompress(content, SIZE as usize).unwrap(), vec![1; SIZE as usize]);
        assert_eq!(screen.files[&7].users, 1); // the pool is gone, but the buffer is still in use
    }

    #[tokio::test]
    async fn slow_page_skips_stale_pictures() {
        let (mut screen, _) = start();
        for _ in 1..MAX_IN_FLIGHT {
            screen.in_flight.push_back(1);
        }
        for pixel in 2..5 {
            draw(&mut screen, pixel);
            assert_eq!(screen.next().await.unwrap(), Err(None));
        }
        screen.control(Control::Shown);
        let picture = split(&screen.next().await.unwrap().unwrap()).remove(0).1;
        let pixels = zstd::bulk::decompress(&picture[36..], 64 * 64 * 4).unwrap();
        assert_eq!(pixels[..8], [4, 0, 0, 0, 1, 1, 1, 1]);
        screen.control(Control::Shown);
        assert_eq!(screen.next().await.unwrap(), Err(None)); // nothing left to repair
    }

    #[tokio::test]
    async fn busy_surface_leaves_turns_for_others() {
        let (mut screen, _) = start();
        let second = SURFACE + 10;
        let show = [request(second, 1, 0, &[BUFFER, 0, 0]), request(second, COMMIT, 0, &[])].concat();
        screen.receive(&frame(PROTOCOL, &[&request(3, 0, 0, &[second]), &show])).unwrap();
        screen.in_flight = VecDeque::from([1; MAX_IN_FLIGHT]);
        let mut sent = Vec::new();
        for pixel in 2..8 {
            draw(&mut screen, pixel);
            screen.receive(&frame(PROTOCOL, &[&show])).unwrap();
            screen.control(Control::Shown);
            let picture = split(&screen.next().await.unwrap().unwrap()).remove(0).1;
            sent.push(word(&picture, 0).unwrap());
        }
        assert_eq!(sent, [SURFACE, second].repeat(3));
    }

    #[test]
    fn unused_files_are_dropped_and_bad_data_is_an_error() {
        let (mut screen, _) = start();
        let oversized = request(POOL, 0, 0, &[BUFFER + 1, 8, WIDTH, HEIGHT, WIDTH * 4, 1]);
        screen.objects.insert(POOL, Object::Pool { file: 7 });
        screen.hold(7);
        let show = [request(SURFACE, 1, 0, &[BUFFER + 1, 0, 0]), request(SURFACE, COMMIT, 0, &[])].concat();
        assert!(screen.receive(&frame(PROTOCOL, &[&oversized, &show])).is_err());

        let (mut screen, _) = start();
        screen.receive(&frame(PROTOCOL, &[&request(BUFFER, 0, 0, &[])])).unwrap();
        assert!(screen.files.is_empty());
        assert!(screen.receive(&frame(PROTOCOL, &[&words(&[SURFACE, 4 << 16])])).is_err());
    }

    #[test]
    fn buffer_created_by_the_page_is_known() {
        let (mut screen, _) = start();
        let file = zstd::bulk::compress(&vec![1; SIZE as usize], 1).unwrap();
        let stream = [
            frame(PROTOCOL, &[&bind(b"zwp_linux_dmabuf_v1", 5)]),
            frame(OPEN_DMABUF, &[&words(&[8, SIZE])]),
            frame(FILL, &[&words(&[8, 0, SIZE]), &file]),
            frame(INJECT, &[&words(&[8])]),
            frame(
                PROTOCOL,
                &[
                    &request(5, 1, 0, &[20]),
                    &request(20, 1, 1, &[0, 0, WIDTH * 4, 0, 0]),
                    &request(20, 2, 0, &[WIDTH, HEIGHT, XRGB8888[1], 0]),
                ],
            ),
        ];
        screen.receive(&stream.concat()).unwrap();
        let control = Control::parse(words(&[4, 20, 0xff00_0000]).into()).unwrap();
        assert_eq!(control, Control::Buffer { params: 20, buffer: 0xff00_0000 });
        screen.control(control);
        let destroy_params = request(20, 0, 0, &[]);
        screen.receive(&frame(PROTOCOL, &[&destroy_params])).unwrap();
        assert!(matches!(&screen.objects[&0xff00_0000], Object::Buffer(buffer) if buffer.opaque));
        assert_eq!(screen.files[&8].users, 1);
    }
}
