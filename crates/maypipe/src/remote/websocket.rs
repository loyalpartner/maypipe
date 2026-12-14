//! Connects to the remote side over WebSocket instead of ssh.

use std::{
    cell::Cell,
    error::Error,
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    future::Future,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    pin::pin,
    time::{Duration, SystemTime},
};

use futures_util::{stream::SplitStream, SinkExt, StreamExt};
use serde::Deserialize;
use tokio::{
    net::TcpStream,
    runtime::Runtime,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        self,
        client::IntoClientRequest,
        http::HeaderValue,
        protocol::{frame::coding::CloseCode, CloseFrame},
        Bytes, Message, Utf8Bytes,
    },
    MaybeTlsStream, WebSocketStream,
};
use tunnel::Tunnel;

use crate::{config::Appearance, remote::app_info};

use crate::i18n::{pick, tr};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The remote side sends a ping at least every 5 seconds; silence for this long means the
/// connection is gone.
const LOST: Duration = Duration::from_secs(15);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);
const GOODBYE: Duration = Duration::from_secs(1);
const GOING: CloseFrame = CloseFrame { code: CloseCode::Normal, reason: Utf8Bytes::from_static("") };

/// The remote side uses this to say that the session has ended, with a reason for the user. Other
/// close codes come from gateways in between, and reconnecting is fine.
const FAILED: CloseCode = CloseCode::Library(4000);

/// Request and response header for the session number: given by the server on the first connection
/// and sent back when reconnecting.
const SESSION: &str = "maypipe-session";

const USAGE: &str = "Usage: maypipe [--tray] [-c COMPRESSION] https://TOKEN@HOST";
const USAGE_ZH: &str = "用法: maypipe [--tray] [-c 压缩方式] https://令牌@主机";

#[derive(Debug, PartialEq)]
pub struct Target {
    url: String,
    token: String,
    compress: String,
}

impl Target {
    /// Returns the connection target if the last argument is a web address; otherwise the arguments
    /// are for waypipe.
    pub fn parse(args: &[OsString]) -> Result<Option<Self>, String> {
        let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        let Some((address, options)) = args.split_last() else { return Ok(None) };
        let (scheme, rest) = if let Some(rest) = address.strip_prefix("https://") {
            ("wss", rest)
        } else if let Some(rest) = address.strip_prefix("http://") {
            ("ws", rest)
        } else {
            return Ok(None);
        };
        if options.iter().any(|option| option == "ssh") {
            // the address is an argument of the remote program, as in `ssh host firefox
            // https://...`
            return Ok(None);
        }
        let compress = match options.iter().map(AsRef::as_ref).collect::<Vec<&str>>()[..] {
            [] => "lz4",
            ["-c" | "--compress", value] => value,
            _ => return Err(pick(USAGE, USAGE_ZH).into()),
        };
        let (token, host) = rest.trim_end_matches('/').split_once('@').ok_or(pick(USAGE, USAGE_ZH))?;
        if token.is_empty() || host.is_empty() || host.contains('/') {
            return Err(pick(USAGE, USAGE_ZH).into());
        }
        if scheme == "ws" && !matches!(host.split(':').next(), Some("localhost" | "127.0.0.1")) {
            return Err(pick(
                "the token must not be sent unencrypted; use https://",
                "令牌不能明文传输，请使用 https://",
            )
            .into());
        }
        Ok(Some(Self {
            url: format!("{scheme}://{host}/connect"),
            token: token.into(),
            compress: compress.into(),
        }))
    }

    /// The remote address without the token, which display processes use to identify the machine.
    pub fn address(&self) -> OsString {
        let host = self.url.split('/').nth(2).unwrap_or_default();
        format!("https://{host}").into()
    }

