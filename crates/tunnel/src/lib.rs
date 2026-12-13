//! Forwards several unix socket connections over one message stream (WebSocket).
//!
//! The messages joined together form a yamux byte stream, with one yamux stream per connection and
//! separate flow control: if nobody reads one, only that one stops. Connections are only opened by
//! the [`Local::Accept`] side, and the first byte of a stream says which socket it is for.
//!
//! If the message stream breaks, another can take over, see [`Tunnel`]. Each message is the total
//! number of bytes received (8 bytes, little-endian) plus data.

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

/// The forwarding method, announced when connecting. Both ends must use the same one.
pub const PROTOCOL: &str = "yamux-resume";

const CHUNK: usize = 64 * 1024;
/// Beyond this number yamux closes the whole message stream, so stop accepting new connections at
/// `MAX_LINKS`.
const MAX_STREAMS: usize = 256;
const MAX_LINKS: usize = 200;
/// Receive windows of all connections combined. Each stream needs at least 256 KiB.
const RECEIVE_WINDOW: usize = 128 * 1024 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

pub enum Local {
    /// New connections on these sockets are passed to the other side.
    Accept(Vec<UnixListener>),
    /// For every new connection from the other side, connects to the socket at the same index.
    Connect(Arc<[PathBuf]>),
}

/// A session. It survives the message stream: a new one continues where the old one broke, and
/// programs on both ends only notice a pause.
///
/// Dropping it closes all connections.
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

    /// Forwards over a message stream until it ends or fails. May be dropped midway and called
    /// again with another stream.
    ///
    /// An error made from a string means the session itself is broken, and another message stream
    /// will not help.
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
            // Both sides first say how much they received, then resume from what the other is
            // missing.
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
        // Queue data when this machine cannot keep up, or later acknowledgements would go unseen
        // and both ends would wait for each other. The data the other side keeps is limited, so the
        // queue cannot grow forever.
        let (queue, mut queued) = mpsc::unbounded_channel::<Bytes>();
        let receive = async {
            while let Some(message) = incoming.next().await {
                let message = message?;
                let data = journal().open(message);
                let _ = queue
                    .send(data.ok_or_else(|| E::from("the two ends disagree about the session".into()))?);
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
            result = links => result.map_err(|err| format!("forwarding failed: {err}").into()),
        }
    }
}

async fn forward(bytes: Compat<DuplexStream>, local: Local) -> yamux::Result<()> {
    let mode = match local {
        Local::Accept(_) => Mode::Client,
        Local::Connect(_) => Mode::Server,
    };
    // Disconnections make yamux believe the latency is huge and it keeps enlarging its windows, so
    // the total has to be limited.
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

/// Forward each direction until it ends: when one side can no longer write, the other may still
/// have final data to deliver.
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

/// Waits for a new connection on any of the sockets and also returns which one it was.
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
            // Most likely out of file descriptors, which takes a while to clear up.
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

    /// One end accepts connections and the other connects to an echo server. Returns the path of
    /// the socket to connect to.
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
        // Writes without reading: nobody takes the echoed data, so it backs up until nothing more
        // can be written.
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

    /// The message stream breaks every few dozen milliseconds and loses all messages in flight, yet
    /// the data must stay complete.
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
                // The two ends notice the break at different times
                let a_run = tokio::time::timeout(Duration::from_millis(5 + round * 7 % 23), a_run);
                let b_run = tokio::time::timeout(Duration::from_millis(5 + round * 11 % 29), b_run);
                let (a_end, b_end) = tokio::join!(a_run, b_run);
                for end in [a_end, b_end].into_iter().flatten().filter_map(Result::err) {
                    assert!(!end.contains("session") && !end.contains("forwarding"), "{end}");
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
                assert!(received == expected, "received {} bytes", received.len());
            })
        });
        let all = futures_util::future::join_all(clients);
        for client in tokio::time::timeout(Duration::from_secs(60), all).await.unwrap() {
            client.unwrap();
        }
        assert!(reconnects.load(Ordering::Relaxed) > 5);
    }

    /// Once the kept data is full, sending depends on the other side's acknowledgements. They must
    /// be seen even while this machine cannot keep up with incoming data, or both ends would wait
    /// for each other.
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
        local.write_all(b"next").await.unwrap(); // never read from local
        let next_is_sent = async { while !sent.next().await.unwrap().ends_with(b"next") {} };
        tokio::select! {
            _ = tunnel.run(incoming, outgoing.sink_map_err(|err| err.to_string())) => panic!("should not stop"),
            result = tokio::time::timeout(Duration::from_secs(5), next_is_sent) => result.unwrap(),
        }
    }
}
