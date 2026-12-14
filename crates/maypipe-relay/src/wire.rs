//! waypipe's wire format: messages with a 4-byte header, and files sent as compressed changes.

use std::io;

use bytes::{Bytes, BytesMut};

pub const PROTOCOL: u32 = 0;
pub const INJECT: u32 = 1;
pub const OPEN_FILE: u32 = 2;
pub const EXTEND_FILE: u32 = 3;
pub const OPEN_DMABUF: u32 = 4;
pub const FILL: u32 = 5;
pub const DIFF: u32 = 6;
pub const OPEN_READ_PIPE: u32 = 7;
pub const OPEN_WRITE_PIPE: u32 = 8;
pub const OPEN_PIPE: u32 = 9;
pub const PIPE_END: u32 = 12;
pub const ACK: u32 = 16;
pub const RESTART: u32 = 17;
pub const CLOSE: u32 = 18;
pub const VERSION: u32 = 23;
/// Only in our own waypipe, for scrolled content.
pub const MOVE: u32 = 24;

pub const GREETING: usize = 16;
/// The first version that tells its version to the other side.
const COMMON_VERSION: u32 = 0x11;
/// The version of our own waypipe, which has `MOVE`.
pub const MOVE_VERSION: u32 = 0x1f;

/// Wayland messages are sent in batches of about this size.
const BATCH: usize = 4096;
/// How much of a file one message carries; the same as in waypipe
const PIECE: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compression {
    None,
    Lz4,
    Zstd,
}

/// What waypipe says first on every connection.
pub struct Greeting {
    pub bytes: [u8; GREETING],
    pub compression: Compression,
    /// The version to answer with
    pub version: u32,
}

impl Greeting {
    pub fn parse(bytes: [u8; GREETING]) -> io::Result<Self> {
        let header = word(&bytes, 0)?;
        let compression = match header >> 8 & 7 {
            1 => Compression::None,
            2 => Compression::Lz4,
            3 => Compression::Zstd,
            _ => return Err(invalid("not a connection from waypipe")),
        };
        let version = (header >> 16 & 0xff) << 4 | header >> 3 & 0xf;
        if version < COMMON_VERSION {
            return Err(invalid("waypipe is too old, 0.10 or later is needed"));
        }
        let version = if version == MOVE_VERSION { version } else { COMMON_VERSION };
        Ok(Self { bytes, compression, version })
    }
}

impl Compression {
    fn compress(self, content: &[u8]) -> io::Result<Vec<u8>> {
        match self {
            Self::None => Ok(content.to_vec()),
            Self::Lz4 => Ok(lz4_flex::block::compress(content)),
            Self::Zstd => zstd::bulk::compress(content, 1),
        }
    }

    fn decompress(self, data: &[u8], target: &mut [u8]) -> io::Result<()> {
        let length = match self {
            Self::None if data.len() == target.len() => {
                target.copy_from_slice(data);
                data.len()
            }
            Self::None => data.len(),
            Self::Lz4 => lz4_flex::block::decompress_into(data, target).map_err(io::Error::other)?,
            Self::Zstd => zstd::bulk::decompress_to_buffer(data, target)?,
        };
        if length != target.len() {
            return Err(invalid("wrong length after decompression"));
        }
        Ok(())
    }
}

/// Splits a stream into messages.
#[derive(Default)]
pub struct Input(BytesMut);

impl Input {
    pub fn extend(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }

    /// The next complete message: its kind and its content.
    pub fn next(&mut self) -> io::Result<Option<(u32, Bytes)>> {
        let Ok(header) = word(&self.0, 0) else { return Ok(None) };
        let length = (header >> 5) as usize;
        if length < 4 {
            return Err(invalid("wrong length of a waypipe message"));
        }
        if self.0.len() < length.next_multiple_of(4) {
            return Ok(None);
        }
        let message = self.0.split_to(length.next_multiple_of(4)).freeze();
        Ok(Some((header & 31, message.slice(4..length))))
    }
}

/// Messages waiting to be sent.
#[derive(Default)]
pub struct Output {
    pub bytes: BytesMut,
    /// How long the batch of Wayland messages at the end is; 0 when there is none
    batch: usize,
}

impl Output {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// After a part was sent.
    pub fn sent(&mut self, length: usize) {
        let _ = self.bytes.split_to(length);
        self.batch = 0;
    }

    pub fn message(&mut self, kind: u32, parts: &[&[u8]]) {
        let length = 4 + parts.iter().map(|part| part.len()).sum::<usize>();
        self.bytes.extend_from_slice(&((length as u32) << 5 | kind).to_le_bytes());
        parts.iter().for_each(|part| self.bytes.extend_from_slice(part));
        self.bytes.resize(self.bytes.len() + length.next_multiple_of(4) - length, 0);
        self.batch = 0;
    }

    /// Adds a Wayland message with the files attached to it.
    pub fn wayland(&mut self, message: &[u8], files: &[i32]) {
        if !files.is_empty() {
            let files: Vec<u8> = files.iter().flat_map(|file| file.to_le_bytes()).collect();
            self.message(INJECT, &[&files]);
        }
        if self.batch == 0 || self.batch + message.len() > BATCH {
            self.message(PROTOCOL, &[]);
            self.batch = 4;
        }
        let start = self.bytes.len() - self.batch;
        self.bytes.extend_from_slice(message);
        self.batch += message.len();
        let header = (self.batch as u32) << 5 | PROTOCOL;
        self.bytes[start..start + 4].copy_from_slice(&header.to_le_bytes());
    }

