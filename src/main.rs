//! maypipe：像在 Linux 上用 waypipe 一样，把远程 Wayland 程序显示成原生 Mac 窗口。
//!
//! 进程内起一个小 compositor，再把参数交给 waypipe；waypipe 退出，maypipe 跟着退出。

mod args;
mod clipboard;
mod cursor;
mod dock;
mod input;
mod keymap;
mod layout;
mod metal;
mod shm;
mod state;
mod ui;
mod window;

use std::{
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    process::{Command, ExitCode},
    sync::atomic::{AtomicI32, Ordering},
};

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use smithay::reexports::wayland_server::{Display, ListeningSocket};

use dock::Dock;
use state::App;

const USAGE: &str = "\
maypipe - 把远程 Linux 的 Wayland 程序显示成原生 Mac 窗口

用法:
  maypipe [waypipe 选项] ssh [ssh 选项] user@host [程序 [参数...]]

例子:
  maypipe ssh user@host                   # 进入远端 shell，在里面启动的图形程序都显示到 Mac
  maypipe ssh user@host foot              # 直接启动一个程序
  maypipe -c zstd ssh -p 2222 user@host firefox
  maypipe --xwls ssh user@host xterm      # X11 程序，远端需要 xwayland-satellite

参数含义与 waypipe 相同，完整选项见 `waypipe --help`。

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

pub fn terminate_child() {
    forward_signal(libc::SIGTERM);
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

    match run(args) {
        Ok(never) => match never {},
        Err(err) => {
            eprintln!("maypipe: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<std::ffi::OsString>) -> Result<std::convert::Infallible, Box<dyn std::error::Error>> {
    let args = args::move_ssh_options_before_host(args);
    let mtm = MainThreadMarker::new().expect("main 在主线程上运行");

    let dir = tempfile::Builder::new().prefix("maypipe-").tempdir()?;
    let socket_path = dir.path().join("wayland-0");
    let listener = ListeningSocket::bind_absolute(socket_path.clone())?;

    let mut display: Display<App> = Display::new()?;
    ui::init_app(mtm);
    let app = App::new(&display.handle(), mtm, Dock::new(args::ssh_destination(&args)))?;

    let fds = [listener.as_raw_fd(), display.backend().poll_fd().as_raw_fd()];
    ui::install(display, app, listener);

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

    std::thread::spawn(move || {
        let code = match child.wait() {
            Ok(st) => st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0)),
            Err(_) => 1,
        };
        CHILD.store(0, Ordering::Relaxed);
        // 放到主线程退出，避免和正在进行的窗口操作抢跑。
        DispatchQueue::main().exec_async(move || {
            drop(dir);
            std::process::exit(code);
        });
    });

    std::thread::spawn(move || wait_for_clients(fds));
    ui::run_app(mtm);
    unreachable!("NSApplication.run 不会返回")
}

/// 后台线程只负责等数据；协议状态和窗口全部在主线程上处理。
fn wait_for_clients(fds: [libc::c_int; 2]) {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    loop {
        let mut pfds = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            tracing::error!("poll 失败: {err}");
            return;
        }
        let done = done_tx.clone();
        DispatchQueue::main().exec_async(move || {
            ui::pump();
            let _ = done.send(());
        });
        // 等主线程读完再 poll，否则同一批数据会反复唤醒。
        if done_rx.recv().is_err() {
            return;
        }
    }
}
