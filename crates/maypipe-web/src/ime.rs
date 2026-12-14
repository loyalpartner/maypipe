//! Relays between the page and text fields that the page cannot see. Both sides send one JSON object
//! per message (line).
//!
//! They are inside a remote desktop, which shows itself as a single window and has an input method
//! that listens for us, or belong to programs that use IBus.

use std::{io, path::Path, time::Duration};

use axum::extract::ws::{Message, WebSocket};
use futures_util::StreamExt;
pub use ibus::Server as Ibus;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::sleep,
};

const RETRY: Duration = Duration::from_secs(1);

/// Relays until either side disconnects. The input method may start later than the page, so wait
/// for it first.
pub async fn relay_desktop(mut page: WebSocket, path: &Path) -> io::Result<()> {
    let socket = loop {
        match UnixStream::connect(path).await {
            Ok(socket) => break socket,
            Err(_) => sleep(RETRY).await,
        }
        if page.send(Message::Ping(Default::default())).await.is_err() {
            return Ok(());
        }
    };
    relay(page, socket).await
}

pub async fn relay_ibus(page: WebSocket, ibus: &Ibus) -> io::Result<()> {
    let socket = ibus.connect_display()?;
    socket.set_nonblocking(true)?;
    relay(page, UnixStream::from_std(socket)?).await
}

async fn relay(mut page: WebSocket, socket: UnixStream) -> io::Result<()> {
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
