//! Where to continue after a disconnection: remembers data that was sent but not yet acknowledged,
//! and how much was received.

use std::collections::VecDeque;

use bytes::{Buf, BufMut, Bytes, BytesMut};

/// Keep at most this much unacknowledged data and send nothing new once full. Programs then stall
/// while disconnected instead of using ever more memory.
const LIMIT: usize = 8 * 1024 * 1024;
/// Report to the other side after receiving this much, so that it can drop the data it kept.
const ACK_EVERY: u64 = 256 * 1024;

#[derive(Default)]
pub struct Journal {
    unacked: VecDeque<Bytes>,
    unacked_len: usize,
    /// Total bytes the other side has acknowledged, which is where `unacked` starts.
    confirmed: u64,
    received: u64,
    /// The `received` value reported in the last message
    reported: u64,
}

impl Journal {
    pub fn has_room(&self) -> bool {
        self.unacked_len < LIMIT
    }

    pub fn ack_is_due(&self) -> bool {
        self.received - self.reported >= ACK_EVERY
    }

    pub fn add_received(&mut self, len: usize) {
        self.received += len as u64;
    }

    /// Every message carries the total number of bytes received; `data` may be empty.
    pub fn message(&mut self, data: &[u8]) -> Bytes {
        self.reported = self.received;
        let mut message = BytesMut::with_capacity(8 + data.len());
        message.put_u64_le(self.received);
        message.put_slice(data);
        message.freeze()
    }

    /// Records new data and returns the message to send.
    pub fn record(&mut self, data: &[u8]) -> Bytes {
        let message = self.message(data);
        self.unacked.push_back(message.slice(8..));
        self.unacked_len += data.len();
        message
    }

    /// Data to send again after switching to a new message stream.
    pub fn unacked(&self) -> Vec<Bytes> {
        self.unacked.iter().cloned().collect()
    }

    /// Takes out the position the other side acknowledged, drops the data kept for it and returns
    /// the data in the message. Returns `None` if they do not match.
    pub fn open(&mut self, mut message: Bytes) -> Option<Bytes> {
        let confirmed = message.try_get_u64_le().ok()?;
        let mut len = usize::try_from(confirmed.checked_sub(self.confirmed)?).ok()?;
        if len > self.unacked_len {
            return None;
        }
        self.confirmed = confirmed;
        self.unacked_len -= len;
        while len > 0 {
            let first = self.unacked.front_mut()?;
            if first.len() > len {
                first.advance(len);
                break;
            }
            len -= first.len();
            self.unacked.pop_front();
        }
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn confirm(journal: &mut Journal, received: u64) -> Option<Bytes> {
        journal.open(Bytes::copy_from_slice(&received.to_le_bytes()))
    }

    #[test]
    fn only_unconfirmed_data_is_kept() {
        let mut journal = Journal::default();
        for data in ["abc", "def", "ghi"] {
            journal.record(data.as_bytes());
        }
        assert!(confirm(&mut journal, 4).is_some());
        assert_eq!(journal.unacked().concat(), b"efghi");
        assert!(confirm(&mut journal, 9).is_some());
        assert!(journal.unacked().is_empty());
    }

    #[test]
    fn impossible_positions_are_rejected() {
        let mut journal = Journal::default();
        journal.record(b"abc");
        assert_eq!(confirm(&mut journal, 4), None); // more than was sent
        assert!(confirm(&mut journal, 2).is_some());
        assert_eq!(confirm(&mut journal, 1), None); // went backwards
        assert_eq!(journal.open(Bytes::from_static(b"short")), None);
    }
}
