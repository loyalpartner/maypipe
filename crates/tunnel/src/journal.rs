//! 断线后从哪里接着传：记住已发出但对端还没确认的数据，和已经收到多少。

use std::collections::VecDeque;

use bytes::{Buf, BufMut, Bytes, BytesMut};

/// 没确认的数据最多留这么多，满了就不再发新的。断线期间程序会因此停住，而不是一直占内存。
const LIMIT: usize = 8 * 1024 * 1024;
/// 收到这么多就告诉对端一次，好让它删掉留存的数据。
const ACK_EVERY: u64 = 256 * 1024;

#[derive(Default)]
pub struct Journal {
    unacked: VecDeque<Bytes>,
    unacked_len: usize,
    /// 对端确认收到的总字节数，也就是 `unacked` 从哪里开始。
    confirmed: u64,
    received: u64,
    /// 上一条消息里告诉对端的 `received`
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

    /// 每条消息都带上已收到的总字节数，`data` 可以为空。
    pub fn message(&mut self, data: &[u8]) -> Bytes {
        self.reported = self.received;
        let mut message = BytesMut::with_capacity(8 + data.len());
        message.put_u64_le(self.received);
        message.put_slice(data);
        message.freeze()
    }

    /// 记下新数据，返回要发出的消息。
    pub fn record(&mut self, data: &[u8]) -> Bytes {
        let message = self.message(data);
        self.unacked.push_back(message.slice(8..));
        self.unacked_len += data.len();
        message
    }

    /// 换了消息流之后要重发的数据。
    pub fn unacked(&self) -> Vec<Bytes> {
        self.unacked.iter().cloned().collect()
    }

    /// 取出对端确认的位置并删掉对应的留存，返回消息里的数据。对不上时返回 `None`。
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
        assert_eq!(confirm(&mut journal, 4), None); // 比发出的还多
        assert!(confirm(&mut journal, 2).is_some());
        assert_eq!(confirm(&mut journal, 1), None); // 倒退
        assert_eq!(journal.open(Bytes::from_static(b"short")), None);
    }
}
