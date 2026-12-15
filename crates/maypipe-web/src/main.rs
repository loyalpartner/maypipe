//! Shows remote Wayland programs in a browser.
//!
//! Opening the page starts waypipe and the program (locally, or remotely over ssh) and forwards its
//! connections to the page, see `lib.rs`.

use std::{
    error::Error,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use axum::{
    extract::{
        ws::{WebSocket, WebSocketUpgrade},
        RawQuery, State,
    },
    http::{header::LOCATION, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    serve::ListenerExt,
    Router,
};
use maypipe_web::{files, ime, index, show, EXITED, REPLACED};
use tokio::{
    net::{TcpListener, UnixListener},
    process::Command,
};

const USAGE: &str = "\
Usage:
  maypipe-web [OPTIONS] PROGRAM [ARGS...]                              program on this machine (Linux)
  maypipe-web [OPTIONS] ssh [SSH OPTIONS] user@host PROGRAM [ARGS...]  program on a remote machine
  maypipe-web [OPTIONS] attach DIR                                     what maypipe-relay keeps in DIR
Options:
  --listen ADDR:PORT  defaults to this machine only, on a random port; /PATH listens on a Unix socket
  --token TOKEN       the token in the address, random by default; only fix it behind a login
  --gpu               let remote programs use the GPU
  --desktop           runs a whole desktop: fills the page, and the Option key acts as Super
  --unscaled          the desktop does not scale (such as Hyprland), so show it in real screen pixels
  --ime PATH          connect to the desktop's input method so that it uses the browser's
  --encoder PATH      socket of a video encoding service, used for large changes and then made lossless";
const USAGE_ZH: &str = "\
用法:
  maypipe-web [选项] 程序 [参数...]                           程序在本机（Linux）
  maypipe-web [选项] ssh [ssh 选项] user@host 程序 [参数...]  程序在远端
  maypipe-web [选项] attach 目录                              接上 maypipe-relay 在这个目录里保管的程序
选项:
  --listen 地址:端口  默认只能从本机访问，端口随机；写成 /路径 就监听 Unix socket
  --token 口令        网址里的口令，默认随机；只在前面有登录验证时才适合写成固定的
  --gpu               让远端程序使用显卡
  --desktop           运行的是整个桌面：铺满网页，Option 键当作 Super
  --unscaled          桌面不会按屏幕缩放（如 Hyprland），改为按屏幕的真实像素显示
  --ime 路径          连到桌面里的输入法，让它用浏览器这边的输入法打字
  --encoder 路径      视频编码服务的 socket，画面大片变化时改用视频，停下后再补成无损的";
const EXPOSED: &str = "Warning: listening on a non-local address. The token and content are not \
    encrypted; put this behind an HTTPS reverse proxy.";
const EXPOSED_ZH: &str = "注意：正在监听非本机地址，口令和内容都不加密，请放在 HTTPS 反向代理后面。";
/// What `maypipe-relay attach` exits with in that case, see its `keep.rs`.
const REPLACED_STATUS: i32 = 10;
/// Single-letter ssh options that take a value, see `man ssh`.
const SSH_OPTIONS_WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// Follows the system's locale: Chinese if it is the preferred one, otherwise English.
fn pick<T>(english: T, chinese: T) -> T {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().filter_map(|name| std::env::var(name).ok());
    match locale.into_iter().find(|value| !value.is_empty()) {
        Some(value) if value.starts_with("zh") => chinese,
        _ => english,
    }
}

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
            _ => return Err(pick(USAGE, USAGE_ZH).into()),
        }
    }
    let source = Source::parse(&args).ok_or(pick(USAGE, USAGE_ZH))?;
    if let Some(dir) = &source.relay {
        // written by maypipe's start.sh; the page only reads zstd
        let used = std::fs::read_to_string(dir.join("compression")).unwrap_or_default();
        if !used.trim().is_empty() && !used.starts_with("zstd") {
            let used = used.trim();
            return Err(pick(
                format!("the programs there were started with -c {used}; start them with -c zstd to show them here"),
                format!("那里的程序是以 -c {used} 启动的，要以 -c zstd 启动才能在这里显示"),
            )
            .into());
        }
        page.push("attach".to_owned());
    }
    let page = if page.is_empty() { String::new() } else { format!("?{}", page.join("&")) };
    let mut source = Source { gpu, page, encoder, ..source };

    // Nobody can connect without knowing the token in the address.
    let token = match token {
        Some(token) => token,
        None => {
            let mut random = [0; 16];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            random.iter().map(|byte| format!("{byte:02x}")).collect()
        }
    };
    let path = format!("/{token}/{}", source.page);
    let mut site = Router::new()
        .route(&format!("/{token}/"), get(front))
        .route(&format!("/{token}/connect"), get(open))
        .merge(files(&format!("/{token}/")));
    // Where programs find us in place of IBus.
    let ibus_dir = source.relay.is_some().then(tempfile::tempdir).transpose()?;
    if let Some(dir) = &ibus_dir {
        let path = dir.path().join("ibus");
        let ibus = ime::Ibus::start(&path)?;
        source.ibus = Some(path);
        let relay = |upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(|page| async move {
                if let Err(err) = ime::relay_ibus(page, &ibus).await {
                    eprintln!("input method: {err}");
                }
            })
        };
        site = site.route(&format!("/{token}/ime"), get(relay));
    } else if let Some(path) = ime {
        let relay = |upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(|page| async move {
                if let Err(err) = ime::relay_desktop(page, &path).await {
                    eprintln!("input method: {err}");
                }
            })
        };
        site = site.route(&format!("/{token}/ime"), get(relay));
    }
    let site = site.with_state(Arc::new(source));
    if address.starts_with('/') {
        let _ = std::fs::remove_file(&address); // left over from last time
        let listener = UnixListener::bind(&address)?;
        println!("{address} {path}");
        axum::serve(listener, site).await?;
    } else {
        let listener = TcpListener::bind(&address).await?;
        let local = listener.local_addr()?;
        println!("http://{local}{path}");
        if !local.ip().is_loopback() {
            eprintln!("{}", pick(EXPOSED, EXPOSED_ZH));
        }
        axum::serve(listener.tap_io(|stream| _ = stream.set_nodelay(true)), site).await?;
    }
    Ok(())
}

