//! 用一条消息流（WebSocket）转发多条 unix socket 连接。
//!
//! 消息首尾相接就是 yamux 的字节流，每条连接是其中一条流，各自控制流量：
//! 一条没人读只会停下它自己，不会拖住别的连接。
//! 连接只由 [`Local::Accept`] 一端发起，流的第一个字节是第几个 socket。

use std::{future::poll_fn, io, path::PathBuf, sync::Arc, task::Poll, time::Duration};

use bytes::{Bytes, BytesMut};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::{
    io::{
        copy_buf, duplex, split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
    },
    net::{UnixListener, UnixStream},
    task::JoinSet,
};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use yamux::{Config, Connection, Mode};

/// 转发方式，发起连接时告诉对端。两端不同就无法转发。
pub const PROTOCOL: &str = "yamux";

const CHUNK: usize = 64 * 1024;
/// 满了就先不接新连接。超过 yamux 的上限（512）会断开整条消息流。
const MAX_LINKS: usize = 200;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

pub enum Local {
    /// 这些 socket 上的新连接转给对端。
    Accept(Vec<UnixListener>),
    /// 对端每来一条新连接，就连一次相同位置的 socket。
    Connect(Arc<[PathBuf]>),
}

/// 一直转发到消息流结束或出错。返回时所有连接都会关闭。
pub async fn run<R, W, E>(mut incoming: R, mut outgoing: W, local: Local) -> Result<(), E>
where
    R: Stream<Item = Result<Bytes, E>> + Unpin,
    W: Sink<Bytes, Error = E> + Unpin,
    E: From<String>,
{
    let (bytes, messages) = duplex(CHUNK);
    let (mut to_peer, mut from_peer) = split(messages);
    let send = async {
        let mut buffer = BytesMut::new();
        loop {
            buffer.reserve(CHUNK);
            match to_peer.read_buf(&mut buffer).await {
                Ok(1..) => outgoing.send(buffer.split().freeze()).await?,
                _ => return Ok(()),
            }
        }
    };
    let receive = async {
        while let Some(message) = incoming.next().await {
            if from_peer.write_all(&message?).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    tokio::select! {
        result = send => result,
        result = receive => result,
        result = forward(bytes.compat(), local) => result.map_err(|err| format!("转发出错，两端版本可能不一致: {err}").into()),
    }
}

async fn forward(bytes: Compat<DuplexStream>, local: Local) -> yamux::Result<()> {
    let mode = match local {
        Local::Accept(_) => Mode::Client,
        Local::Connect(_) => Mode::Server,
    };
    let mut connection = Connection::new(bytes, Config::default(), mode);
    let mut links = JoinSet::new();
    loop {
        tokio::select! {
            stream = poll_fn(|cx| connection.poll_next_inbound(cx)) => match (stream, &local) {
                (Some(stream), Local::Connect(paths)) => drop(links.spawn(connect(stream?, paths.clone()))),
                (Some(stream), Local::Accept(_)) => drop(stream?),
                (None, _) => return Ok(()),
            },
            (index, socket) = accept(&local), if links.len() < MAX_LINKS => {
                let stream = poll_fn(|cx| connection.poll_new_outbound(cx)).await?;
                links.spawn(open(stream, index as u8, socket));
            }
            Some(_) = links.join_next() => {}
        }
    }
}

async fn open(stream: yamux::Stream, index: u8, socket: UnixStream) -> io::Result<()> {
    let mut stream = stream.compat();
    stream.write_u8(index).await?;
    copy(stream, socket).await
}

async fn connect(stream: yamux::Stream, paths: Arc<[PathBuf]>) -> io::Result<()> {
    let mut stream = stream.compat();
    let index = stream.read_u8().await?;
    let path = paths.get(usize::from(index)).ok_or(io::ErrorKind::NotFound)?;
    copy(stream, UnixStream::connect(path).await?).await
}

/// 两个方向各自转发到结束：一边写不进去时，另一边可能还有最后的数据要送到。
async fn copy(stream: Compat<yamux::Stream>, socket: UnixStream) -> io::Result<()> {
    let (from_peer, to_peer) = split(stream);
    let (from_local, to_local) = socket.into_split();
    let (received, sent) = tokio::join!(pump(from_peer, to_local), pump(from_local, to_peer));
    received.and(sent)
}

async fn pump(reader: impl AsyncRead + Unpin, mut writer: impl AsyncWrite + Unpin) -> io::Result<()> {
    copy_buf(&mut BufReader::with_capacity(CHUNK, reader), &mut writer).await?;
    writer.shutdown().await
}

/// 等任意一个 socket 来新连接，同时返回它是第几个。
async fn accept(local: &Local) -> (usize, UnixStream) {
    let Local::Accept(listeners) = local else { return std::future::pending().await };
    loop {
        let accepted: io::Result<_> = poll_fn(|cx| {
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

#[cfg(test)]
mod tests {
    use futures_channel::mpsc as pipe;

    use super::*;

    fn text(err: pipe::SendError) -> String {
        err.to_string()
    }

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
        tokio::spawn(run(a_in.map(Ok), a_out.sink_map_err(text), Local::Accept(vec![listener])));
        tokio::spawn(run(b_in.map(Ok), b_out.sink_map_err(text), Local::Connect([echo].into())));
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
        tokio::spawn(run(a_in.map(Ok), a_out.sink_map_err(text), Local::Accept(listeners)));
        tokio::spawn(run(b_in.map(Ok), b_out.sink_map_err(text), Local::Connect(targets.into())));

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

    #[tokio::test]
    async fn stuck_connection_does_not_block_others() {
        let dir = tempfile::tempdir().unwrap();
        let front = echo_through_tunnel(dir.path()).await;
        // 只写不读：回显的数据没人收，一路堵到写不进去为止。
        let mut stuck = UnixStream::connect(&front).await.unwrap();
        let chunk = [0; CHUNK];
        while tokio::time::timeout(Duration::from_millis(500), stuck.write_all(&chunk)).await.is_ok() {}

        let mut other = UnixStream::connect(&front).await.unwrap();
        let reply = async {
            other.write_all(b"hi").await.unwrap();
            let mut reply = [0; 2];
            other.read_exact(&mut reply).await.unwrap();
            reply
        };
        assert_eq!(&tokio::time::timeout(Duration::from_secs(5), reply).await.unwrap(), b"hi");
    }
}
