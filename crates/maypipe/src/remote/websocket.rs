//! 不经 ssh，用 WebSocket 连接远端。

use std::{
    error::Error,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::{net::TcpStream, runtime::Runtime, time::timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{self, client::IntoClientRequest, protocol::frame::coding::CloseCode, Message},
    MaybeTlsStream, WebSocketStream,
};

use crate::{config::Appearance, remote::app_info};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// 远端每 20 秒至少发一次 ping，这么久没动静就是断了。
const LOST: Duration = Duration::from_secs(60);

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

pub struct Connection {
    runtime: Runtime,
    address: OsString,
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Connection {
    pub fn open(target: &Target) -> Result<Self, Box<dyn Error>> {
        let mut request = target.url.as_str().into_client_request()?;
        let headers = request.headers_mut();
        headers.insert("authorization", format!("Bearer {}", target.token).parse()?);
        headers.insert("maypipe-compress", target.compress.parse()?);

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let connect =
            async { timeout(CONNECT_TIMEOUT, connect_async_with_config(request, None, true)).await };
        match runtime.block_on(connect) {
            Ok(Ok((socket, _))) => Ok(Self { runtime, address: target.address(), socket }),
            Ok(Err(tungstenite::Error::Http(response))) => {
                let reason = response.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default();
                Err(format!("远端拒绝连接（{}）{reason}", response.status()).into())
            }
            Ok(Err(err)) => Err(format!("连接失败: {err}").into()),
            Err(_) => Err("连接超时".into()),
        }
    }

    /// 把远端的连接转给本机的 waypipe、IBus 服务和托盘，直到断开。远端程序正常退出时返回 `Ok`。
    pub fn forward(self, local: Local) -> Result<(), String> {
        let Self { runtime, address, socket } = self;
        let (address, appearance) = (&address, &local.appearance);
        let (sink, stream) = socket.split();
        let outgoing =
            sink.sink_map_err(|err| err.to_string()).with(|data| async { Ok(Message::Binary(data)) });
        let incoming = futures_util::stream::unfold(Some(stream), |stream| async move {
            let mut stream = stream?;
            let mut app_info_for: Option<String> = None;
            loop {
                let error = match timeout(LOST, stream.next()).await {
                    Ok(Some(Ok(Message::Binary(data)))) => match app_info_for.take() {
                        Some(app_id) => {
                            app_info::store(address, &app_id, &data);
                            continue;
                        }
                        None => return Some((Ok(data), Some(stream))),
                    },
                    Ok(Some(Ok(Message::Close(Some(close))))) if close.code == CloseCode::Normal => {
                        return None
                    }
                    Ok(Some(Ok(Message::Close(Some(close))))) => close.reason.to_string(),
                    Ok(Some(Ok(Message::Text(text)))) => {
                        match serde_json::from_str(&text) {
                            Ok(Notice::AppInfo { app_id }) => app_info_for = Some(app_id),
                            Ok(Notice::Appearance(new)) => new.save(appearance),
                            Err(err) => tracing::warn!("不认识远端的消息: {err}"),
                        }
                        continue;
                    }
                    Ok(Some(Ok(_))) => continue,
                    Ok(Some(Err(err))) => format!("连接断开: {err}"),
                    Ok(None) | Err(_) => "连接断开".into(),
                };
                return Some((Err(error), None));
            }
        });
        // 顺序与远端约定好，不能变。缺了后面的，远端对应的连接会直接关闭。
        let sockets = [local.waypipe, local.ibus].into_iter().chain(local.tray).collect();
        let sockets = tunnel::Local::Connect(sockets);
        runtime.block_on(async { tunnel::run(Box::pin(incoming), Box::pin(outgoing), sockets).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
