//! The page that shows remote Wayland programs, and the server's end of its connection.
//!
//! The changed parts of each picture are picked out and recompressed here. The Wayland server and
//! the drawing live in the page, see `static/`.

pub mod ime;
mod links;
mod picture;
mod screen;
mod video;

use std::{future::Future, path::PathBuf, time::Duration};

use axum::{
    extract::ws::{Message, WebSocket},
    http::header::{CACHE_CONTROL, CONTENT_TYPE, REFERRER_POLICY},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use bytes::Bytes;
use futures_util::{stream, SinkExt, Stream, StreamExt};
use tokio::{
    net::UnixListener,
    sync::mpsc,
    time::{interval, timeout},
};

/// Tells the page that the program ended; the page shows it in its own language.
pub const EXITED: &str = "exited";
/// Tells the page that another display shows the programs now.
pub const REPLACED: &str = "replaced";

/// Connections drop silently after sleep or a network change. Regular pings detect that; browsers
/// answer them automatically.
const PING: Duration = Duration::from_secs(20);
const LOST: Duration = Duration::from_secs(60);
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(5);

/// Files used by the page. `main.js` is bundled by `build.rs`.
const PAGES: &[(&str, &str, &str)] = &[
    ("main.js", "text/javascript", include_str!(concat!(env!("OUT_DIR"), "/main.js"))),
    ("us.xkb", "text/plain", include_str!("../static/us.xkb")),
    ("dvorak.xkb", "text/plain", include_str!("../static/dvorak.xkb")),
];
const INDEX: &str = include_str!("../static/index.html");

/// The files of the page. `path` is where it is, ending in a slash; the page connects to `connect`
/// there.
pub fn files<S: Clone + Send + Sync + 'static>(path: &str) -> Router<S> {
    PAGES.iter().fold(Router::new(), |site, &(name, mime, content)| {
        site.route(&format!("{path}{name}"), get(move || async move { file(mime, content) }))
    })
}

pub fn index() -> Response {
    file("text/html; charset=utf-8", INDEX)
}

fn file(mime: &'static str, content: &'static str) -> Response {
    let headers = [(CONTENT_TYPE, mime), (CACHE_CONTROL, "no-store"), (REFERRER_POLICY, "no-referrer")];
    (headers, content).into_response()
}

/// Shows the programs that connect to `listener` until the page is closed. `ended` ends it earlier,
/// with what to tell the page: one of the above, or a text for the user. `encoder` is the socket of
/// a video encoding service.
pub async fn show(
    mut socket: WebSocket,
    listener: UnixListener,
    encoder: Option<PathBuf>,
    ended: impl Future<Output = String>,
) {
    let outcome = {
        let (mut to_page, from_page) = (&mut socket).split();
        let (queue, mut queued) = mpsc::channel(1);
        let send = async {
            let mut ping = interval(PING);
            loop {
                let message = tokio::select! {
                    Some(data) = queued.recv() => Message::Binary(data),
                    _ = ping.tick() => Message::Ping(Bytes::new()),
                };
                if let Err(err) = to_page.send(message).await {
                    return err;
                }
            }
        };
        tokio::select! {
            result = links::run(listener, Box::pin(contents(from_page)), queue, encoder) => {
                result.err().map(|err| err.to_string())
            }
            err = send => Some(err.to_string()),
            reason = ended => Some(reason),
        }
    };
    let _ = timeout(GOODBYE_TIMEOUT, async {
        if let Some(reason) = outcome {
            let _ = socket.send(Message::text(reason)).await;
        }
        let _ = socket.send(Message::Close(None)).await;
    })
    .await;
}

/// Data from the page. Too long without any message, including ping replies, counts as
/// disconnected.
fn contents(
    messages: impl Stream<Item = Result<Message, axum::Error>> + Unpin,
) -> impl Stream<Item = Result<Bytes, axum::Error>> {
    stream::unfold(messages, |mut messages| async {
        loop {
            let item = match timeout(LOST, messages.next()).await {
                Ok(Some(Ok(Message::Binary(data)))) => Ok(data),
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(err))) => Err(err),
                Ok(None) => return None,
                Err(_) => Err(axum::Error::new(std::io::Error::from(std::io::ErrorKind::TimedOut))),
            };
            return Some((item, messages));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn silent_connection_counts_as_lost() {
        let pong = || Ok(Message::Pong(Bytes::new()));
        let messages = stream::iter([pong(), Ok(Message::Binary(vec![1].into()))]).chain(stream::pending());
        let mut contents = Box::pin(contents(Box::pin(messages)));
        assert_eq!(contents.next().await.unwrap().unwrap(), vec![1]);
        assert!(contents.next().await.unwrap().is_err());
    }
}
