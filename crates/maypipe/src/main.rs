//! maypipe: shows remote Wayland programs as native Mac windows, the way waypipe works on Linux.
//!
//! The main process listens for Wayland connections and starts waypipe, and exits when waypipe
//! does. Each remote program is handed to a display process of its own (see [`display`]).

mod args;
mod config;
mod dbus;
mod display;
mod i18n;
mod input;
mod mac;
mod remote;
mod tray;
mod wayland;

use std::{
    convert::Infallible,
    ffi::OsString,
    fs::File,
    os::{
        fd::AsFd,
        unix::{fs::FileTypeExt, net::UnixListener, process::ExitStatusExt},
    },
    path::Path,
    process::{Command, ExitCode},
    sync::{
        atomic::{AtomicI32, Ordering},
        mpsc,
    },
    time::Duration,
};

use i18n::{pick, tr};
use input::ibus;
use remote::{files, shared, tools, websocket};

const USAGE: &str = "\
maypipe - show remote Linux Wayland programs as native Mac windows

Usage:
  maypipe [--tray] [waypipe options] ssh [ssh options] user@host [PROGRAM [ARGS...]]
  maypipe [--tray] [-c COMPRESSION] https://TOKEN@HOST   connect to a remote server without ssh

Examples:
  maypipe ssh user@host                   # open a remote shell; its graphical programs show up on the Mac
  maypipe ssh user@host foot              # start a program directly
  maypipe -c zstd ssh -p 2222 user@host firefox
  maypipe --xwls ssh user@host xterm      # X11 programs; needs Xwayland on the remote side
  maypipe --tray ssh user@host wechat     # put tray icons in the Mac menu bar
  maypipe -d ssh user@host                # keep a connection and tray in the background for later commands
  maypipe -d ssh user@host wechat         # as above, and start a program without occupying the terminal

Apart from --tray and -d (--daemon), options mean the same as in waypipe; see `waypipe --help`.
Write waypipe's own -d as --debug.

~/.config/maypipe/config.toml can add borders and host name watermarks to windows, see the README.

Environment variables:
  MAYPIPE_WAYPIPE      the waypipe executable (by default waypipe is looked up in PATH)
  MAYPIPE_LOG          log level, such as debug
  XKB_DEFAULT_LAYOUT   force a remote keyboard layout (by default follows the Mac)
";

const USAGE_ZH: &str = "\
maypipe - 把远程 Linux 的 Wayland 程序显示成原生 Mac 窗口

用法:
  maypipe [--tray] [waypipe 选项] ssh [ssh 选项] user@host [程序 [参数...]]
  maypipe [--tray] [-c 压缩方式] https://令牌@主机   不用 ssh，连接远端的服务端

例子:
  maypipe ssh user@host                   # 进入远端 shell，在里面启动的图形程序都显示到 Mac
  maypipe ssh user@host foot              # 直接启动一个程序
  maypipe -c zstd ssh -p 2222 user@host firefox
  maypipe --xwls ssh user@host xterm      # X11 程序，远端需要 Xwayland
  maypipe --tray ssh user@host wechat     # 把程序的托盘图标放到 Mac 菜单栏
  maypipe -d ssh user@host                # 多路复用：在后台保持连接和托盘，之后的命令自动共用
  maypipe -d ssh user@host wechat         # 同上，并在后台启动程序，不占着终端

除 --tray 和 -d（--daemon）外，参数含义与 waypipe 相同，完整选项见 `waypipe --help`。
waypipe 的 -d 请写成 --debug。

配置文件 ~/.config/maypipe/config.toml 可以给窗口加边框和主机名水印，见 README。

环境变量:
  MAYPIPE_WAYPIPE      waypipe 可执行文件（默认在 PATH 里找 waypipe）
  MAYPIPE_LOG          日志级别，如 debug
  XKB_DEFAULT_LAYOUT   强制指定远端键盘布局（默认跟随 Mac 当前布局）
";

static CHILD: AtomicI32 = AtomicI32::new(0);

