//! maypipe：像在 Linux 上用 waypipe 一样，把远程 Wayland 程序显示成原生 Mac 窗口。
//!
//! 主进程监听 Wayland 连接并启动 waypipe，waypipe 退出就跟着退出；
//! 每来一个远端程序，就交给一个单独的显示进程（见 [`display`]）。

mod args;
mod config;
mod dbus;
mod display;
mod input;
mod mac;
mod remote;
mod tray;
mod wayland;

use std::{
    convert::Infallible,
    ffi::OsString,
    os::unix::{net::UnixListener, process::ExitStatusExt},
    path::Path,
    process::{Command, ExitCode},
    sync::{
        atomic::{AtomicI32, Ordering},
        mpsc,
    },
    time::Duration,
};

use input::ibus;
use remote::{files, shared, websocket};

const USAGE: &str = "\
maypipe - 把远程 Linux 的 Wayland 程序显示成原生 Mac 窗口

用法:
  maypipe [--tray] [waypipe 选项] ssh [ssh 选项] user@host [程序 [参数...]]
  maypipe [--tray] [-c 压缩方式] https://令牌@主机   不用 ssh，连接远端的服务端

例子:
  maypipe ssh user@host                   # 进入远端 shell，在里面启动的图形程序都显示到 Mac
  maypipe ssh user@host foot              # 直接启动一个程序
  maypipe -c zstd ssh -p 2222 user@host firefox
  maypipe --xwls ssh user@host xterm      # X11 程序，远端需要 xwayland-satellite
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

/// 收到信号时转给 waypipe，等它退出后再走正常的清理流程。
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
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("-V" | "--version") => {
            println!("maypipe {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    // keymap_file：macOS 上建 sealed keymap 必然失败，Smithay 会改用临时文件，不必报错。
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
    // 显示进程自己读配置；这里先读一遍，写错了能马上看到，不用等到窗口出现。
    config::Config::load()?;

    let daemon = args::take_option(&mut args, &["-d", "--daemon"]);
    let tray = args::take_option(&mut args, &["--tray"]);
    let web = websocket::Target::parse(&args)?;
    if web.is_none() {
        args = args::move_ssh_options_before_host(args);
    }
    let ssh = args::ssh_destination(&args);
    if daemon && ssh.is_none() {
        return Err("-d 只能用于 ssh 方式".into());
    }
    if tray && ssh.is_none() && web.is_none() {
        return Err("--tray 只能用于 ssh 方式或网址".into());
    }
    if let Some(ssh) = ssh.as_ref().filter(|_| daemon) {
        shared::start(ssh).map_err(|err| err as Box<dyn std::error::Error>)?;
        if args::has_program(&args) {
            shared::launch(&args)?;
        }
        std::process::exit(0);
    }
    let shared = ssh.as_deref().and_then(shared::find);
    if let Some(shared) = &shared {
        args::add_ssh_options(&mut args, shared::ssh_options(shared));
    }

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
    // 共用连接时，托盘由后台进程负责。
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
            std::io::ErrorKind::NotFound => format!(
                "找不到 {}，请先安装: brew install J-x-Z/tap/waypipe-darwin",
                waypipe.to_string_lossy()
            ),
            _ => format!("启动 {} 失败: {e}", waypipe.to_string_lossy()),
        })?;

    CHILD.store(child.id() as i32, Ordering::Relaxed);
    let handler = forward_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, handler) };
    }

    if let Some(ssh) = ssh.filter(|_| tray && shared.is_none()) {
        if let Err(err) = tray::spawn(dir.path(), &ssh, None) {
            tracing::error!("启动托盘进程失败: {err}");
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
            // 等 waypipe 准备好，否则远端的第一条连接会扑空。
            for _ in 0..100 {
                if local.waypipe.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = finished.send(connection.forward(local, stopped, |disconnected| {
                if let Err(err) = display::set_disconnected(&session_dir, disconnected) {
                    tracing::warn!("没能让窗口显示连接状态: {err}");
                }
            }));
            forward_signal(libc::SIGTERM);
        });
    }

    let status = child.wait()?;
    CHILD.store(0, Ordering::Relaxed);
    // waypipe 退出后各条连接随之断开，显示进程会自己退出。
    drop(dir);
    if let Some((stop, outcome)) = forwarding {
        if let Ok(outcome) = outcome.try_recv() {
            outcome?;
            std::process::exit(0);
        }
        // 是这边先退出的，要告诉远端。
        drop(stop);
        let _ = outcome.recv_timeout(Duration::from_secs(2));
    }
    std::process::exit(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// waypipe 为每个远端程序各建一条连接，每条交给一个显示进程。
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
                    let _ = display.wait(); // 回收，避免留下僵尸进程
                    drop(dir);
                });
            }
            Err(err) => tracing::error!("启动显示进程失败: {err}"),
        }
    }
}
