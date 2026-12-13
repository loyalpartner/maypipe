//! 显示进程：为一个远端程序服务的小 compositor，连接断开就退出。
//!
//! 每个程序单独一个进程，macOS 才会给它单独的 Dock 图标和 Cmd+Tab 项。

use std::{
    convert::Infallible,
    ffi::OsString,
    fs, io,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
};

use dispatch2::DispatchQueue;
use objc2::{msg_send, MainThreadMarker};
use objc2_foundation::{NSBundle, NSString};
use smithay::reexports::wayland_server::Display;
use tempfile::TempDir;

use crate::{
    config::{Appearance, Config},
    input::ibus,
    mac::{dock::Dock, ui},
    remote::files::Remote,
    wayland::state::{App, ClientState},
};

/// 内部子命令，只由 [`spawn`] 使用。stdin 是客户端的连接，stdout 是到 IBus 服务的连接
/// （没有则是 /dev/null）。后面跟到远端的 ssh 参数，可以为空。
pub const SUBCOMMAND: &str = "__display";

/// 显示进程所在目录的前缀，用来确认自己是 [`spawn`] 建的副本。
const DIR_PREFIX: &str = "display-";

/// 窗口外观的文件名，在会话目录里；路径用同名的环境变量告诉显示进程。
pub const APPEARANCE: &str = "MAYPIPE_APPEARANCE";

/// 会话目录里有这个文件，表示和远端断开了，正在重连。
const DISCONNECTED: &str = "disconnected";

/// 由主进程调用，让所有窗口显示或去掉断线提示。
pub fn set_disconnected(session_dir: &Path, disconnected: bool) -> io::Result<()> {
    let path = session_dir.join(DISCONNECTED);
    if disconnected {
        fs::write(path, "")
    } else {
        fs::remove_file(path)
    }
}

/// 由主进程调用：启动一个显示进程，把客户端连接作为它的 stdin 交过去。
///
/// 显示进程从 `session_dir` 里的一份副本启动，这样它可以给自己改名，见 [`set_app_name`]。
/// 返回的目录要留到它退出。
pub fn spawn(
    session_dir: &Path,
    stream: UnixStream,
    ibus: Option<UnixStream>,
    ssh: Option<&[OsString]>,
) -> io::Result<(Child, TempDir)> {
    let dir = tempfile::Builder::new().prefix(DIR_PREFIX).tempdir_in(session_dir)?;
    let exe = dir.path().join("maypipe");
    fs::copy(std::env::current_exe()?, &exe)?;
    let child = Command::new(exe)
        .arg(SUBCOMMAND)
        .args(ssh.unwrap_or_default())
        .env(APPEARANCE, session_dir.join(APPEARANCE))
        .stdin(OwnedFd::from(stream))
        .stdout(ibus.map_or_else(Stdio::null, |ibus| OwnedFd::from(ibus).into()))
        .spawn()?;
    Ok((child, dir))
}

/// 托盘图标被点击时发给显示进程。
const COME_FORWARD: libc::c_int = libc::SIGUSR1;

/// 设置应用名称，须在 AppKit 启动之前调用。
pub fn set_app_name(name: &str) {
    let name: String = name.chars().filter(|c| !c.is_control() && *c != '/').take(60).collect();
    // 菜单栏用主程序包的 CFBundleName。没有打包的程序也有这个字典，且是可变的。
    if let Some(info) = NSBundle::mainBundle().infoDictionary() {
        let (key, value) = (NSString::from_str("CFBundleName"), NSString::from_str(&name));
        let _: () = unsafe { msg_send![&info, setObject: &*value, forKey: &*key] };
    }
    // Dock 和 Cmd+Tab 用可执行文件名。
    if let Err(err) = rename_executable(&name) {
        tracing::warn!("设置应用名称 {name} 失败: {err}");
    }
}

fn rename_executable(name: &str) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().and_then(Path::file_name).and_then(|dir| dir.to_str());
    // 只改 `spawn` 建的副本，绝不能动用户安装的 maypipe。
    if dir.is_some_and(|dir| dir.starts_with(DIR_PREFIX)) {
        fs::rename(&exe, exe.with_file_name(name))?;
    }
    Ok(())
}

