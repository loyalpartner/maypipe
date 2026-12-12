//! 多路复用：`maypipe -d` 在后台保持一条 ssh 连接和一个托盘，之后到同一台机器的 maypipe 都共用它们。
//!
//! 共用连接靠 ssh 自带的 ControlMaster。后台进程一直锁着目录里的一个文件，别的进程据此知道它还在；
//! 共用连接的 maypipe 把自己的会话目录建在这个目录里，托盘才找得到程序的窗口。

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

use crate::{dbus::AnyError, tray};

/// 以此为第一个参数启动后台进程，后面是共用目录、远端地址和 ssh 参数。
pub const SUBCOMMAND: &str = "__shared";

/// 后台进程用来连接和断开的 ssh 参数。
static SSH: OnceLock<Vec<OsString>> = OnceLock::new();

/// 到这台机器的共用目录，后台进程没在运行时返回 `None`。
pub fn find(ssh: &[OsString]) -> Option<PathBuf> {
    let (dir, _) = locate(ssh).ok()?;
    matches!(File::open(lock_path(&dir)).ok()?.try_lock(), Err(TryLockError::WouldBlock)).then_some(dir)
}

/// 让 ssh 使用共用连接的选项。共用连接不在了，ssh 会自己另开一条。
pub fn ssh_options(dir: &Path) -> [OsString; 4] {
    let mut path = OsString::from("ControlPath=");
    path.push(dir.join("ssh"));
    // 用户的配置可能是 auto，不能让别的 ssh 占了共用连接的位置。
    ["-o".into(), path, "-o".into(), "ControlMaster=no".into()]
}

/// 确保共用的连接已经建立。在终端里执行，需要时可以输密码。
pub fn start(ssh: &[OsString]) -> Result<(), AnyError> {
    let (dir, address) = locate(ssh)?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let lock = OpenOptions::new().create(true).append(true).open(lock_path(&dir))?;
    if lock.try_lock().is_err() {
        println!("正在共用到 {address} 的连接");
        return Ok(());
    }
    let ssh = [&ssh_options(&dir)[..], ssh].concat();
    control(&ssh, "exit"); // 后台进程被强行结束时，连接可能还留着

    let status = Command::new("ssh")
        .args(["-f", "-N", "-T", "-o", "ControlMaster=yes"])
        .args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"])
        .args(&ssh)
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(format!("连不上 {address}").into());
    }
    in_background()?
        .arg(SUBCOMMAND)
        .args([dir.as_os_str(), address.as_ref()])
        .args(&ssh)
        .stdin(lock) // 锁跟着这个文件交给后台进程，中间没有空档
        .spawn()?;
    println!("已连接 {address}，之后的 maypipe ssh 会共用这条连接。从菜单栏的 maypipe 图标断开。");
    Ok(())
}

/// 在后台执行 `maypipe 参数…`，不占着终端。
pub fn launch(args: &[OsString]) -> io::Result<()> {
    in_background()?.args(args).spawn().map(drop)
}

/// 单独一个进程组，在终端里按 Ctrl+C 或关掉终端都不影响它。
fn in_background() -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

/// 后台进程的入口。
pub fn run(args: Vec<OsString>) -> Result<Infallible, AnyError> {
    let [dir, address, ssh @ ..] = &args[..] else { return Err("缺少参数".into()) };
    let _ = SSH.set(ssh.to_vec());
    tray::run_shared(dir.into(), &address.to_string_lossy(), ssh)
}

/// 断开共用的连接，用它的程序会一起关闭。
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

/// 给共用的连接发命令，返回是否成功。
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

/// 返回共用目录和 `用户@主机`。让 ssh 自己解析参数和配置，同一台机器怎么写都得到同一个目录。
fn locate(ssh: &[OsString]) -> io::Result<(PathBuf, String)> {
    let output = Command::new("ssh").arg("-G").args(ssh).stderr(Stdio::null()).output()?;
    let config = String::from_utf8_lossy(&output.stdout);
    let value = |name: &str| {
        config.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')).unwrap_or_default()
    };
    let (user, host, port) = (value("user"), value("hostname"), value("port"));
    if host.is_empty() {
        return Err(io::Error::other("ssh 参数不对"));
    }
    let mut hasher = DefaultHasher::new();
    // 目录名也用来在远端标明程序的来源，加上每台 Mac 都不同的临时目录，免得重名。
    (std::env::temp_dir(), user, host, port).hash(&mut hasher);
    // 放 socket 的路径最长 104 字节，名称要短。不放在临时目录：系统会清理几天没用过的文件。
    let dir = std::env::home_dir().ok_or_else(|| io::Error::other("没有主目录"))?;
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
