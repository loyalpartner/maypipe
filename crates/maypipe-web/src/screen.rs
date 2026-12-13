//! 读懂程序经 waypipe 发来的数据：画面留在这里，变了的部分另外发给网页；其余原样转发。
//!
//! 画面不跟着 Wayland 消息走，所以网络慢时可以跳过中间的几帧。只有窗口大小变了，才先发完整的
//! 画面，再转发那次提交。给网页的画面装在 waypipe 没有用到的 `PICTURE` 消息里：
//! surface 编号、宽、高、标志、范围的个数、各个范围（x、y、宽、高），然后是内容。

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
/// 新的一路视频的第一帧
const KEY: u32 = 4;

const GREETING: usize = 16;
const ZSTD: u32 = 3;
const LEVEL: i32 = 3;
const XRGB8888: [u32; 2] = [1, u32::from_le_bytes(*b"XR24")];

/// 网页还没确认的画面最多这么多，再多只会增加延迟。
const MAX_IN_FLIGHT: usize = 4;
const MAX_BYTES_IN_FLIGHT: usize = 256 * 1024;
/// waypipe 消息的长度只有 27 位。
const MAX_MESSAGE: usize = 1 << 27;

/// 网页发来的，与程序无关的消息。
#[derive(Debug, PartialEq)]
pub enum Control {
    /// 一份画面已经显示
    Shown,
    /// 能不能播放视频
    Video(bool),
    /// 画面全丢了，重新发
    Refresh,
    /// 网页应程序的请求创建了 buffer，程序发来的数据里没有它的编号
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
    /// 用着它的 pool 和 buffer 的个数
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

/// 只记录和画面有关的对象。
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
    /// 下次提交时换成这个 buffer，0 表示不再显示
    attached: Option<u32>,
    picture: Option<Picture>,
}

pub struct Screen {
    input: BytesMut,
    greeted: bool,
    files: HashMap<i32, File>,
    /// 已经收到、还没有被 Wayland 消息取走的文件
    queue: VecDeque<i32>,
    objects: BTreeMap<u32, Object>,
    /// 上次发了哪个 surface 的画面
    last_sent: u32,
    /// 编码服务的 socket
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

    /// 处理程序发来的一段数据，返回要马上转给网页的内容。
    pub fn receive(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        self.input.extend_from_slice(data);
        let mut output = Vec::new();
        if !self.greeted {
            if self.input.len() < GREETING {
                return Ok(output);
            }
            if word(&self.input, 0)? >> 8 & 7 != ZSTD {
                return Err(invalid("远端的 waypipe 没有用 zstd"));
            }
            output.extend_from_slice(&self.input.split_to(GREETING));
            self.greeted = true;
        }
        while let Ok(header) = word(&self.input, 0) {
            let length = (header >> 5) as usize;
            let padded = length.next_multiple_of(4);
            if length < 4 {
                return Err(invalid("waypipe 消息长度不对"));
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
                for id in body.chunks_exact(4) {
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
                // 内容不用给网页，但旧版 waypipe 要它数收到了几条消息；多数几条没有影响，少了不行。
                push_message(output, kind, &[&body[..4]]);
                return Ok(());
            }
            _ => {}
        }
        output.extend_from_slice(message);
        Ok(())
    }

    /// 一串 Wayland 消息。
    fn protocol(&mut self, body: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
        let mut forwarded = 0;
        let mut at = 0;
        while at < body.len() {
            let length = (word(&body[at..], 1)? >> 16) as usize;
            let message = body.get(at..at + length).filter(|message| message.len() >= 8);
            let message = message.ok_or_else(|| invalid("Wayland 消息长度不对"))?;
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

    /// 一条 Wayland 请求。窗口大小变了时返回完整的画面，要在这条请求之前发给网页。
    fn request(&mut self, message: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let id = word(message, 0)?;
        let header = word(message, 1)?;
        // waypipe 借用请求编号的高 5 位，写明附带几个文件。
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
                let file = file.ok_or_else(|| invalid("共享内存没有附带文件"))?;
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
                *added = file.ok_or_else(|| invalid("dmabuf 没有附带文件"))?;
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
        let source = source.ok_or_else(|| invalid("画面的大小不对，或超出了共享内存"))?;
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

    /// 下一份要发给网页的画面；没有的话，返回什么时候再来看。
    pub async fn next(&mut self) -> io::Result<Result<Vec<u8>, Option<Instant>>> {
        let waiting = self.in_flight.iter().sum::<usize>();
        if self.in_flight.len() >= MAX_IN_FLIGHT || waiting >= MAX_BYTES_IN_FLIGHT {
            return Ok(Err(None));
        }
        let now = Instant::now();
        let mut later: Option<Instant> = None;
        // 从上次的下一个开始，免得一直在变的窗口占住所有机会。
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
                            eprintln!("视频编码: {err}，暂时改用无损");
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

    /// 删除对象，没人用的文件也一起删掉。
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
        return Err(invalid("画面太大"));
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
    let target = content.get_mut(start..end).ok_or_else(|| invalid("内容超出了文件"))?;
    if zstd::bulk::decompress_to_buffer(compressed, target)? != target.len() {
        return Err(invalid("解压出的长度不对"));
    }
    Ok(())
}

/// 差异由若干段组成，每段是起止位置（以 4 字节为单位）加新内容；最后是文件末尾不足一块的部分。
fn apply_diff(content: &mut [u8], compressed: &[u8], length: usize, trailing: usize) -> io::Result<()> {
    let out_of_range = || invalid("差异超出了文件");
    if length > content.len().saturating_mul(3).saturating_add(64) || trailing > content.len() {
        return Err(out_of_range());
    }
    let diff = zstd::bulk::decompress(compressed, length + trailing)?;
    if diff.len() != length + trailing {
        return Err(invalid("解压出的长度不对"));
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
    let bytes = data.get(index * 4..index * 4 + 4).ok_or_else(|| invalid("消息不完整"))?;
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

    /// 一条 Wayland 请求，`files` 是附带的文件数。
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

    /// 有一个窗口，内容全是 1。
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
        // 不管怎么分段，结果都一样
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
        assert_eq!(messages[1].1, words(&[7])); // 内容不再转发
        assert_eq!(messages[5].1, request(SURFACE, COMMIT, 0, &[]));
        let (head, content) = messages[4].1.split_at(36);
        assert_eq!(head, words(&[SURFACE, WIDTH, HEIGHT, OPAQUE, 1, 0, 0, WIDTH, HEIGHT]));
        assert_eq!(zstd::bulk::decompress(content, SIZE as usize).unwrap(), vec![1; SIZE as usize]);
        assert_eq!(screen.files[&7].users, 1); // pool 已经删了，buffer 还在用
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
        assert_eq!(screen.next().await.unwrap(), Err(None)); // 没有要补的了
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
