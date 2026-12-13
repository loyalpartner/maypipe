//! Relays between the page and the input method inside the remote desktop. Both sides send one JSON
//! object per message (line).
//!
//! A desktop shows itself as a single window, so the page cannot see the text fields inside it and
//! has to connect to its input method separately.

use std::{io, path::Path, time::Duration};

use axum::extract::ws::{Message, WebSocket};
use futures_util::StreamExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::sleep,
};

const RETRY: Duration = Duration::from_secs(1);

/// Relays until either side disconnects. The input method may start later than the page, so wait
/// for it first.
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
