//! Forwards waypipe's connections over a single WebSocket.
//!
//! Each message is a 4-byte little-endian connection number followed by data; no data means the
//! connection has closed. Number 0 marks control messages from the page: the number of the
//! connection to control, then a [`Control`]. For the page's side see `static/main.ts`.

use std::{collections::HashMap, io, path::PathBuf, time::Duration};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        unix::{OwnedReadHalf, OwnedWriteHalf},
        UnixListener, UnixStream,
    },
    sync::mpsc,
    task::JoinSet,
    time::{sleep_until, Instant},
};

use crate::screen::{Control, Screen};

const CHUNK: usize = 256 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Data from the page for one connection. Unbounded: the page only sends input and
/// acknowledgements, which are small, and with a limit one stuck program would hold up the others.
struct Link {
    data: mpsc::UnboundedSender<Bytes>,
    controls: mpsc::UnboundedSender<Control>,
}

/// Forwards until the page disconnects or an error occurs. All connections are closed on return.
/// `encoder` is the socket of the video encoding service.
pub async fn run<E>(
    listener: UnixListener,
    mut from_page: impl Stream<Item = Result<Bytes, E>> + Unpin,
    to_page: mpsc::Sender<Bytes>,
    encoder: Option<PathBuf>,
) -> Result<(), E> {
    let mut links: HashMap<u32, Link> = HashMap::new();
    let mut tasks = JoinSet::new();
    let mut last_id = 0;
    loop {
        tokio::select! {
            message = from_page.next() => {
                let Some(message) = message else { return Ok(()) };
                let mut data = message?;
                let Ok(id) = data.try_get_u32_le() else { continue };
                if id == 0 {
                    let link = data.try_get_u32_le().ok().and_then(|id| links.get(&id));
                    if let (Some(link), Some(control)) = (link, Control::parse(data)) {
                        let _ = link.controls.send(control);
                    }
                } else if data.is_empty() {
                    links.remove(&id);
                } else if let Some(link) = links.get(&id) {
                    let _ = link.data.send(data);
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    last_id += 1;
                    let (data, from_page) = mpsc::unbounded_channel();
                    let (sender, controls) = mpsc::unbounded_channel();
                    links.insert(last_id, Link { data, controls: sender });
                    let to_page = to_page.clone();
                    tasks.spawn(forward(last_id, socket, from_page, controls, to_page, encoder.clone()));
                }
                // Most likely out of file descriptors, which takes a while to clear up.
                Err(_) => tokio::time::sleep(ACCEPT_RETRY).await,
            },
            Some(closed) = tasks.join_next() => {
                if let Ok(id) = closed {
                    links.remove(&id);
                }
            }
        }
    }
}

/// Forwards one connection until either side closes it, and returns its number.
async fn forward(
    id: u32,
    socket: UnixStream,
    from_page: mpsc::UnboundedReceiver<Bytes>,
    controls: mpsc::UnboundedReceiver<Control>,
    to_page: mpsc::Sender<Bytes>,
    encoder: Option<PathBuf>,
) -> u32 {
    let (reader, writer) = socket.into_split();
    tokio::select! {
        result = show(id, reader, controls, &to_page, encoder) => {
            if let Err(err) = result {
                eprintln!("connection {id}: {err}");
            }
        }
        () = input(from_page, writer) => {}
    }
    let _ = to_page.send(message(id, &[])).await;
    id
}

/// Sends the program's messages and pictures to the page until either of them closes the
/// connection.
async fn show(
    id: u32,
    mut reader: OwnedReadHalf,
    mut controls: mpsc::UnboundedReceiver<Control>,
    to_page: &mpsc::Sender<Bytes>,
    encoder: Option<PathBuf>,
) -> io::Result<()> {
    let mut screen = Screen::new(encoder)?;
    let mut buffer = vec![0; CHUNK];
    loop {
        let later = loop {
            match screen.next().await? {
                Ok(picture) if to_page.send(message(id, &picture)).await.is_err() => return Ok(()),
                Ok(_) => {}
                Err(later) => break later,
            }
        };
        tokio::select! {
            // Control messages first: the program's next messages may depend on them.
            biased;
            control = controls.recv() => match control {
                Some(control) => screen.control(control),
                None => return Ok(()),
            },
            length = reader.read(&mut buffer) => {
                // A killed program shows up as a read error, which also counts as closing.
                let Ok(length @ 1..) = length else { return Ok(()) };
                let output = screen.receive(&buffer[..length])?;
                if !output.is_empty() && to_page.send(message(id, &output)).await.is_err() {
                    return Ok(());
                }
            }
            () = sleep_until(later.unwrap_or_else(Instant::now)), if later.is_some() => {}
        }
    }
}

/// Writes the page's data to the program until the page closes the connection.
async fn input(mut from_page: mpsc::UnboundedReceiver<Bytes>, mut writer: OwnedWriteHalf) {
    while let Some(data) = from_page.recv().await {
        if writer.write_all(&data).await.is_err() {
            // The program may have exited already, but its last data still has to be read.
            return std::future::pending().await;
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
    use futures_util::stream;

    use super::*;

    /// waypipe's header; only the compression method matters
    const GREETING: [u8; 16] = [0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    #[tokio::test]
    async fn stuck_program_does_not_block_others_and_closing_is_passed_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("waypipe");
        let listener = UnixListener::bind(&path).unwrap();
        let (page, from_page) = mpsc::unbounded_channel::<Bytes>();
        let from_page = Box::pin(stream::unfold(from_page, |mut page| async {
            page.recv().await.map(|message| (Ok::<_, ()>(message), page))
        }));
        let (to_page, mut received) = mpsc::channel(1);
        tokio::spawn(run(listener, from_page, to_page, None));

        let test = async {
            let _stuck = UnixStream::connect(&path).await.unwrap();
            for _ in 0..100 {
                page.send(message(1, &[0; CHUNK])).unwrap();
            }
            let mut program = UnixStream::connect(&path).await.unwrap();
            program.write_all(&GREETING).await.unwrap();
            assert_eq!(received.recv().await.unwrap(), message(2, &GREETING));
            page.send(message(2, b"ok")).unwrap();
            let mut reply = [0; 2];
            program.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ok");
            drop(program);
            assert_eq!(received.recv().await.unwrap(), b"\x02\0\0\0"[..]);

            let mut closed_by_page = UnixStream::connect(&path).await.unwrap();
            closed_by_page.write_all(&GREETING).await.unwrap();
            assert_eq!(received.recv().await.unwrap(), message(3, &GREETING));
            page.send(message(3, b"")).unwrap();
            assert_eq!(closed_by_page.read(&mut reply).await.unwrap(), 0);
        };
        tokio::time::timeout(Duration::from_secs(5), test).await.unwrap();
    }
}
