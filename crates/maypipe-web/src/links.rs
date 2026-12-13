//! 在一条 WebSocket 上转发 waypipe 的多条连接。
//!
//! 每条消息 = 4 字节小端连接号 + 数据；没有数据表示这条连接已关闭。连接号为 0 的是网页发来的
//! 控制消息：要控制的连接号 + [`Control`]。网页一端见 `static/main.ts`。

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

/// 网页发给一条连接的数据。不限长度：网页只发输入和确认，数据很少；限了的话，一个卡住的程序会拖住其他程序。
struct Link {
    data: mpsc::UnboundedSender<Bytes>,
    controls: mpsc::UnboundedSender<Control>,
}

/// 一直转发到网页断开或出错。返回时所有连接都会关闭。`encoder` 是视频编码服务的 socket。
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
                // 多半是文件描述符用完了，等一会儿才会好转。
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

/// 转发一条连接，任何一边关闭就结束，返回连接号。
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
                eprintln!("连接 {id}: {err}");
            }
        }
        () = input(from_page, writer) => {}
    }
    let _ = to_page.send(message(id, &[])).await;
    id
}

/// 把程序的消息和画面发给网页，直到程序或网页关闭连接。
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
            // 先看控制消息：程序随后的消息可能要用到它。
            biased;
            control = controls.recv() => match control {
                Some(control) => screen.control(control),
                None => return Ok(()),
            },
            length = reader.read(&mut buffer) => {
                // 程序被强行结束时会读出错，也算关闭。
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

/// 把网页的数据写给程序，直到网页关闭连接。
async fn input(mut from_page: mpsc::UnboundedReceiver<Bytes>, mut writer: OwnedWriteHalf) {
    while let Some(data) = from_page.recv().await {
        if writer.write_all(&data).await.is_err() {
            // 程序可能已经退出，但它最后的数据还要读完。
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

    /// waypipe 的开头，只有压缩方式有用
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
