//! 不经 ssh，用 WebSocket 连接远端。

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

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 远端每 5 秒至少发一次 ping，这么久没动静就是断了。
const LOST: Duration = Duration::from_secs(15);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);
const GOODBYE: Duration = Duration::from_secs(1);
const GOING: CloseFrame = CloseFrame { code: CloseCode::Normal, reason: Utf8Bytes::from_static("") };

/// 远端用它表示会话结束了，并附上给用户看的原因。其他关闭码来自中间的网关，可以重连。
const FAILED: CloseCode = CloseCode::Library(4000);

/// 会话编号的请求头和响应头：第一次连上时由服务端给出，重连时带回去。
const SESSION: &str = "maypipe-session";

const USAGE: &str = "用法: maypipe [--tray] [-c 压缩方式] https://令牌@主机";

#[derive(Debug, PartialEq)]
pub struct Target {
    url: String,
    token: String,
    compress: String,
}

impl Target {
    /// 最后一个参数是网址时返回连接目标，否则按 waypipe 的参数处理。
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
            return Ok(None); // 网址是远端程序的参数，如 `ssh host firefox https://...`
        }
        let compress = match options.iter().map(AsRef::as_ref).collect::<Vec<&str>>()[..] {
            [] => "lz4",
            ["-c" | "--compress", value] => value,
            _ => return Err(USAGE.into()),
        };
        let (token, host) = rest.trim_end_matches('/').split_once('@').ok_or(USAGE)?;
        if token.is_empty() || host.is_empty() || host.contains('/') {
            return Err(USAGE.into());
        }
        if scheme == "ws" && !matches!(host.split(':').next(), Some("localhost" | "127.0.0.1")) {
            return Err("令牌不能明文传输，请使用 https://".into());
        }
        Ok(Some(Self {
            url: format!("{scheme}://{host}/connect"),
            token: token.into(),
            compress: compress.into(),
        }))
    }

    /// 远端的网址，不含令牌，交给显示进程用来标识是哪台机器。
    pub fn address(&self) -> OsString {
        let host = self.url.split('/').nth(2).unwrap_or_default();
        format!("https://{host}").into()
    }

    /// 传文件用的 curl 配置，见 [`Remote`](crate::remote::files::Remote)。只有自己能读。
    pub fn save_curl_config(&self, path: &Path) -> std::io::Result<()> {
        let url = self.url.replacen("ws", "http", 1) + "/files";
        // curl 的引号里只有反斜杠和引号要转义
        let quote = |text: String| text.replace('\\', r"\\").replace('"', r#"\""#);
        let header = quote(format!("Authorization: Bearer {}", self.token));
        let config = format!("url = \"{}\"\nheader = \"{header}\"\n", quote(url));
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(config.as_bytes())
    }

    /// 给了 `session` 就接回那个会话，否则开始新的。
    async fn connect(
        &self,
        session: Option<&HeaderValue>,
    ) -> Result<(Socket, Option<HeaderValue>), ConnectError> {
        use ConnectError::{Refused, Unreachable};
        let header = |value: &str| HeaderValue::from_str(value).map_err(|err| Refused(err.to_string()));
        let mut request =
            self.url.as_str().into_client_request().map_err(|err| Refused(format!("网址不对: {err}")))?;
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
                let reason = format!("远端拒绝连接（{}）{body}", response.status());
                // 5xx 多半是网关或应用还没准备好；408、429 是让过会儿再来。
                let status = response.status();
                let refused = status.is_client_error() && !matches!(status.as_u16(), 408 | 429);
                Err(if refused { Refused(reason) } else { Unreachable(reason) })
            }
            Ok(Err(err)) => Err(Unreachable(format!("连接失败: {err}"))),
            Err(_) => Err(Unreachable("连接超时".into())),
        }
    }

    /// 一直试到连上为止，只有被明确拒绝时才放弃。
    async fn reconnect(&self, session: &HeaderValue) -> Result<Socket, String> {
        let mut delay = Duration::from_secs(1);
        let mut failures = 0;
        let mut last_failure = String::new();
        loop {
            match self.connect(Some(session)).await {
                Ok((socket, _)) => {
                    tracing::warn!("重新连上了（之前失败 {failures} 次，最后一次: {last_failure:?}）");
                    return Ok(socket);
                }
                Err(ConnectError::Refused(reason)) => return Err(reason),
                Err(ConnectError::Unreachable(reason)) => {
                    tracing::info!("还没连上: {reason}");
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

/// 远端发来的文本消息，是 JSON。
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Notice {
    /// 程序的名称和图标，内容在紧接着的二进制消息里。
    AppInfo { app_id: String },
    /// 用户在网页上改的窗口外观。
    Appearance(Appearance),
}

/// 转发到本机的哪里。
pub struct Local {
    pub waypipe: PathBuf,
    pub ibus: PathBuf,
    /// 不用托盘时没有
    pub tray: Option<PathBuf>,
    /// 窗口外观写到这个文件，显示进程盯着它。
    pub appearance: PathBuf,
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Connection {
    runtime: Runtime,
    target: Target,
    socket: Socket,
    /// 重连时用它接回原来的会话。服务端没给就不能重连。
    session: Option<HeaderValue>,
}

/// 连不上的原因
enum ConnectError {
    /// 服务端明确拒绝，再试也没用
    Refused(String),
    Unreachable(String),
}

/// 转发停下来的原因
#[derive(Debug, PartialEq)]
enum End {
    /// 远端程序正常退出
    Exited,
    /// 会话结束了，重连也没用
    Closed(String),
    /// 网络断了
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

    /// 把远端的连接转给本机的 waypipe、IBus 服务和托盘，断线了就重连，直到会话结束或 `stop` 完成。
    /// 远端程序正常退出时返回 `Ok`。断线和重新连上时调用 `disconnected`。
    pub fn forward(self, local: Local, stop: impl Future, disconnected: impl Fn(bool)) -> Result<(), String> {
        let Self { runtime, target, mut socket, session } = self;
        let address = target.address();
        // 顺序与远端约定好，不能变。缺了后面的，远端对应的连接会直接关闭。
        let sockets = [local.waypipe, local.ibus].into_iter().chain(local.tray).collect();
        let mut stop = pin!(stop);
        runtime.block_on(async {
            let mut tunnel = Tunnel::new(tunnel::Local::Connect(sockets));
            loop {
                let end = tokio::select! {
                    end = transfer(&mut tunnel, &mut socket, &address, &local.appearance) => end,
                    _ = &mut stop => {
                        // 说一声再走，否则远端会留着程序等我们重连。
                        let _ = timeout(GOODBYE, socket.close(Some(GOING))).await;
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

/// 在一条 WebSocket 上转发，直到它断开。
async fn transfer(tunnel: &mut Tunnel, socket: &mut Socket, address: &OsStr, appearance: &Path) -> End {
    // 用系统时间，`Instant` 不算 Mac 睡眠的时间。
    let connected = SystemTime::now();
    let last_message = Cell::new(connected);
    let (sink, stream) = socket.split();
    let outgoing = sink
        .sink_map_err(|err| End::Lost(format!("发送出错: {err}")))
        .with(|data| async { Ok(Message::Binary(data)) });
    let reader = Reader { stream, address, appearance, last_message: &last_message };
    let incoming = futures_util::stream::unfold(reader, |mut reader| async move {
        let data = reader.next().await;
        Some((data, reader))
    });
    let end = match tunnel.run(Box::pin(incoming), Box::pin(outgoing)).await {
        Ok(()) => End::Closed("转发已停止".into()),
        Err(end) => end,
    };
    if let End::Closed(reason) | End::Lost(reason) = &end {
        let seconds = |since: SystemTime| since.elapsed().unwrap_or_default().as_secs();
        tracing::warn!(
            "连接断开: {reason}（已连接 {} 秒，{} 秒前最后一次收到消息）",
            seconds(connected),
            seconds(last_message.get()),
        );
    }
    end
}

/// 从 WebSocket 里取出要转发的数据，其他消息就地处理。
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
                .map_err(|_| End::Lost(format!("{} 秒没有收到远端的消息", LOST.as_secs())))?
                .ok_or_else(|| End::Lost("连接已结束，没有收到关闭消息".into()))?
                .map_err(|err| End::Lost(format!("接收出错: {err}")))?;
            self.last_message.set(SystemTime::now());
            match message {
                Message::Binary(data) => match app_info_for.take() {
                    Some(app_id) => app_info::store(self.address, &app_id, &data),
                    None => return Ok(data),
                },
                Message::Text(text) => match serde_json::from_str(&text) {
                    Ok(Notice::AppInfo { app_id }) => app_info_for = Some(app_id),
                    Ok(Notice::Appearance(new)) => new.save(self.appearance),
                    Err(err) => tracing::warn!("不认识远端的消息: {err}"),
                },
                Message::Close(Some(close)) if close.code == CloseCode::Normal => return Err(End::Exited),
                Message::Close(Some(close)) if close.code == FAILED => {
                    return Err(End::Closed(close.reason.to_string()))
                }
                Message::Close(close) => {
                    let code = close.map_or("没有说明原因".into(), |close| close.code.to_string());
                    return Err(End::Lost(format!("连接被关闭（{code}）")));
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

    /// 第一次连接给出会话编号，之后的连接必须带着它。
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

    /// 服务端按 `server` 行事，返回 `forward` 的结果和期间的断线状态。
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
        let crashed = |listener| close(accept(&listener, false), FAILED, "程序异常退出");
        assert_eq!(forward(crashed, never()), (Err("程序异常退出".into()), vec![]));
    }

    #[test]
    fn lost_connections_are_resumed() {
        let server = |listener| {
            drop(accept(&listener, false));
            close(accept(&listener, true), CloseCode::Restart, "网关重启");
            close(accept(&listener, true), CloseCode::Normal, "");
        };
        assert_eq!(forward(server, never()), (Ok(()), vec![true, false, true, false]));
    }

    #[test]
    fn rejected_reconnects_are_not_repeated() {
        let server = |listener: TcpListener| {
            drop(accept(&listener, false));
            let gone = |_: &Request, _: Response| {
                Err(Response::builder().status(410).body(Some("会话已结束".into())).unwrap())
            };
            assert!(tungstenite::accept_hdr(listener.accept().unwrap().0, gone).is_err());
        };
        let (result, states) = forward(server, never());
        assert!(result.unwrap_err().contains("会话已结束"));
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
            panic!("没有道别");
        };
        // `sleep` 要在运行时里创建
        let stop = async { sleep(Duration::from_millis(100)).await };
        assert_eq!(forward(server, stop), (Ok(()), vec![]));
    }

    fn parse(line: &str) -> Result<Option<Target>, String> {
        Target::parse(&line.split(' ').map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn web_address_is_recognised() {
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
