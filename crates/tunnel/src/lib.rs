//! 用一条消息流（WebSocket）转发多条 unix socket 连接。
//!
//! 每条消息 = 4 字节小端连接号 + 数据；没有数据表示这条连接已关闭。
//! 连接只由 [`Local::Accept`] 一端发起。连接号的最高字节是第几个 socket，其余是序号，从 1 递增、不重复使用。

use std::{collections::HashMap, io, path::PathBuf, task::Poll, time::Duration};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::mpsc,
    task::JoinSet,
};

const CHUNK: usize = 64 * 1024;
/// 队列满了就不再读，让压力传回发送方，而不是在内存里越积越多。
const QUEUE: usize = 16;
const SERIAL_BITS: u32 = 24;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

pub enum Local {
    /// 这些 socket 上的新连接转给对端。
    Accept(Vec<UnixListener>),
    /// 对端每来一条新连接，就连一次相同位置的 socket。
    Connect(Vec<PathBuf>),
}

/// 一直转发到消息流结束或出错。返回时所有连接都会关闭。
pub async fn run<R, W, E>(mut incoming: R, mut outgoing: W, local: Local) -> Result<(), E>
where
    R: Stream<Item = Result<Bytes, E>> + Unpin,
    W: Sink<Bytes, Error = E> + Unpin,
{
    let (to_peer, mut queue) = mpsc::channel(QUEUE);
    let send = async {
        while let Some(message) = queue.recv().await {
            outgoing.send(message).await?;
        }
        Ok(())
    };
    let receive = async {
        let mut links = Links { local, to_peer, open: HashMap::new(), last_serial: 0, tasks: JoinSet::new() };
        loop {
            tokio::select! {
                message = incoming.next() => match message {
                    Some(message) => links.deliver(message?).await,
                    None => return Ok(()),
                },
                (index, stream) = accept(&links.local) => {
                    links.last_serial += 1;
                    links.add((index as u32) << SERIAL_BITS | links.last_serial, stream);
                }
                Some(_) = links.tasks.join_next() => {}
            }
        }
    };
    tokio::select! {
        result = send => result,
        result = receive => result,
    }
}

/// 等任意一个 socket 来新连接，同时返回它是第几个。
async fn accept(local: &Local) -> (usize, UnixStream) {
    let Local::Accept(listeners) = local else { return std::future::pending().await };
    loop {
        let accepted: io::Result<_> = std::future::poll_fn(|cx| {
            for (index, listener) in listeners.iter().enumerate() {
                if let Poll::Ready(accepted) = listener.poll_accept(cx) {
                    return Poll::Ready(accepted.map(|(stream, _)| (index, stream)));
                }
            }
            Poll::Pending
        })
        .await;
        match accepted {
            Ok(accepted) => return accepted,
            // 多半是文件描述符用完了，等一会儿才会好转。
            Err(_) => tokio::time::sleep(ACCEPT_RETRY).await,
        }
    }
}

struct Links {
    local: Local,
    to_peer: mpsc::Sender<Bytes>,
    open: HashMap<u32, mpsc::Sender<Bytes>>,
    last_serial: u32,
    tasks: JoinSet<()>,
}

impl Links {
    fn add(&mut self, id: u32, stream: UnixStream) {
        let (mut reader, mut writer) = stream.into_split();
        let (to_local, mut queue) = mpsc::channel::<Bytes>(QUEUE);
        self.open.insert(id, to_local);

        let to_peer = self.to_peer.clone();
        self.tasks.spawn(async move {
            let mut buffer = vec![0; CHUNK];
            while let Ok(len @ 1..) = reader.read(&mut buffer).await {
                if to_peer.send(message(id, &buffer[..len])).await.is_err() {
                    return;
                }
            }
            let _ = to_peer.send(message(id, &[])).await;
        });
        self.tasks.spawn(async move {
            while let Some(data) = queue.recv().await {
                if writer.write_all(&data).await.is_err() {
                    return;
                }
            }
            let _ = writer.shutdown().await;
        });
    }

