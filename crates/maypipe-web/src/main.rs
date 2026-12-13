//! 在浏览器里显示远端的 Wayland 程序。
//!
//! 网页打开后启动 waypipe 和程序（在本机，或用 ssh 在远端），把它的连接转给网页；画面在这里挑出
//! 变了的部分，重新压缩。Wayland 服务端和绘制都在网页里，见 `static/`。

mod ime;
mod links;
mod picture;
mod screen;
mod video;

use std::{
    error::Error,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        RawQuery, State,
    },
    http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, REFERRER_POLICY},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    serve::ListenerExt,
    Router,
};
use bytes::Bytes;
use futures_util::{stream, SinkExt, Stream, StreamExt};
use tokio::{
    net::{TcpListener, UnixListener},
    process::Command,
    sync::mpsc,
    time::{interval, timeout},
};

const USAGE: &str = "\
用法:
  maypipe-web [选项] 程序 [参数...]                           程序在本机（Linux）
  maypipe-web [选项] ssh [ssh 选项] user@host 程序 [参数...]  程序在远端
选项:
  --listen 地址:端口  默认只能从本机访问，端口随机；写成 /路径 就监听 Unix socket
  --token 口令        网址里的口令，默认随机；只在前面有登录验证时才适合写成固定的
  --gpu               让远端程序使用显卡
  --desktop           运行的是整个桌面：铺满网页，Option 键当作 Super
  --unscaled          桌面不会按屏幕缩放（如 Hyprland），改为按屏幕的真实像素显示
  --ime 路径          连到桌面里的输入法，让它用浏览器这边的输入法打字
  --encoder 路径      视频编码服务的 socket，画面大片变化时改用视频，停下后再补成无损的";
/// 需要带值的 ssh 单字母选项，见 `man ssh`。
const SSH_OPTIONS_WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// 睡眠或换网络后连接会无声断开，靠定时 ping 发现；浏览器会自动回复。
const PING: Duration = Duration::from_secs(20);
const LOST: Duration = Duration::from_secs(60);
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(5);

/// 网页用到的文件，`main.js` 由 `build.rs` 打包。
const PAGES: &[(&str, &str, &str)] = &[
    ("main.js", "text/javascript", include_str!(concat!(env!("OUT_DIR"), "/main.js"))),
    ("us.xkb", "text/plain", include_str!("../static/us.xkb")),
    ("dvorak.xkb", "text/plain", include_str!("../static/dvorak.xkb")),
];
const INDEX: &str = include_str!("../static/index.html");

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let mut address = "127.0.0.1:0".to_owned();
    let mut token = None;
    let mut gpu = false;
    let mut ime: Option<PathBuf> = None;
    let mut encoder = None;
    let mut page = Vec::new();
    while args.first().is_some_and(|arg| arg.starts_with("--")) {
        let option = args.remove(0);
        match option.as_str() {
            "--listen" if !args.is_empty() => address = args.remove(0),
            "--token" if !args.is_empty() => token = Some(args.remove(0)),
            "--gpu" => gpu = true,
            "--ime" if !args.is_empty() => ime = Some(args.remove(0).into()),
            "--encoder" if !args.is_empty() => encoder = Some(args.remove(0).into()),
            "--desktop" | "--unscaled" => page.push(option.trim_start_matches('-').to_owned()),
            _ => return Err(USAGE.into()),
        }
    }
    let page = if page.is_empty() { String::new() } else { format!("?{}", page.join("&")) };
    let source = Source { gpu, page, encoder, ..Source::parse(&args).ok_or(USAGE)? };

    // 不知道地址里的口令，就连不上。
    let token = match token {
        Some(token) => token,
        None => {
            let mut random = [0; 16];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            random.iter().map(|byte| format!("{byte:02x}")).collect()
        }
    };
    let path = format!("/{token}/{}", source.page);
    let mut site =
        Router::new().route(&format!("/{token}/"), get(index)).route(&format!("/{token}/connect"), get(open));
    if let Some(path) = ime {
        let relay = |upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(|page| async move {
                if let Err(err) = ime::relay(page, &path).await {
                    eprintln!("输入法: {err}");
                }
            })
        };
        site = site.route(&format!("/{token}/ime"), get(relay));
    }
    for &(name, mime, content) in PAGES {
        site = site.route(&format!("/{token}/{name}"), get(move || async move { file(mime, content) }));
    }
    let site = site.with_state(Arc::new(source));
    if address.starts_with('/') {
        let _ = std::fs::remove_file(&address); // 上次留下的
        let listener = UnixListener::bind(&address)?;
        println!("{address} {path}");
        axum::serve(listener, site).await?;
    } else {
        let listener = TcpListener::bind(&address).await?;
        let local = listener.local_addr()?;
        println!("http://{local}{path}");
        if !local.ip().is_loopback() {
            eprintln!("注意：正在监听非本机地址，口令和内容都不加密，请放在 HTTPS 反向代理后面。");
        }
        axum::serve(listener.tap_io(|stream| _ = stream.set_nodelay(true)), site).await?;
    }
    Ok(())
}