/// 显示进程的入口。
pub fn run(ssh: Vec<OsString>) -> Result<Infallible, Box<dyn std::error::Error>> {
    let mtm = MainThreadMarker::new().expect("main 在主线程上运行");
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    stream.set_nonblocking(true)?;

    let mut display: Display<App> = Display::new()?;
    // 主进程启动时已检查过；之后才改坏的，不能让程序打不开。
    let mut config = Config::load().unwrap_or_else(|err| {
        tracing::warn!("{err}");
        Config::default()
    });
    let appearance = PathBuf::from(std::env::var_os(APPEARANCE).ok_or("缺少窗口外观的路径")?);
    let remote = appearance.parent().and_then(|session_dir| Remote::new(&ssh, session_dir));
    if let Some(new) = Appearance::load(&appearance) {
        config.set_appearance(new);
    }
    let dock = Dock::new((!ssh.is_empty()).then_some(ssh));
    let mut app = App::new(&display.handle(), mtm, dock, config)?;
    app.text_inputs.ibus = connect_ibus()?;
    app.request_host_name();
    app.files.remote = remote;
    display.handle().insert_client(stream, Arc::new(ClientState::default()))?;

    let fd = display.backend().poll_fd().as_raw_fd();
    ui::install(display, app);
    std::thread::spawn(exit_with_parent);
    come_forward_on_signal();
    std::thread::spawn(move || watch_session(&appearance));
    // 程序第一次请求窗口时才启动 AppKit，那时才知道应用名称；没有窗口的连接始终不启动。
    while !ui::app_kit_started() {
        wait_readable(fd)?;
        ui::pump();
    }
    std::thread::spawn(move || watch_client(fd));
    ui::run_app(mtm);
    unreachable!("NSApplication.run 不会返回")
}

/// 开始接收 X11 程序的输入框状态，见 `ibus.rs`。
fn connect_ibus() -> io::Result<Option<UnixStream>> {
    let stream = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    if stream.local_addr().is_err() {
        return Ok(None); // 不是 socket
    }
    ibus::read_lines(stream.try_clone()?, |input| {
        DispatchQueue::main().exec_async(move || ui::post(ui::Event::IbusInput(input)));
    });
    Ok(Some(stream))
}

/// 让显示进程 `pid` 的窗口到最前面。系统不允许后台进程激活别的程序，只能请它自己来。
pub fn bring_forward(pid: libc::pid_t) {
    unsafe { libc::kill(pid, COME_FORWARD) };
}

fn come_forward_on_signal() {
    // 默认会终止进程，要先忽略；kqueue 仍能收到。
    unsafe { libc::signal(COME_FORWARD, libc::SIG_IGN) };
    std::thread::spawn(|| {
        let mut event = libc::kevent {
            ident: COME_FORWARD as usize,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let queue = unsafe { libc::kqueue() };
        while unsafe { libc::kevent(queue, &event, 1, &mut event, 1, std::ptr::null()) } == 1 {
            event.flags = libc::EV_ADD;
            DispatchQueue::main()
                .exec_async(|| ui::come_forward(MainThreadMarker::new().expect("在主队列上")));
        }
    });
}

/// 主进程退出时跟着退出。不能只靠连接断开：waypipe 被终止后，它启动的 ssh 可能还连着。
pub fn exit_with_parent() {
    let parent = std::os::unix::process::parent_id();
    if parent == 1 {
        unsafe { libc::_exit(0) } // 还没开始监听，主进程就已经不在了
    }
    let mut event = libc::kevent {
        ident: parent as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // 注册失败也说明主进程已经不在了，同样退出。
    unsafe {
        let queue = libc::kqueue();
        while libc::kevent(queue, &event, 1, &mut event, 1, std::ptr::null()) < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
        // 主线程可能正忙，不运行 exit 的清理函数以免和它冲突；本进程也没有要清理的东西。
        libc::_exit(0)
    }
}

/// 主进程换上新的外观文件，或标明断线时，通知主线程。都是增减文件，所以盯着会话目录。
fn watch_session(appearance: &Path) {
    let Some(session_dir) = appearance.parent() else { return };
    let Ok(dir) = fs::File::open(session_dir) else { return };
    let mut event = libc::kevent {
        ident: dir.as_raw_fd() as usize,
        filter: libc::EVFILT_VNODE,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: libc::NOTE_WRITE,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let queue = unsafe { libc::kqueue() };
    if unsafe { libc::kevent(queue, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        return;
    }
    loop {
        // 开始监听之后先读一次，免得漏掉在那之前的改动。
        if let Some(new) = Appearance::load(appearance) {
            DispatchQueue::main().exec_async(move || ui::post(ui::Event::Appearance(new)));
        }
        let disconnected = session_dir.join(DISCONNECTED).exists();
        DispatchQueue::main().exec_async(move || ui::post(ui::Event::Disconnected(disconnected)));
        unsafe { libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
    }
}

/// 后台线程只负责等数据；协议状态和窗口全部在主线程上处理。
fn watch_client(fd: RawFd) {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    loop {
        if let Err(err) = wait_readable(fd) {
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

fn wait_readable(fd: RawFd) -> io::Result<()> {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    while unsafe { libc::poll(&mut pfd, 1, -1) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(())
}