    /// The curl configuration for sending files, see [`Remote`](crate::remote::files::Remote). Only
    /// readable by the user.
    pub fn save_curl_config(&self, path: &Path) -> std::io::Result<()> {
        let url = self.url.replacen("ws", "http", 1) + "/files";
        // inside curl's quotes only backslashes and quotes need escaping
        let quote = |text: String| text.replace('\\', r"\\").replace('"', r#"\""#);
        let header = quote(format!("Authorization: Bearer {}", self.token));
        let config = format!("url = \"{}\"\nheader = \"{header}\"\n", quote(url));
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(config.as_bytes())
    }

    /// With `session`, resumes that session; otherwise starts a new one.
    async fn connect(
        &self,
        session: Option<&HeaderValue>,
    ) -> Result<(Socket, Option<HeaderValue>), ConnectError> {
        use ConnectError::{Refused, Unreachable};
        let header = |value: &str| HeaderValue::from_str(value).map_err(|err| Refused(err.to_string()));
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|err| Refused(tr!("invalid address: {err}", "网址不对: {err}")))?;
        let headers = request.headers_mut();
        headers.insert("authorization", header(&format!("Bearer {}", self.token))?);
        headers.insert("maypipe-compress", header(&self.compress)?);
        headers.insert("maypipe-tunnel", HeaderValue::from_static(tunnel::PROTOCOL));
        if let Some(session) = session {
            headers.insert(SESSION, session.clone());
        }
        match timeout(CONNECT_TIMEOUT, connect_async_with_config(request, None, true)).await {
            Ok(Ok((socket, response))) => Ok((socket, response.headers().get(SESSION).cloned())),
            Ok(Err(tungstenite::Error::Http(response))) => {
                let body = response.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default();
                let reason = tr!(
                    "the remote side refused the connection ({}) {body}",
                    "远端拒绝连接（{}）{body}",
                    response.status()
                );
                // 5xx mostly means the gateway or application is not ready yet; 408 and 429 ask us
                // to come back later.
                let status = response.status();
                let refused = status.is_client_error() && !matches!(status.as_u16(), 408 | 429);
                Err(if refused { Refused(reason) } else { Unreachable(reason) })
            }
            Ok(Err(err)) => Err(Unreachable(tr!("failed to connect: {err}", "连接失败: {err}"))),
            Err(_) => Err(Unreachable(pick("connecting timed out", "连接超时").into())),
        }
    }

    /// Keeps trying until connected, and gives up only when clearly refused.
    async fn reconnect(&self, session: &HeaderValue) -> Result<Socket, String> {
        let mut delay = Duration::from_secs(1);
        let mut failures = 0;
        let mut last_failure = String::new();
        loop {
            match self.connect(Some(session)).await {
                Ok((socket, _)) => {
                    tracing::warn!("reconnected (after {failures} failures, the last one: {last_failure:?})");
                    return Ok(socket);
                }
                Err(ConnectError::Refused(reason)) => return Err(reason),
                Err(ConnectError::Unreachable(reason)) => {
                    tracing::info!("not connected yet: {reason}");
                    failures += 1;
                    last_failure = reason;
                }
            }
            sleep(delay).await;
            delay = (delay * 2).min(MAX_RETRY_DELAY);
        }
    }

    pub fn waypipe_args(&self, socket: &Path) -> Vec<OsString> {
        vec!["-c".into(), self.compress.clone().into(), "-s".into(), socket.into(), "client".into()]
    }
}

/// Text messages from the remote side, as JSON.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Notice {
    /// The program's name and icon; the content is in the binary message that follows.
    AppInfo { app_id: String },
    /// The window appearance the user changed on the web page.
    Appearance(Appearance),
}

/// Where to forward to on this machine.
pub struct Local {
    pub waypipe: PathBuf,
    pub ibus: PathBuf,
    /// Absent when the tray is not used
    pub tray: Option<PathBuf>,
    /// The window appearance is written to this file, which display processes watch.
    pub appearance: PathBuf,
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Connection {
    runtime: Runtime,
    target: Target,
    socket: Socket,
    /// Used to resume the session when reconnecting. If the server gave none, reconnecting is
    /// impossible.
    session: Option<HeaderValue>,
}

/// Why connecting failed
enum ConnectError {
    /// The server clearly refused; trying again is pointless
    Refused(String),
    Unreachable(String),
}

/// Why forwarding stopped
#[derive(Debug, PartialEq)]
enum End {
    /// The remote program exited normally
    Exited,
    /// The session has ended; reconnecting is pointless
    Closed(String),
    /// The network connection was lost
    Lost(String),
}

impl From<String> for End {
    fn from(reason: String) -> Self {
        Self::Closed(reason)
    }
}

impl Connection {
    pub fn open(target: Target) -> Result<Self, Box<dyn Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        match runtime.block_on(target.connect(None)) {
            Ok((socket, session)) => Ok(Self { runtime, target, socket, session }),
            Err(ConnectError::Refused(reason) | ConnectError::Unreachable(reason)) => Err(reason.into()),
        }
    }