/// 首页。直接打开时跳转一次，补上网址要带的参数。
async fn index(State(source): State<Arc<Source>>, RawQuery(query): RawQuery) -> Response {
    if query.is_none() && !source.page.is_empty() {
        return (StatusCode::FOUND, [(LOCATION, source.page.clone())]).into_response();
    }
    file("text/html; charset=utf-8", INDEX)
}

fn file(mime: &'static str, content: &'static str) -> Response {
    let headers = [(CONTENT_TYPE, mime), (CACHE_CONTROL, "no-store"), (REFERRER_POLICY, "no-referrer")];
    (headers, content).into_response()
}

async fn open(State(source): State<Arc<Source>>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(|socket| async move {
        if let Err(err) = connect(socket, &source).await {
            eprintln!("{err}");
        }
    })
}

/// 一个打开的网页对应一次远端会话，关掉网页就结束。
async fn connect(mut socket: WebSocket, source: &Source) -> std::io::Result<()> {
    let dir = tempfile::Builder::new().prefix("maypipe-web-").tempdir()?;
    let path = dir.path().join("waypipe");
    let listener = UnixListener::bind(&path)?;
    let mut child = source.command(&path).spawn()?;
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
            result = links::run(listener, Box::pin(contents(from_page)), queue, source.encoder.clone()) => {
                result.err().map(|err| err.to_string())
            }
            err = send => Some(err.to_string()),
            _ = child.wait() => Some("远端程序已结束".to_owned()),
        }
    };
    let _ = child.kill().await;
    let _ = timeout(GOODBYE_TIMEOUT, async {
        if let Some(reason) = outcome {
            let _ = socket.send(Message::text(reason)).await;
        }
        let _ = socket.send(Message::Close(None)).await;
    })
    .await;
    Ok(())
}

/// 网页发来的数据。太久没有任何消息（包括对 ping 的回复）就算断开。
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

/// 程序在哪里运行。
#[derive(Default)]
struct Source {
    /// ssh 选项和主机；在本机运行时为空
    destination: Vec<String>,
    program: Vec<String>,
    gpu: bool,
    /// 视频编码服务的 socket
    encoder: Option<PathBuf>,
    /// 首页网址的参数
    page: String,
}

impl Source {
    fn parse(args: &[String]) -> Option<Self> {
        let mut program = args;
        let mut destination = Vec::new();
        if args.first()? == "ssh" {
            let mut host = 1;
            while let Some(letters) = args.get(host)?.strip_prefix('-') {
                let value_in_next = letters
                    .find(|c| SSH_OPTIONS_WITH_VALUE.contains(c))
                    .is_some_and(|i| i + 1 == letters.len());
                host += if value_in_next { 2 } else { 1 };
            }
            destination = args[1..=host].to_vec();
            program = &args[host + 1..];
        }
        (!program.is_empty()).then(|| Self { destination, program: program.to_vec(), ..Self::default() })
    }

    fn command(&self, local: &Path) -> Command {
        let mut waypipe = vec!["waypipe", "--compress", "zstd=3"];
        if !self.gpu {
            waypipe.push("--no-gpu");
        }
        waypipe.push("--socket");
        // 远端常设这些变量，程序会因此去找远端的输入法。
        const VARIABLES: [&str; 3] = ["GTK_IM_MODULE", "QT_IM_MODULE", "QT_IM_MODULES"];
        let mut command;
        if self.destination.is_empty() {
            command = Command::new(waypipe[0]);
            command.args(&waypipe[1..]).arg(local).arg("server");
            VARIABLES.iter().for_each(|name| _ = command.env_remove(name));
        } else {
            // 本地目录名是随机的，借来让远端的也不重名。
            let name = local.parent().and_then(Path::file_name).unwrap_or_default();
            let remote = format!("/tmp/{}.sock", name.to_string_lossy());
            command = Command::new("ssh");
            command
                .args(["-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes", "-R"])
                .arg(format!("{remote}:{}", local.display()))
                .args(&self.destination)
                .arg("env")
                .args(VARIABLES.iter().flat_map(|name| ["-u", name]))
                .args(waypipe)
                .args([&remote, "--unlink-socket", "server"]);
        }
        command.arg("--").args(&self.program);
        command.stdin(Stdio::null()).stdout(Stdio::null()).kill_on_drop(true);
        command
    }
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

    #[test]
    fn program_may_be_local_or_behind_ssh() {
        let parse = |line: &str| {
            let args: Vec<_> = line.split(' ').map(String::from).collect();
            Source::parse(&args).map(|source| (source.destination.join(" "), source.program.join(" ")))
        };
        let expected = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
        assert_eq!(parse("ssh -p 22 -C u@h foot -x"), expected("-p 22 -C u@h", "foot -x"));
        assert_eq!(parse("ssh -p22 u@h foot"), expected("-p22 u@h", "foot"));
        assert_eq!(parse("foot -x"), expected("", "foot -x"));
        assert_eq!(parse("ssh u@h"), None);
    }
}