    async fn deliver(&mut self, mut data: Bytes) {
        if data.len() < 4 {
            return;
        }
        let id = data.get_u32_le();
        if data.is_empty() {
            self.open.remove(&id);
            return;
        }
        if let Local::Connect(paths) = &self.local {
            // 序号只增不减，所以已关闭的连接迟到的数据不会被当成新连接。
            let serial = id & ((1 << SERIAL_BITS) - 1);
            if serial > self.last_serial {
                self.last_serial = serial;
                let stream = match paths.get((id >> SERIAL_BITS) as usize) {
                    Some(path) => UnixStream::connect(path).await.ok(),
                    None => None,
                };
                match stream {
                    Some(stream) => self.add(id, stream),
                    None => drop(self.to_peer.send(message(id, &[])).await),
                }
            }
        }
        if let Some(link) = self.open.get(&id) {
            if link.send(data).await.is_err() {
                self.open.remove(&id);
            }
        }
    }
}

fn message(id: u32, data: &[u8]) -> Bytes {
    let mut message = BytesMut::with_capacity(4 + data.len());
    message.put_u32_le(id);
    message.put_slice(data);
    message.freeze()
}

#[cfg(test)]
mod tests {
    use futures_channel::mpsc as pipe;

    use super::*;

    /// 一端接受连接、另一端连到回显服务，返回可供连接的 socket 路径。
    async fn echo_through_tunnel(dir: &std::path::Path) -> PathBuf {
        let (echo, front) = (dir.join("echo"), dir.join("front"));
        let server = UnixListener::bind(&echo).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = server.accept().await {
                tokio::spawn(async move {
                    let (mut reader, mut writer) = stream.split();
                    let _ = tokio::io::copy(&mut reader, &mut writer).await;
                });
            }
        });
        let (a_out, b_in) = pipe::channel::<Bytes>(1);
        let (b_out, a_in) = pipe::channel::<Bytes>(1);
        let listener = UnixListener::bind(&front).unwrap();
        tokio::spawn(run(a_in.map(Ok), a_out, Local::Accept(vec![listener])));
        tokio::spawn(run(b_in.map(Ok), b_out, Local::Connect(vec![echo])));
        front
    }

    #[tokio::test]
    async fn connections_are_independent_and_intact() {
        let dir = tempfile::tempdir().unwrap();
        let front = echo_through_tunnel(dir.path()).await;
        let clients = (0..4u8).map(|seed| {
            let front = front.clone();
            tokio::spawn(async move {
                let sent: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8 ^ seed).collect();
                let (mut reader, mut writer) = UnixStream::connect(front).await.unwrap().into_split();
                let mut received = vec![0; sent.len()];
                let expected = sent.clone();
                let write = tokio::spawn(async move { writer.write_all(&sent).await.map(|_| writer) });
                reader.read_exact(&mut received).await.unwrap();
                assert!(received == expected);
                write.await.unwrap().unwrap();
            })
        });
        let all = futures_util::future::join_all(clients);
        for client in tokio::time::timeout(Duration::from_secs(20), all).await.unwrap() {
            client.unwrap();
        }
    }

    #[tokio::test]
    async fn right_socket_is_reached_and_closing_is_passed_on() {
        let dir = tempfile::tempdir().unwrap();
        let paths = |names: [&str; 2]| names.map(|name| dir.path().join(name)).to_vec();
        let (targets, fronts) = (paths(["other", "target"]), paths(["other-front", "front"]));
        let server = UnixListener::bind(&targets[1]).unwrap();
        let listeners = fronts.iter().map(|path| UnixListener::bind(path).unwrap()).collect();
        let (a_out, b_in) = pipe::channel::<Bytes>(1);
        let (b_out, a_in) = pipe::channel::<Bytes>(1);
        tokio::spawn(run(a_in.map(Ok), a_out, Local::Accept(listeners)));
        tokio::spawn(run(b_in.map(Ok), b_out, Local::Connect(targets)));

        let mut client = UnixStream::connect(&fronts[1]).await.unwrap();
        client.write_all(b"hi").await.unwrap();
        let (mut accepted, _) = server.accept().await.unwrap();
        accepted.write_all(b"bye").await.unwrap();
        drop(accepted);
        let mut rest = Vec::new();
        let read = client.read_to_end(&mut rest);
        tokio::time::timeout(Duration::from_secs(5), read).await.unwrap().unwrap();
        assert_eq!(rest, b"bye");
    }
}
