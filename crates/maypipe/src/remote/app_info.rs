//! 到远端查询：程序的名称和图标（来自它的 .desktop 文件），以及主机名。

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const FIND_APP: &str = include_str!("find_app.sh");
const CACHE_LIFETIME: Duration = Duration::from_secs(30 * 24 * 3600);

/// 没找到的部分为空。
#[derive(Debug, Default, PartialEq)]
pub struct AppInfo {
    pub name: String,
    pub icon: Vec<u8>,
}

impl AppInfo {
    /// 格式见 `find_app.sh`，缓存文件也是这个格式。
    fn parse(data: &[u8]) -> Self {
        let end = data.iter().position(|&b| b == b'\n').unwrap_or(data.len());
        let name = String::from_utf8_lossy(&data[..end]).trim().to_owned();
        Self { name, icon: data.get(end + 1..).unwrap_or_default().to_vec() }
    }
}

/// 先查本地缓存，没有再去远端取。会阻塞，在后台线程调用。
pub fn load(ssh: &[OsString], app_id: &str) -> AppInfo {
    let cache = cache_path(ssh, app_id);
    if let Some(data) = cache.as_deref().and_then(read_fresh) {
        return AppInfo::parse(&data);
    }
    // 脚本只要跑成了，至少会输出一个换行；远端没有这个程序的信息也要缓存，免得每次启动都重查。
    let Some(data) = run_script(ssh, FIND_APP, app_id).filter(|data| !data.is_empty()) else {
        tracing::debug!("连接远端查询 {app_id} 失败");
        return AppInfo::default();
    };
    if let Some(Err(err)) = cache.map(|path| save(&path, &data)) {
        tracing::debug!("缓存 {app_id} 失败: {err}");
    }
    AppInfo::parse(&data)
}

/// 存下远端主动发来的信息，之后 [`load`] 直接用。
pub fn store(address: &OsStr, app_id: &str, data: &[u8]) {
    let Some(path) = cache_path(&[address.to_owned()], app_id) else { return };
    if let Err(err) = save(&path, data) {
        tracing::debug!("缓存 {app_id} 失败: {err}");
    }
}

/// 问远端自己叫什么。会阻塞，在后台线程调用。
///
/// 不缓存：同一个地址不同端口、不同时候都可能是另一台机器，标错比不标更糟。
pub fn host_name(ssh: &[OsString]) -> Option<String> {
    let output = run_script(ssh, "uname -n", "")?;
    last_line(&output)
}

/// 远端的 shell 启动文件可能先打印别的内容，结果在最后一行。
fn last_line(output: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    Some(line.to_owned())
}

fn read_fresh(path: &Path) -> Option<Vec<u8>> {
    let age = fs::metadata(path).ok()?.modified().ok()?.elapsed().ok()?;
    (age < CACHE_LIFETIME).then(|| fs::read(path).ok())?
}

/// 先写临时文件再改名，别的进程不会读到写了一半的内容。
pub fn save(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().expect("缓存路径总有上级目录");
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.persist(path)?;
    Ok(())
}

/// app_id 由远端决定，不能让它指到别的目录去。
fn cache_path(ssh: &[OsString], app_id: &str) -> Option<PathBuf> {
    if app_id.is_empty() || app_id.starts_with('.') || app_id.contains('/') {
        return None;
    }
    let host = ssh.last()?.to_str()?.replace('/', "_");
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Caches/maypipe/apps").join(host).join(app_id))
}

/// 另开一条 ssh 连接执行脚本。
fn run_script(ssh: &[OsString], script: &str, arg: &str) -> Option<Vec<u8>> {
    let mut child = ssh_command(ssh)?
        .args(["sh", "-s", "--", arg])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(script.as_bytes()).ok()?;
    Some(child.wait_with_output().ok()?.stdout)
}

/// 另开一条 ssh 连接，后面接着加要执行的命令。需要输密码的主机会直接失败，不打扰用户。
pub fn ssh_command(ssh: &[OsString]) -> Option<Command> {
    let (host, options) = ssh.split_last()?;
    if host.to_string_lossy().starts_with("https://") {
        return None; // 不是经 ssh 连的，见 websocket.rs
    }
    let mut command = Command::new("ssh");
    command
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ClearAllForwardings=yes"])
        .args(options)
        .arg("-T") // 放在用户选项之后，盖过可能有的 -t；分配了终端会弄坏二进制输出
        .arg(host);
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_name_is_the_last_line() {
        assert_eq!(last_line(b"welcome!\nbox\n\n").as_deref(), Some("box"));
        assert_eq!(last_line(b"\n"), None);
    }

    #[test]
    fn name_is_the_first_line_and_the_rest_is_the_icon() {
        let info = |name: &str, icon: &[u8]| AppInfo { name: name.into(), icon: icon.into() };
        assert_eq!(AppInfo::parse(b"Google Chrome\n\x89PNG\n\x00"), info("Google Chrome", b"\x89PNG\n\x00"));
        assert_eq!(AppInfo::parse(b"\n<svg/>"), info("", b"<svg/>"));
        assert_eq!(AppInfo::parse(b"foot\n"), info("foot", b""));
        assert_eq!(AppInfo::parse(b""), AppInfo::default());
    }
}