    /// Sends a range of a file, in pieces because the length of a message is limited.
    pub fn fill(
        &mut self,
        id: i32,
        content: &[u8],
        start: usize,
        end: usize,
        compression: Compression,
    ) -> io::Result<()> {
        for start in (start..end).step_by(PIECE) {
            let end = end.min(start + PIECE);
            let compressed = compression.compress(&content[start..end])?;
            self.message(FILL, &[&words(&[id as u32, start as u32, end as u32]), &compressed]);
        }
        Ok(())
    }
}

/// Applies `FILL`, `DIFF` or `MOVE` to a file. `body` is the message without the number of the file.
/// Returns the range that changed.
pub fn change(
    content: &mut [u8],
    kind: u32,
    body: &[u8],
    compression: Compression,
) -> io::Result<(usize, usize)> {
    let size = |index| word(body, index).map(|value| value as usize);
    match kind {
        FILL => {
            let (start, end) = (size(0)?, size(1)?);
            let target = content.get_mut(start..end).ok_or_else(out_of_range)?;
            compression.decompress(&body[8..], target)?;
            Ok((start, end))
        }
        DIFF => apply_diff(content, &body[8..], size(0)?, size(1)?, compression),
        _ => move_area(content, [size(0)?, size(1)?, size(2)?, size(3)?, size(4)?]),
    }
}

/// A diff consists of segments, each with start and end positions (in units of 4 bytes) and the new
/// content, followed by the tail of the file that does not fill a whole unit.
fn apply_diff(
    content: &mut [u8],
    compressed: &[u8],
    length: usize,
    trailing: usize,
    compression: Compression,
) -> io::Result<(usize, usize)> {
    if length > content.len().saturating_mul(3).saturating_add(64) || trailing > content.len() {
        return Err(out_of_range());
    }
    let mut diff = vec![0; length + trailing];
    compression.decompress(compressed, &mut diff)?;
    let (mut diff, tail) = diff.split_at(length);
    let mut changed = (content.len(), 0);
    while !diff.is_empty() {
        let (start, end) = (word(diff, 0)? as usize * 4, word(diff, 1)? as usize * 4);
        let target = content.get_mut(start..end).ok_or_else(out_of_range)?;
        let (source, rest) = diff[8..].split_at_checked(target.len()).ok_or_else(out_of_range)?;
        target.copy_from_slice(source);
        changed = (changed.0.min(start), changed.1.max(end));
        diff = rest;
    }
    let start = content.len() - tail.len();
    content[start..].copy_from_slice(tail);
    Ok(changed)
}

/// Copies a rectangle to another place in the same file. Everything is in pixels of 4 bytes.
fn move_area(
    content: &mut [u8],
    [to, from, stride, width, height]: [usize; 5],
) -> io::Result<(usize, usize)> {
    let length = height
        .checked_sub(1)
        .filter(|_| width > 0 && width <= stride)
        .and_then(|rows| rows.checked_mul(stride)?.checked_add(width))
        .filter(|length| length + to.max(from) <= content.len() / 4)
        .ok_or_else(out_of_range)?;
    let mut copy = |row: usize| {
        let source = (from + row * stride) * 4;
        content.copy_within(source..source + width * 4, (to + row * stride) * 4);
    };
    if to > from {
        (0..height).rev().for_each(&mut copy);
    } else {
        (0..height).for_each(&mut copy);
    }
    Ok((to * 4, (to + length) * 4))
}

pub fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

pub fn word(data: &[u8], index: usize) -> io::Result<u32> {
    let bytes = data.get(index * 4..index * 4 + 4).ok_or_else(|| invalid("incomplete message"))?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn out_of_range() -> io::Error {
    invalid("the change exceeds the file")
}

pub fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_applied() {
        for compression in [Compression::None, Compression::Lz4, Compression::Zstd] {
            let mut content = vec![0; 18];
            let compress = |data: &[u8]| compression.compress(data).unwrap();
            let fill = [words(&[4, 12]), compress(&[1; 8])].concat();
            assert_eq!(change(&mut content, FILL, &fill, compression).unwrap(), (4, 12));
            let diff = [words(&[2, 3]), vec![2; 4], vec![3; 2]].concat();
            let diff = [words(&[12, 2]), compress(&diff)].concat();
            assert_eq!(change(&mut content, DIFF, &diff, compression).unwrap(), (8, 12));
            assert_eq!(content, [0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 0, 0, 0, 0, 3, 3]);
            assert!(change(&mut content, FILL, &[words(&[16, 20]), compress(&[1; 4])].concat(), compression)
                .is_err());
        }
    }

    #[test]
    fn overlapping_areas_move_in_both_directions() {
        // 2 pixels wide, 4 rows
        let start: Vec<u8> = (0..8).flat_map(|pixel| [pixel; 4]).collect();
        let pixels = |content: &[u8]| content.chunks(4).map(|pixel| pixel[0]).collect::<Vec<_>>();
        let mut content = start.clone();
        change(&mut content, MOVE, &words(&[0, 2, 2, 2, 3]), Compression::None).unwrap();
        assert_eq!(pixels(&content), [2, 3, 4, 5, 6, 7, 6, 7]);
        let mut content = start.clone();
        change(&mut content, MOVE, &words(&[2, 0, 2, 2, 3]), Compression::None).unwrap();
        assert_eq!(pixels(&content), [0, 1, 0, 1, 2, 3, 4, 5]);
        assert!(change(&mut content, MOVE, &words(&[4, 0, 2, 2, 3]), Compression::None).is_err());
    }
}
