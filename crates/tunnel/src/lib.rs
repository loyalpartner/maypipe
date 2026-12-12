//! 用一条消息流（WebSocket）转发多条 unix socket 连接。
//!
//! 消息首尾相接就是 yamux 的字节流，每条连接是其中一条流，各自控制流量：
//! 一条没人读只会停下它自己，不会拖住别的连接。
//! 连接只由 [`Local::Accept`] 一端发起，流的第一个字节是第几个 socket。
//!
//! 消息流断开后可以换一条继续，见 [`Tunnel`]。每条消息 = 8 字节小端的已收到总字节数 + 数据。

mod journal;

use std::{
    future::{poll_fn, Future},
    io,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

use bytes::{Buf, Bytes};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::{
    io::{
        copy_buf, duplex, split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
        ReadHalf, WriteHalf,
    },
    net::{UnixListener, UnixStream},
    sync::{mpsc, Notify},
    task::JoinSet,
};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use yamux::{Config, Connection, Mode};

use journal::Journal;

/// 转发方式，发起连接时告诉对端。两端不同就无法转发。
pub const PROTOCOL: &str = "yamux-resume";

const CHUNK: usize = 64 * 1024;
/// 超过这个数 yamux 会断开整条消息流，所以满 `MAX_LINKS` 就先不接新连接。
const MAX_STREAMS: usize = 256;
const MAX_LINKS: usize = 200;
/// 所有连接的接收窗口合计。每条流至少要 256 KiB。
const RECEIVE_WINDOW: usize = 128 * 1024 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

pub enum Local {
    /// 这些 socket 上的新连接转给对端。
    Accept(Vec<UnixListener>),
    /// 对端每来一条新连接，就连一次相同位置的 socket。
    Connect(Arc<[PathBuf]>),
}

/// 一次会话。消息流断开后会话还在，换一条新的就能从断开的地方继续，两端的程序只会觉得卡了一下。
///
/// 丢弃时所有连接都会关闭。
pub struct Tunnel {
    links: Pin<Box<dyn Future<Output = yamux::Result<()>> + Send>>,
    to_peer: ReadHalf<DuplexStream>,
    from_peer: WriteHalf<DuplexStream>,
    journal: Journal,
}

impl Tunnel {
    pub fn new(local: Local) -> Self {
        let (bytes, messages) = duplex(CHUNK);
        let (to_peer, from_peer) = split(messages);
        Self {
            links: Box::pin(forward(bytes.compat(), local)),
            to_peer,
            from_peer,
            journal: Default::default(),
        }
    }

    /// 在一条消息流上转发，直到它结束或出错。可以中途放弃，再换一条消息流调用。
    ///
    /// 由字符串转来的错误表示会话本身坏了，换消息流也没有用。
    pub async fn run<R, W, E>(&mut self, mut incoming: R, mut outgoing: W) -> Result<(), E>
    where
        R: Stream<Item = Result<Bytes, E>> + Unpin,
        W: Sink<Bytes, Error = E> + Unpin,
        E: From<String>,
    {
        let Self { links, to_peer, from_peer, journal } = self;
        let journal = Mutex::new(journal);
        let journal = || journal.lock().unwrap();
        let (peer_ready, progress) = (Notify::new(), Notify::new());
        let send = async {
            // 双方先说明各自收到了哪里，再从对方缺的地方发起。
            let hello = journal().message(&[]);
            outgoing.send(hello).await?;
            peer_ready.notified().await;
            let missed = journal().unacked();
            for data in missed {
                let message = journal().message(&data);
                outgoing.send(message).await?;
            }
            let mut buffer = vec![0; CHUNK];
            loop {
                let has_room = journal().has_room();
                let message = tokio::select! {
                    len = to_peer.read(&mut buffer), if has_room => match len {
                        Ok(len @ 1..) => journal().record(&buffer[..len]),
                        _ => return Ok(()),
                    },
                    _ = progress.notified() => {
                        let mut journal = journal();
                        if !journal.ack_is_due() {
                            continue;
                        }
                        journal.message(&[])
                    }
                };
                outgoing.send(message).await?;
            }
        };
        // 本机来不及收时先排队，否则看不到后面的确认，两端会互相等。对端的留存有上限，所以不会越排越多。
        let (queue, mut queued) = mpsc::unbounded_channel::<Bytes>();
        let receive = async {
            while let Some(message) = incoming.next().await {
                let message = message?;
                let data = journal().open(message);
                let _ = queue.send(data.ok_or_else(|| E::from("两端的会话对不上".into()))?);
                peer_ready.notify_one();
                progress.notify_one();
            }
            Ok(())
        };
        let deliver = async {
            while let Some(mut data) = queued.recv().await {
                while !data.is_empty() {
                    let Ok(len) = from_peer.write(&data).await else { return Ok(()) };
                    data.advance(len);
                    journal().add_received(len);
                    progress.notify_one();
                }
            }
            Ok(())
        };
        tokio::select! {
            result = send => result,
            result = receive => result,
            result = deliver => result,
            result = links => result.map_err(|err| format!("转发出错: {err}").into()),
        }
    }
}

async fn forward(bytes: Compat<DuplexStream>, local: Local) -> yamux::Result<()> {
    let mode = match local {
        Local::Accept(_) => Mode::Client,
        Local::Connect(_) => Mode::Server,
    };
    // 断线会让 yamux 误以为网络延迟极大，窗口越调越大，所以要限制总量。
    let mut config = Config::default();
    config.set_max_num_streams(MAX_STREAMS).set_max_connection_receive_window(Some(RECEIVE_WINDOW));
    let mut connection = Connection::new(bytes, config, mode);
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
    use std::sync::atomic::{AtomicU32, Ordering};

    use futures_channel::mpsc as pipe;

    use super::*;

    async fn run(incoming: pipe::Receiver<Bytes>, outgoing: pipe::Sender<Bytes>, local: Local) {
        let outgoing = outgoing.sink_map_err(|err| err.to_string());
        let _ = Tunnel::new(local).run(incoming.map(Ok), outgoing).await;
    }

    async fn echo(server: UnixListener) {
        while let Ok((mut stream, _)) = server.accept().await {
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        }
    }

    /// 一端接受连接、另一端连到回显服务，返回可供连接的 socket 路径。
    async fn echo_through_tunnel(dir: &std::path::Path) -> PathBuf {
        let (target, front) = (dir.join("echo"), dir.join("front"));
        tokio::spawn(echo(UnixListener::bind(&target).unwrap()));
        let (a_out, b_in) = pipe::channel::<Bytes>(1);
        let (b_out, a_in) = pipe::channel::<Bytes>(1);
        let listener = UnixListener::bind(&front).unwrap();
        tokio::spawn(run(a_in, a_out, Local::Accept(vec![listener])));
        tokio::spawn(run(b_in, b_out, Local::Connect([target].into())));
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
        tokio::spawn(run(a_in, a_out, Local::Accept(listeners)));
        tokio::spawn(run(b_in, b_out, Local::Connect(targets.into())));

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

    /// 消息流每隔几十毫秒就断一次，路上的消息全部丢失，数据仍要完整。
    #[tokio::test]
    async fn nothing_is_lost_or_repeated_across_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let (target, front) = (dir.path().join("echo"), dir.path().join("front"));
        tokio::spawn(echo(UnixListener::bind(&target).unwrap()));
        let mut a = Tunnel::new(Local::Accept(vec![UnixListener::bind(&front).unwrap()]));
        let mut b = Tunnel::new(Local::Connect([target].into()));
        let reconnects = Arc::new(AtomicU32::new(0));
        let count = reconnects.clone();
        tokio::spawn(async move {
            loop {
                let (a_out, b_in) = pipe::channel::<Bytes>(4);
                let (b_out, a_in) = pipe::channel::<Bytes>(4);
                let round = count.fetch_add(1, Ordering::Relaxed) as u64;
                let a_run = a.run(a_in.map(Ok), a_out.sink_map_err(|err| err.to_string()));
                let b_run = b.run(b_in.map(Ok), b_out.sink_map_err(|err| err.to_string()));
                // 两端先后发现断开
                let a_run = tokio::time::timeout(Duration::from_millis(5 + round * 7 % 23), a_run);
                let b_run = tokio::time::timeout(Duration::from_millis(5 + round * 11 % 29), b_run);
                let (a_end, b_end) = tokio::join!(a_run, b_run);
                for end in [a_end, b_end].into_iter().flatten().filter_map(Result::err) {
                    assert!(!end.contains("会话") && !end.contains("转发"), "{end}");
                }
            }
        });

        let clients = (0..3u32).map(|seed| {
            let front = front.clone();
            tokio::spawn(async move {
                let sent: Vec<u8> =
                    (0..4_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761 + seed) >> 13) as u8).collect();
                let (mut reader, mut writer) = UnixStream::connect(front).await.unwrap().into_split();
                let expected = sent.clone();
                tokio::spawn(async move {
                    writer.write_all(&sent).await.unwrap();
                    writer.shutdown().await.unwrap();
                });
                let mut received = Vec::new();
                reader.read_to_end(&mut received).await.unwrap();
                assert!(received == expected, "收到 {} 字节", received.len());
            })
        });
        let all = futures_util::future::join_all(clients);
        for client in tokio::time::timeout(Duration::from_secs(60), all).await.unwrap() {
            client.unwrap();
        }
        assert!(reconnects.load(Ordering::Relaxed) > 5);
    }

    /// 留存满了要靠对端的确认才能继续发，所以本机来不及收数据时也要看到确认，否则两端互相等。
    #[tokio::test]
    async fn confirmations_are_seen_while_local_is_stuck() {
        let (mut local, messages) = duplex(CHUNK);
        let (to_peer, from_peer) = split(messages);
        let mut journal = Journal::default();
        while journal.has_room() {
            journal.record(&[0; CHUNK]);
        }
        let recorded = journal.unacked().concat().len() as u64;
        let links = Box::pin(std::future::pending());
        let mut tunnel = Tunnel { links, to_peer, from_peer, journal };

        let message = |confirmed: u64, data: &[u8]| Bytes::from([&confirmed.to_le_bytes(), data].concat());
        let incoming = [message(0, &[0; CHUNK * 2]), message(recorded, &[])].map(Ok::<_, String>);
        let incoming = futures_util::stream::iter(incoming).chain(futures_util::stream::pending());
        let (outgoing, mut sent) = pipe::unbounded::<Bytes>();
        local.write_all(b"next").await.unwrap(); // 一直不读 local
        let next_is_sent = async { while !sent.next().await.unwrap().ends_with(b"next") {} };
        tokio::select! {
            _ = tunnel.run(incoming, outgoing.sink_map_err(|err| err.to_string())) => panic!("不该停下"),
            result = tokio::time::timeout(Duration::from_secs(5), next_is_sent) => result.unwrap(),
        }
    }
}
