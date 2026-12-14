//! The display process: a small compositor for one remote program, which exits when the connection
//! closes.
//!
//! macOS only gives a program its own Dock icon and Cmd+Tab entry if it has its own process.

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

/// An internal subcommand, only used by [`spawn`]. stdin is the client's connection, stdout the
/// connection to the IBus service (or /dev/null). The ssh arguments for reaching the remote machine
/// follow, and may be empty.
pub const SUBCOMMAND: &str = "__display";

/// Prefix of the directory a display process runs from, used to confirm that it is a copy made by
/// [`spawn`].
const DIR_PREFIX: &str = "display-";

/// File name of the window appearance in the session directory. Display processes get the path from
/// the environment variable of the same name.
pub const APPEARANCE: &str = "MAYPIPE_APPEARANCE";

/// This file in the session directory means the remote side is disconnected and we are
/// reconnecting.
const DISCONNECTED: &str = "disconnected";

/// Called by the main process to show or remove the disconnected notice on all windows.
pub fn set_disconnected(session_dir: &Path, disconnected: bool) -> io::Result<()> {
    let path = session_dir.join(DISCONNECTED);
    if disconnected {
        fs::write(path, "")
    } else {
        fs::remove_file(path)
    }
}

/// Called by the main process to start a display process, with the client's connection as its
/// stdin.
///
/// It runs from a copy in `session_dir` so that it can rename itself, see [`set_app_name`]. The
/// returned directory must be kept until it exits.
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

/// Sent to the display process when its tray icon is clicked.
const COME_FORWARD: libc::c_int = libc::SIGUSR1;

/// Sets the application's name. Must be called before AppKit starts.
pub fn set_app_name(name: &str) {
    let name: String = name.chars().filter(|c| !c.is_control() && *c != '/').take(60).collect();
    // The menu bar uses CFBundleName from the main bundle. Unbundled programs have this dictionary
    // too, and it is mutable.
    if let Some(info) = NSBundle::mainBundle().infoDictionary() {
        let (key, value) = (NSString::from_str("CFBundleName"), NSString::from_str(&name));
        let _: () = unsafe { msg_send![&info, setObject: &*value, forKey: &*key] };
    }
    // The Dock and Cmd+Tab use the name of the executable.
    if let Err(err) = rename_executable(&name) {
        tracing::warn!("failed to set the application name {name}: {err}");
    }
}

fn rename_executable(name: &str) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().and_then(Path::file_name).and_then(|dir| dir.to_str());
    // Only rename the copy made by `spawn`, never the user's installed maypipe.
    if dir.is_some_and(|dir| dir.starts_with(DIR_PREFIX)) {
        fs::rename(&exe, exe.with_file_name(name))?;
    }
    Ok(())
}

/// Entry point of the display process.
pub fn run(ssh: Vec<OsString>) -> Result<Infallible, Box<dyn std::error::Error>> {
    let mtm = MainThreadMarker::new().expect("main runs on the main thread");
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    stream.set_nonblocking(true)?;

    let mut display: Display<App> = Display::new()?;
    // The main process checked this at startup; if it was broken later, programs must still open.
    let mut config = Config::load().unwrap_or_else(|err| {
        tracing::warn!("{err}");
        Config::default()
    });
    let appearance =
        PathBuf::from(std::env::var_os(APPEARANCE).ok_or("missing path of the window appearance")?);
    let remote = appearance.parent().and_then(|session_dir| Remote::new(&ssh, session_dir));
    if let Some(new) = Appearance::load(&appearance) {
        config.set_appearance(new);
    }
    let dock = Dock::new((!ssh.is_empty()).then_some(ssh));
    let mut app = App::new(&display.handle(), mtm, dock, config)?;
    app.text_inputs.ibus = connect_ibus()?;
    app.request_host_name();
    app.files.remote = remote;
    let client = display.handle().insert_client(stream, Arc::new(ClientState::default()))?;
    app.client = Some(client);

    let fd = display.backend().poll_fd().as_raw_fd();
    ui::install(display, app);
    std::thread::spawn(exit_with_parent);
    come_forward_on_signal();
    std::thread::spawn(move || watch_session(&appearance));
    // AppKit starts when the program first asks for a window, since only then is its name known.
    // Connections without windows never start it.
    while !ui::app_kit_started() {
        wait_readable(fd)?;
        ui::pump();
    }
    std::thread::spawn(move || watch_client(fd));
    ui::run_app(mtm);
    unreachable!("NSApplication.run never returns")
}

/// Starts receiving the state of X11 programs' text fields, see `ibus.rs`.
fn connect_ibus() -> io::Result<Option<UnixStream>> {
    let stream = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    if stream.local_addr().is_err() {
        return Ok(None); // not a socket
    }
    ibus::read_lines(stream.try_clone()?, |input| {
        DispatchQueue::main().exec_async(move || ui::post(ui::Event::IbusInput(input)));
    });
    Ok(Some(stream))
}

/// Brings the windows of display process `pid` to the front. The system does not let background
/// processes activate other programs, so it has to do it itself.
pub fn bring_forward(pid: libc::pid_t) {
    unsafe { libc::kill(pid, COME_FORWARD) };
}

fn come_forward_on_signal() {
    // The default action would end the process, so ignore it first; kqueue still receives it.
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
                .exec_async(|| ui::come_forward(MainThreadMarker::new().expect("on the main queue")));
        }
    });
}

/// Exit together with the main process. The connection closing is not enough: after waypipe is
/// killed, the ssh it started may still be connected.
pub fn exit_with_parent() {
    let parent = std::os::unix::process::parent_id();
    if parent == 1 {
        unsafe { libc::_exit(0) } // the main process was already gone before we started watching
    }
    let mut event = libc::kevent {
        ident: parent as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // A failed registration also means the main process is gone, so exit as well.
    unsafe {
        let queue = libc::kqueue();
        while libc::kevent(queue, &event, 1, &mut event, 1, std::ptr::null()) < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
        // The main thread may be busy, so skip exit's cleanup functions to avoid clashing with it;
        // this process has nothing to clean up anyway.
        libc::_exit(0)
    }
}

/// Notifies the main thread when the main process replaces the appearance file or marks a
/// disconnection. Both add or remove files, so watch the session directory.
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
        // Read once after starting to watch, so that earlier changes are not missed.
        if let Some(new) = Appearance::load(appearance) {
            DispatchQueue::main().exec_async(move || ui::post(ui::Event::Appearance(new)));
        }
        let disconnected = session_dir.join(DISCONNECTED).exists();
        DispatchQueue::main().exec_async(move || ui::post(ui::Event::Disconnected(disconnected)));
        unsafe { libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
    }
}

/// The background thread only waits for data; protocol state and windows are handled on the main
/// thread.
fn watch_client(fd: RawFd) {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    loop {
        if let Err(err) = wait_readable(fd) {
            tracing::error!("poll failed: {err}");
            return;
        }
        let done = done_tx.clone();
        DispatchQueue::main().exec_async(move || {
            ui::pump();
            let _ = done.send(());
        });
        // Poll again only after the main thread has read the data, or the same data would keep
        // waking us up.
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
