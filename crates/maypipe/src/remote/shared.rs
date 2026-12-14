//! Multiplexing: `maypipe -d` keeps one ssh connection and one tray in the background, shared by
//! every later maypipe to the same machine.
//!
//! Sharing relies on ssh's own ControlMaster. The background process holds a lock on a file in the
//! directory, which tells other processes that it is alive. A maypipe that shares the connection
//! puts its session directory inside this directory, so that the tray can find the program's
//! windows.

use std::{
    collections::hash_map::DefaultHasher,
    convert::Infallible,
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    hash::{Hash, Hasher},
    io,
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::Duration,
};

use ibus::dbus::AnyError;

use crate::{
    i18n::{pick, tr},
    tray,
};

/// Starts the background process when given as the first argument, followed by the shared
/// directory, the remote address and the ssh arguments.
pub const SUBCOMMAND: &str = "__shared";

/// The ssh arguments the background process uses to connect and disconnect.
static SSH: OnceLock<Vec<OsString>> = OnceLock::new();

/// The shared directory for this machine, or `None` if no background process is running.
pub fn find(ssh: &[OsString]) -> Option<PathBuf> {
    let (dir, _) = locate(ssh).ok()?;
    matches!(File::open(lock_path(&dir)).ok()?.try_lock(), Err(TryLockError::WouldBlock)).then_some(dir)
}

/// Options that make ssh use the shared connection. If it is gone, ssh opens its own.
pub fn ssh_options(dir: &Path) -> [OsString; 4] {
    let mut path = OsString::from("ControlPath=");
    path.push(dir.join("ssh"));
    // The user's configuration may say auto; another ssh must not take the shared connection's
    // place.
    ["-o".into(), path, "-o".into(), "ControlMaster=no".into()]
}

/// Makes sure the shared connection exists. Runs in the terminal, so a password can be entered if
/// needed.
pub fn start(ssh: &[OsString]) -> Result<(), AnyError> {
    let (dir, address) = locate(ssh)?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let lock = OpenOptions::new().create(true).append(true).open(lock_path(&dir))?;
    if lock.try_lock().is_err() {
        println!("{}", tr!("Sharing the connection to {address}", "正在共用到 {address} 的连接"));
        return Ok(());
    }
    let ssh = [&ssh_options(&dir)[..], ssh].concat();
    // if the background process was killed, its connection may still be there
    control(&ssh, "exit");

    let status = Command::new("ssh")
        .args(["-f", "-N", "-T", "-o", "ControlMaster=yes"])
        .args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"])
        .args(&ssh)
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(tr!("cannot connect to {address}", "连不上 {address}").into());
    }
    in_background()?
        .arg(SUBCOMMAND)
        .args([dir.as_os_str(), address.as_ref()])
        .args(&ssh)
        .stdin(lock) // the lock passes to the background process with this file, without a gap
        .spawn()?;
    println!(
        "{}",
        tr!(
            "Connected to {address}. Later maypipe ssh commands will share this connection. \
             Disconnect from the maypipe icon in the menu bar.",
            "已连接 {address}，之后的 maypipe ssh 会共用这条连接。从菜单栏的 maypipe 图标断开。"
        )
    );
    Ok(())
}

/// Runs `maypipe args…` in the background without occupying the terminal.
pub fn launch(args: &[OsString]) -> io::Result<()> {
    in_background()?.args(args).spawn().map(drop)
}

/// In its own process group, so neither Ctrl+C nor closing the terminal affects it.
fn in_background() -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

/// Entry point of the background process.
pub fn run(args: Vec<OsString>) -> Result<Infallible, AnyError> {
    let [dir, address, ssh @ ..] = &args[..] else { return Err("missing arguments".into()) };
    let _ = SSH.set(ssh.to_vec());
    tray::run_shared(dir.into(), &address.to_string_lossy(), ssh)
}

/// Closes the shared connection, along with the programs using it.
pub fn disconnect() -> ! {
    if let Some(ssh) = SSH.get() {
        control(ssh, "exit");
    }
    std::process::exit(0)
}

pub fn wait_until_disconnected() {
    while SSH.get().is_some_and(|ssh| control(ssh, "check")) {
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Sends a command to the shared connection and returns whether it succeeded.
fn control(ssh: &[OsString], command: &str) -> bool {
    let status = Command::new("ssh")
        .args(["-O", command])
        .args(ssh)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    status.is_ok_and(|status| status.success())
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join("lock")
}

/// Returns the shared directory and `user@host`. ssh parses the arguments and configuration itself,
/// so every way of writing the same machine gives the same directory.
fn locate(ssh: &[OsString]) -> io::Result<(PathBuf, String)> {
    let output = Command::new("ssh").arg("-G").args(ssh).stderr(Stdio::null()).output()?;
    let config = String::from_utf8_lossy(&output.stdout);
    let value = |name: &str| {
        config.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')).unwrap_or_default()
    };
    let (user, host, port) = (value("user"), value("hostname"), value("port"));
    if host.is_empty() {
        return Err(io::Error::other(pick("invalid ssh arguments", "ssh 参数不对")));
    }
    let mut hasher = DefaultHasher::new();
    // The directory name also marks where programs come from on the remote side. Include the
    // temporary directory, which differs on every Mac, to avoid clashes.
    (std::env::temp_dir(), user, host, port).hash(&mut hasher);
    // Socket paths are limited to 104 bytes, so the name must be short. Do not use the temporary
    // directory: the system removes files that have not been used for a few days.
    let dir =
        std::env::home_dir().ok_or_else(|| io::Error::other(pick("no home directory", "没有主目录")))?;
    let name = format!("{:08x}", hasher.finish() as u32);
    Ok((dir.join("Library/Caches/maypipe").join(name), format!("{user}@{host}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_machine_gets_the_same_directory() {
        let dir = |line: &str| {
            let args: Vec<_> = line.split(' ').map(OsString::from).collect();
            locate(&args).unwrap()
        };
        assert_eq!(dir("-F none -p1922 u@example.com"), dir("-F none -p 1922 -l u example.com"));
        assert_ne!(dir("-F none u@example.com").0, dir("-F none -p1922 u@example.com").0);
        assert_eq!(dir("-F none u@example.com").1, "u@example.com");
    }

    #[test]
    fn nothing_is_shared_until_started() {
        assert_eq!(find(&["-F", "none", "u@never-started.example"].map(OsString::from)), None);
    }
}