/// The front page. When opened directly it redirects once to add the parameters the address needs.
async fn front(State(source): State<Arc<Source>>, RawQuery(query): RawQuery) -> Response {
    if query.is_none() && !source.page.is_empty() {
        return (StatusCode::FOUND, [(LOCATION, source.page.clone())]).into_response();
    }
    index()
}

async fn open(State(source): State<Arc<Source>>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(|socket| async move {
        if let Err(err) = connect(socket, &source).await {
            eprintln!("{err}");
        }
    })
}

/// Each open page is one remote session, which ends when the page is closed. Programs kept by
/// `maypipe-relay` go on running.
async fn connect(socket: WebSocket, source: &Source) -> std::io::Result<()> {
    let dir = tempfile::Builder::new().prefix("maypipe-web-").tempdir()?;
    let path = dir.path().join("waypipe");
    let listener = UnixListener::bind(&path)?;
    let mut child = source.command(&path).spawn()?;
    let ended = async {
        let status = child.wait().await;
        let replaced =
            source.relay.is_some() && status.is_ok_and(|status| status.code() == Some(REPLACED_STATUS));
        if replaced { REPLACED } else { EXITED }.to_owned()
    };
    show(socket, listener, source.encoder.clone(), ended).await;
    let _ = child.kill().await;
    Ok(())
}

/// Where the program runs.
#[derive(Default)]
struct Source {
    /// ssh options and host; empty when running locally
    destination: Vec<String>,
    program: Vec<String>,
    /// The directory of `maypipe-relay`, which runs the programs instead of us
    relay: Option<PathBuf>,
    ibus: Option<PathBuf>,
    gpu: bool,
    /// Socket of the video encoding service
    encoder: Option<PathBuf>,
    /// Parameters of the front page's address
    page: String,
}

impl Source {
    fn parse(args: &[String]) -> Option<Self> {
        if args.first()? == "attach" {
            let [_, dir] = args else { return None };
            return Some(Self { relay: Some(dir.into()), ..Self::default() });
        }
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
        let mut command = match &self.relay {
            Some(dir) => {
                let mut command = Command::new("maypipe-relay");
                command.arg("attach").arg(dir).arg(local).args(&self.ibus);
                command
            }
            None => self.waypipe(local),
        };
        command.stdin(Stdio::null()).stdout(Stdio::null()).kill_on_drop(true);
        command
    }

    fn waypipe(&self, local: &Path) -> Command {
        let mut waypipe = vec!["waypipe", "--compress", "zstd=3"];
        if !self.gpu {
            waypipe.push("--no-gpu");
        }
        waypipe.push("--socket");
        // Remote machines often set these variables, which would make programs look for the remote
        // input method.
        const VARIABLES: [&str; 3] = ["GTK_IM_MODULE", "QT_IM_MODULE", "QT_IM_MODULES"];
        let mut command;
        if self.destination.is_empty() {
            command = Command::new(waypipe[0]);
            command.args(&waypipe[1..]).arg(local).arg("server");
            VARIABLES.iter().for_each(|name| _ = command.env_remove(name));
        } else {
            // The local directory name is random, so reuse it to keep the remote one unique too.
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
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(parse("attach"), None);
        let attached = Source::parse(&["attach".into(), "/dir".into()]).unwrap();
        assert_eq!(attached.relay.as_deref(), Some(Path::new("/dir")));
    }
}
