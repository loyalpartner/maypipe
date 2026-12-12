//! 在网页和远端桌面里的输入法之间转发，两边都是一条消息（一行）一段 JSON。
//!
//! 桌面只是把自己显示成一个窗口，网页看不到里面的输入框，所以要另外连到它的输入法。

use std::{io, path::Path, time::Duration};

use axum::extract::ws::{Message, WebSocket};
use futures_util::StreamExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::sleep,
};

const RETRY: Duration = Duration::from_secs(1);

/// 一直转发到有一边断开。输入法可能比网页启动得晚，先等它。
pub async fn relay(mut page: WebSocket, path: &Path) -> io::Result<()> {
    let socket = loop {
        match UnixStream::connect(path).await {
            Ok(socket) => break socket,
            Err(_) => sleep(RETRY).await,
        }
        if page.send(Message::Ping(Default::default())).await.is_err() {
            return Ok(());
        }
    };
    let (reader, mut writer) = socket.into_split();
    let mut lines = BufReader::new(reader).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                if page.send(Message::text(line)).await.is_err() {
                    return Ok(());
                }
            }
            message = page.next() => match message {
                Some(Ok(Message::Text(text))) => writer.write_all(format!("{text}\n").as_bytes()).await?,
                Some(Ok(_)) => {}
                _ => return Ok(()),
            },
        }
    }
}