    /// Forwards the remote side's connections to waypipe, the IBus service and the tray on this
    /// machine, reconnecting when needed, until the session ends or `stop` completes. Returns `Ok`
    /// if the remote program exited normally. Calls `disconnected` on losing and regaining the
    /// connection.
    pub fn forward(self, local: Local, stop: impl Future, disconnected: impl Fn(bool)) -> Result<(), String> {
        let Self { runtime, target, mut socket, session } = self;
        let address = target.address();
        // This order is agreed with the remote side and must not change. If later ones are missing,
        // the matching remote connections are simply closed.
        let sockets = [local.waypipe, local.ibus].into_iter().chain(local.tray).collect();
        let mut stop = pin!(stop);
        runtime.block_on(async {
            let mut tunnel = Tunnel::new(tunnel::Local::Connect(sockets));
            loop {
                let end = tokio::select! {
                    end = transfer(&mut tunnel, &mut socket, &address, &local.appearance) => end,
                    _ = &mut stop => {
                        // Say goodbye, or the remote side would keep the program waiting for us to
                        // reconnect. Leaving before it has answered could discard the message.
                        let goodbye = async {
                            let _ = socket.close(Some(GOING)).await;
                            while let Some(Ok(_)) = socket.next().await {}
                        };
                        let _ = timeout(GOODBYE, goodbye).await;
                        return Ok(());
                    }
                };
                let reason = match end {
                    End::Exited => return Ok(()),
                    End::Closed(reason) => return Err(reason),
                    End::Lost(reason) => reason,
                };
                let Some(session) = &session else { return Err(reason) };
                disconnected(true);
                socket = tokio::select! {
                    connected = target.reconnect(session) => connected?,
                    _ = &mut stop => return Ok(()),
                };
                disconnected(false);
            }
        })
    }
}

/// Forwards over one WebSocket until it disconnects.
async fn transfer(tunnel: &mut Tunnel, socket: &mut Socket, address: &OsStr, appearance: &Path) -> End {
    // Use the system time; `Instant` does not count time the Mac spends asleep.
    let connected = SystemTime::now();
    let last_message = Cell::new(connected);
    let (sink, stream) = socket.split();
    let outgoing = sink
        .sink_map_err(|err| End::Lost(format!("sending failed: {err}")))
        .with(|data| async { Ok(Message::Binary(data)) });
    let reader = Reader { stream, address, appearance, last_message: &last_message };
    let incoming = futures_util::stream::unfold(reader, |mut reader| async move {
        let data = reader.next().await;
        Some((data, reader))
    });
    let end = match tunnel.run(Box::pin(incoming), Box::pin(outgoing)).await {
        Ok(()) => End::Closed(pick("forwarding has stopped", "转发已停止").into()),
        Err(end) => end,
    };
    if let End::Closed(reason) | End::Lost(reason) = &end {
        let seconds = |since: SystemTime| since.elapsed().unwrap_or_default().as_secs();
        tracing::warn!(
            "disconnected: {reason} (connected for {} s, last message {} s ago)",
            seconds(connected),
            seconds(last_message.get()),
        );
    }
    end
}

/// Takes the data to forward out of the WebSocket and handles other messages on the spot.
struct Reader<'a> {
    stream: SplitStream<&'a mut Socket>,
    address: &'a OsStr,
    appearance: &'a Path,
    last_message: &'a Cell<SystemTime>,
}

