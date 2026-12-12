//! 不经 ssh，用 WebSocket 连接远端的 maypiped（如懒猫微服上的应用）。

use std::{
    error::Error,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use tokio::{net::TcpStream, runtime::Runtime, time::timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{self, client::IntoClientRequest, protocol::frame::coding::CloseCode, Message},
    MaybeTlsStream, WebSocketStream,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// 远端每 20 秒至少发一次 ping，这么久没动静就是断了。
const LOST: Duration = Duration::from_secs(60);

const USAGE: &str = "用法: maypipe [-c 压缩方式] https://令牌@主机";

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

    pub fn waypipe_args(&self, socket: &Path) -> Vec<OsString> {
        vec!["-c".into(), self.compress.clone().into(), "-s".into(), socket.into(), "client".into()]
    }
}

pub struct Connection {
    runtime: Runtime,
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
            Ok(Ok((socket, _))) => Ok(Self { runtime, socket }),
            Ok(Err(tungstenite::Error::Http(response))) => {
                let reason = response.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default();
                Err(format!("远端拒绝连接（{}）{reason}", response.status()).into())
            }
            Ok(Err(err)) => Err(format!("连接失败: {err}").into()),
            Err(_) => Err("连接超时".into()),
        }
    }

    /// 把远端的连接转给本机的 waypipe 和 IBus 服务，直到断开。远端程序正常退出时返回 `Ok`。
    pub fn forward(self, waypipe: PathBuf, ibus: PathBuf) -> Result<(), String> {
        let (sink, stream) = self.socket.split();
        let outgoing =
            sink.sink_map_err(|err| err.to_string()).with(|data| async { Ok(Message::Binary(data)) });
        let incoming = futures_util::stream::unfold(Some(stream), |stream| async {
            let mut stream = stream?;
            loop {
                let error = match timeout(LOST, stream.next()).await {
                    Ok(Some(Ok(Message::Binary(data)))) => return Some((Ok(data), Some(stream))),
                    Ok(Some(Ok(Message::Close(Some(close))))) if close.code == CloseCode::Normal => {
                        return None
                    }
                    Ok(Some(Ok(Message::Close(Some(close))))) => close.reason.to_string(),
                    Ok(Some(Ok(_))) => continue,
                    Ok(Some(Err(err))) => format!("连接断开: {err}"),
                    Ok(None) | Err(_) => "连接断开".into(),
                };
                return Some((Err(error), None));
            }
        });
        self.runtime.block_on(async {
            tunnel::run(Box::pin(incoming), Box::pin(outgoing), tunnel::Local::Connect(vec![waypipe, ibus]))
                .await
        })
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
        let target = parse("-c zstd=6 https://abc@wx.box.heiyu.space/").unwrap().unwrap();
        assert_eq!(target.url, "wss://wx.box.heiyu.space/connect");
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
