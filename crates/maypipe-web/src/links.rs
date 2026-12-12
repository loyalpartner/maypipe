//! 在一条 WebSocket 上转发 waypipe 的多条连接。
//!
//! 每条消息 = 4 字节小端连接号 + 数据；没有数据表示这条连接已关闭。网页一端见 `static/main.ts`。

use std::{collections::HashMap, time::Duration};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::mpsc,
    task::JoinSet,
};

const CHUNK: usize = 64 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// 一直转发到网页断开或出错。返回时所有连接都会关闭。
pub async fn run<E>(
    listener: UnixListener,
    mut from_page: impl Stream<Item = Result<Bytes, E>> + Unpin,
    to_page: mpsc::Sender<Bytes>,
) -> Result<(), E> {
    let mut links = HashMap::new();
    let mut tasks = JoinSet::new();
    let mut last_id = 0;
    loop {
        tokio::select! {
            message = from_page.next() => {
                let Some(message) = message else { return Ok(()) };
                let mut data = message?;
                let Ok(id) = data.try_get_u32_le() else { continue };
                if data.is_empty() {
                    links.remove(&id);
                } else if let Some(link) = links.get(&id) {
                    let _ = mpsc::UnboundedSender::send(link, data);
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    last_id += 1;
                    // 不限长度：网页只发输入和确认，数据很少；限了的话，一个卡住的程序会拖住其他程序。
                    let (link, from_page) = mpsc::unbounded_channel();
                    links.insert(last_id, link);
                    tasks.spawn(forward(last_id, socket, from_page, to_page.clone()));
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
    mut from_page: mpsc::UnboundedReceiver<Bytes>,
    to_page: mpsc::Sender<Bytes>,
) -> u32 {
    let (mut reader, mut writer) = socket.into_split();
    let send = async {
        let mut buffer = vec![0; CHUNK];
        while let Ok(len @ 1..) = reader.read(&mut buffer).await {
            if to_page.send(message(id, &buffer[..len])).await.is_err() {
                break;
            }
        }
    };
    let receive = async {
        while let Some(data) = from_page.recv().await {
            if writer.write_all(&data).await.is_err() {
                // 程序可能已经退出，但它最后的数据还要读完。
                return std::future::pending().await;
            }
        }
    };
    tokio::select! {
        () = send => {}
        () = receive => {}
    }
    let _ = to_page.send(message(id, &[])).await;
    id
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
        tokio::spawn(run(listener, from_page, to_page));

        let test = async {
            let _stuck = UnixStream::connect(&path).await.unwrap();
            for _ in 0..100 {
                page.send(message(1, &[0; CHUNK])).unwrap();
            }
            let mut program = UnixStream::connect(&path).await.unwrap();
            program.write_all(b"hi").await.unwrap();
            assert_eq!(received.recv().await.unwrap(), b"\x02\0\0\0hi"[..]);
            page.send(message(2, b"ok")).unwrap();
            let mut reply = [0; 2];
            program.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ok");
            drop(program);
            assert_eq!(received.recv().await.unwrap(), b"\x02\0\0\0"[..]);

            let mut closed_by_page = UnixStream::connect(&path).await.unwrap();
            closed_by_page.write_all(b"hi").await.unwrap();
            assert_eq!(received.recv().await.unwrap(), b"\x03\0\0\0hi"[..]);
            page.send(message(3, b"")).unwrap();
            assert_eq!(closed_by_page.read(&mut reply).await.unwrap(), 0);
        };
        tokio::time::timeout(Duration::from_secs(5), test).await.unwrap();
    }
}