impl Reader<'_> {
    async fn next(&mut self) -> Result<Bytes, End> {
        let mut app_info_for: Option<String> = None;
        loop {
            let message = timeout(LOST, self.stream.next())
                .await
                .map_err(|_| End::Lost(format!("nothing received for {} s", LOST.as_secs())))?
                .ok_or_else(|| End::Lost("the connection ended without a close message".into()))?
                .map_err(|err| End::Lost(format!("receiving failed: {err}")))?;
            self.last_message.set(SystemTime::now());
            match message {
                Message::Binary(data) => match app_info_for.take() {
                    Some(app_id) => app_info::store(self.address, &app_id, &data),
                    None => return Ok(data),
                },
                Message::Text(text) => match serde_json::from_str(&text) {
                    Ok(Notice::AppInfo { app_id }) => app_info_for = Some(app_id),
                    Ok(Notice::Appearance(new)) => new.save(self.appearance),
                    Err(err) => tracing::warn!("unknown message from the remote side: {err}"),
                },
                Message::Close(Some(close)) if close.code == CloseCode::Normal => return Err(End::Exited),
                Message::Close(Some(close)) if close.code == FAILED => {
                    return Err(End::Closed(close.reason.to_string()))
                }
                Message::Close(close) => {
                    let code = close.map_or("no reason given".into(), |close| close.code.to_string());
                    return Err(End::Lost(format!("the connection was closed ({code})")));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };

    use tungstenite::{
        handshake::server::{Request, Response},
        WebSocket,
    };

    use super::*;

    type Server = WebSocket<TcpStream>;

    /// The first connection hands out a session number, which later ones must bring back.
    fn accept(listener: &TcpListener, resuming: bool) -> Server {
        let check = |request: &Request, mut response: Response| {
            assert_eq!(request.headers().get(SESSION).is_some_and(|id| id == "s1"), resuming);
            response.headers_mut().insert(SESSION, HeaderValue::from_static("s1"));
            Ok(response)
        };
        tungstenite::accept_hdr(listener.accept().unwrap().0, check).unwrap()
    }

    fn close(mut socket: Server, code: CloseCode, reason: &'static str) {
        socket.close(Some(CloseFrame { code, reason: reason.into() })).unwrap();
    }

    /// The server behaves as `server` says; returns the result of `forward` and the disconnections
    /// along the way.
    fn forward(server: fn(TcpListener), stop: impl Future) -> (Result<(), String>, Vec<bool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://token@{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || server(listener));
        let connection = Connection::open(parse(&address).unwrap().unwrap()).unwrap();
        let local =
            Local { waypipe: PathBuf::new(), ibus: PathBuf::new(), tray: None, appearance: PathBuf::new() };
        let (states, seen) = mpsc::channel();
        let result = connection.forward(local, stop, |state| states.send(state).unwrap());
        server.join().unwrap();
        drop(states);
        (result, seen.iter().collect())
    }

    fn never() -> impl Future {
        std::future::pending::<()>()
    }

    #[test]
    fn session_ends_when_the_server_says_so() {
        let exited = forward(|listener| close(accept(&listener, false), CloseCode::Normal, ""), never());
        assert_eq!(exited, (Ok(()), vec![]));
        let crashed = |listener| close(accept(&listener, false), FAILED, "the program crashed");
        assert_eq!(forward(crashed, never()), (Err("the program crashed".into()), vec![]));
    }

    #[test]
    fn lost_connections_are_resumed() {
        let server = |listener| {
            drop(accept(&listener, false));
            close(accept(&listener, true), CloseCode::Restart, "gateway restarting");
            close(accept(&listener, true), CloseCode::Normal, "");
        };
        assert_eq!(forward(server, never()), (Ok(()), vec![true, false, true, false]));
    }

    #[test]
    fn rejected_reconnects_are_not_repeated() {
        let server = |listener: TcpListener| {
            drop(accept(&listener, false));
            let gone = |_: &Request, _: Response| {
                Err(Response::builder().status(410).body(Some("the session has ended".into())).unwrap())
            };
            assert!(tungstenite::accept_hdr(listener.accept().unwrap().0, gone).is_err());
        };
        let (result, states) = forward(server, never());
        assert!(result.unwrap_err().contains("the session has ended"));
        assert_eq!(states, [true]);
    }

    #[test]
    fn leaving_is_announced() {
        let server = |listener| {
            let mut socket = accept(&listener, false);
            while let Ok(message) = socket.read() {
                if let Message::Close(close) = message {
                    assert_eq!(close.unwrap().code, CloseCode::Normal);
                    return;
                }
            }
            panic!("no goodbye");
        };
        // `sleep` has to be created inside the runtime
        let stop = async { sleep(Duration::from_millis(100)).await };
        assert_eq!(forward(server, stop), (Ok(()), vec![]));
    }

    fn parse(line: &str) -> Result<Option<Target>, String> {
        Target::parse(&line.split(' ').map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn web_address_is_recognized() {
        let target = parse("-c zstd=6 https://abc@app.example.com/").unwrap().unwrap();
        assert_eq!(target.url, "wss://app.example.com/connect");
        assert_eq!((target.token.as_str(), target.compress.as_str()), ("abc", "zstd=6"));
        assert_eq!(parse("http://abc@127.0.0.1:8080").unwrap().unwrap().url, "ws://127.0.0.1:8080/connect");
    }

    #[test]
    fn ssh_commands_are_left_alone() {
        for line in ["ssh u@h foot", "ssh u@h firefox https://a@b", "client"] {
            assert_eq!(parse(line), Ok(None));
        }
    }

    #[test]
    fn incomplete_or_unsafe_addresses_are_rejected() {
        for line in [
            "https://host",
            "https://@host",
            "https://t@",
            "https://t@host/x",
            "-x https://t@h",
            "http://t@host",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }
}