/// Pass signals on to waypipe and go through the normal cleanup once it exits.
extern "C" fn forward_signal(sig: libc::c_int) {
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        unsafe { libc::kill(pid, sig) };
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|a| a.to_str()) {
        None | Some("-h" | "--help") => {
            print!("{}", pick(USAGE, USAGE_ZH));
            return ExitCode::SUCCESS;
        }
        Some("-V" | "--version") => {
            println!("maypipe {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    // keymap_file: creating a sealed keymap always fails on macOS and Smithay falls back to a
    // temporary file, so there is no need to report it.
    let filter = std::env::var("MAYPIPE_LOG").unwrap_or_else(|_| "warn".into())
        + ",smithay::input::keyboard::keymap_file=off";
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();

    let result = if args[0] == display::SUBCOMMAND {
        display::run(args[1..].to_vec())
    } else if args[0] == tray::SUBCOMMAND {
        tray::run(args[1..].to_vec()).map_err(|err| err as _)
    } else if args[0] == shared::SUBCOMMAND {
        shared::run(args[1..].to_vec()).map_err(|err| err as _)
    } else {
        run(args)
    };
    match result {
        Ok(never) => match never {},
        Err(err) => {
            eprintln!("maypipe: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(mut args: Vec<OsString>) -> Result<Infallible, Box<dyn std::error::Error>> {
    // Display processes read the configuration themselves. Read it here first so that mistakes show
    // up right away instead of when a window appears.
    config::Config::load()?;

    let daemon = args::take_option(&mut args, &["-d", "--daemon"]);
    let tray = args::take_option(&mut args, &["--tray"]);
    let web = websocket::Target::parse(&args)?;
    if web.is_none() {
        args = args::move_ssh_options_before_host(args);
    }
    let ssh = args::ssh_destination(&args);
    if ssh.is_none() && web.is_none() && !args::has_other_mode(&args) {
        return Err(pick(
            "which machine should it connect to? For example: maypipe ssh user@host\n\
             See maypipe --help for more.",
            "要连接哪台机器？例如: maypipe ssh user@host\n更多用法见 maypipe --help。",
        )
        .into());
    }
    if daemon && ssh.is_none() {
        return Err(pick("-d only works with ssh", "-d 只能用于 ssh 方式").into());
    }
    if tray && ssh.is_none() && web.is_none() {
        return Err(
            pick("--tray only works with ssh or a web address", "--tray 只能用于 ssh 方式或网址").into()
        );
    }
    if let Some(ssh) = ssh.as_ref().filter(|_| daemon) {
        shared::start(ssh).map_err(|err| err as Box<dyn std::error::Error>)?;
        if !args::has_program(&args) {
            std::process::exit(0);
        }
    }
    let shared = ssh.as_deref().and_then(shared::find);
    if let Some(shared) = &shared {
        args::add_ssh_options(&mut args, shared::ssh_options(shared));
    }
    // Find problems first where the real start would not do: nothing printed in the background is
    // seen, piped input can only be read once, and `foot | cat` exits with the status of `cat`.
    if daemon || ssh.is_some() && (stdin_has_data() || args::runs_several(&args)) {
        if let Some(status) = tools::prepare(&args)? {
            std::process::exit(status);
        }
    }
    if daemon {
        shared::launch(&args)?;
        std::process::exit(0);
    }
    // `start.sh` only runs if the user did not specify the remote waypipe
    let checked_args = args::remote_check(&args).map(|_| args.clone());

    let parent = shared.clone().unwrap_or_else(std::env::temp_dir);
    let dir = tempfile::Builder::new().prefix("maypipe-").tempdir_in(parent)?;
    let waypipe_socket = dir.path().join("waypipe");
    let remote = match &web {
        Some(target) => {
            args = target.waypipe_args(&waypipe_socket);
            target.save_curl_config(&dir.path().join(files::CURL_CONFIG))?;
            Some(vec![target.address()])
        }
        None => args::ssh_destination(&args),
    };
    let connection = web.map(websocket::Connection::open).transpose()?;

    let socket_path = dir.path().join("wayland-0");
    let listener = UnixListener::bind(&socket_path)?;

    let ibus_path = dir.path().join("ibus");
    let ibus = (connection.is_some() || args::runs_x11(&args))
        .then(|| ibus::Server::start(&ibus_path))
        .transpose()?;
    // With a shared connection, the background process is responsible for the tray.
    let tray_dir = shared.as_deref().or(tray.then_some(dir.path()));
    let tray_session = tray_dir.and_then(Path::file_name).map(|name| name.to_string_lossy());
    let args =
        args::set_remote_environment(args, ibus.is_some().then_some(&ibus_path), tray_session.as_deref());

    let waypipe = std::env::var_os("MAYPIPE_WAYPIPE").unwrap_or_else(|| "waypipe".into());
    let mut child = Command::new(&waypipe)
        .args(args)
        .env("WAYLAND_DISPLAY", &socket_path)
        .env_remove("WAYLAND_SOCKET")
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => tr!(
                "{} not found; install it first: brew install J-x-Z/tap/waypipe-darwin",
                "找不到 {}，请先安装: brew install J-x-Z/tap/waypipe-darwin",
                waypipe.to_string_lossy()
            ),
            _ => tr!("failed to start {}: {e}", "启动 {} 失败: {e}", waypipe.to_string_lossy()),
        })?;

    CHILD.store(child.id() as i32, Ordering::Relaxed);
    let handler = forward_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, handler) };
    }

    if let Some(ssh) = ssh.filter(|_| tray && shared.is_none()) {
        if let Err(err) = tray::spawn(dir.path(), &ssh, None) {
            tracing::error!("failed to start the tray process: {err}");
        }
    }

    let session_dir = dir.path().to_owned();
    let appearance = session_dir.join(display::APPEARANCE);
    std::thread::spawn(move || accept_clients(listener, &session_dir, ibus, remote));

    let mut forwarding = None;
    if let Some(connection) = connection {
        let tray_path = dir.path().join("tray");
        if tray {
            let listener = UnixListener::bind(&tray_path)?;
            let session_dir = dir.path().to_owned();
            std::thread::spawn(move || tray::accept_buses(listener, &session_dir));
        }
        let local = websocket::Local {
            waypipe: waypipe_socket,
            ibus: ibus_path,
            tray: tray.then_some(tray_path),
            appearance,
        };
        let (finished, outcome) = mpsc::channel();
        let (stop, stopped) = tokio::sync::oneshot::channel::<Infallible>();
        forwarding = Some((stop, outcome));
        let session_dir = dir.path().to_owned();
        std::thread::spawn(move || {
            // Wait until waypipe is ready, or the first remote connection would find nothing.
            for _ in 0..100 {
                if local.waypipe.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = finished.send(connection.forward(local, stopped, |disconnected| {
                if let Err(err) = display::set_disconnected(&session_dir, disconnected) {
                    tracing::warn!("failed to show the connection state in windows: {err}");
                }
            }));
            forward_signal(libc::SIGTERM);
        });
    }

    let status = child.wait()?;
    CHILD.store(0, Ordering::Relaxed);
    // When waypipe exits its connections close, and the display processes exit by themselves.
    drop(dir);
    if let Some((stop, outcome)) = forwarding {
        if let Ok(outcome) = outcome.try_recv() {
            outcome?;
            std::process::exit(0);
        }
        // This side is leaving first, so tell the remote side.
        drop(stop);
        let _ = outcome.recv_timeout(Duration::from_secs(2));
    }
    if let Some(args) = checked_args {
        if tools::send_if_missing(status, &args)? {
            return Err(tools::start_over().into());
        }
    }
    std::process::exit(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// Whether standard input is a pipe or a file, not a terminal or `/dev/null`.
fn stdin_has_data() -> bool {
    let stdin = std::io::stdin().as_fd().try_clone_to_owned().map(File::from);
    stdin.and_then(|stdin| stdin.metadata()).is_ok_and(|stdin| !stdin.file_type().is_char_device())
}

/// waypipe opens one connection per remote program; each goes to its own display process.
fn accept_clients(
    listener: UnixListener,
    session_dir: &Path,
    ibus: Option<ibus::Server>,
    ssh: Option<Vec<OsString>>,
) {
    for stream in listener.incoming() {
        let spawned = stream.and_then(|stream| {
            let ibus = ibus.as_ref().map(ibus::Server::connect_display).transpose()?;
            display::spawn(session_dir, stream, ibus, ssh.as_deref())
        });
        match spawned {
            Ok((mut display, dir)) => {
                std::thread::spawn(move || {
                    let _ = display.wait(); // reap it so that no zombie is left behind
                    drop(dir);
                });
            }
            Err(err) => tracing::error!("failed to start a display process: {err}"),
        }
    }
}
