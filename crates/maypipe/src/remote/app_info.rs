//! Asks the remote side for a program's name and icon (from its .desktop file) and for the host
//! name.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const FIND_APP: &str = include_str!("find_app.sh");

/// Parts that were not found are empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppInfo {
    pub name: String,
    pub icon: Vec<u8>,
}

impl AppInfo {
    /// For the format see `find_app.sh`; cache files use it too.
    fn parse(data: &[u8]) -> Self {
        let end = data.iter().position(|&b| b == b'\n').unwrap_or(data.len());
        let name = String::from_utf8_lossy(&data[..end]).trim().to_owned();
        Self { name, icon: data.get(end + 1..).unwrap_or_default().to_vec() }
    }
}

/// What was fetched last time, for showing immediately; update it with [`fetch`] afterwards.
pub fn cached(ssh: &[OsString], app_id: &str) -> Option<AppInfo> {
    let data = fs::read(cache_path(ssh, app_id)?).ok()?;
    Some(AppInfo::parse(&data))
}

/// Fetches it from the remote side and stores it. Blocks, so call it on a background thread.
pub fn fetch(ssh: &[OsString], app_id: &str) -> Option<AppInfo> {
    // If the script ran at all, it prints at least a newline.
    let Some(data) = run_script(ssh, FIND_APP, app_id).filter(|data| !data.is_empty()) else {
        tracing::debug!("failed to ask the remote side about {app_id}");
        return None;
    };
    if let Some(Err(err)) = cache_path(ssh, app_id).map(|path| save(&path, &data)) {
        tracing::debug!("failed to cache {app_id}: {err}");
    }
    Some(AppInfo::parse(&data))
}

/// Stores information sent by the remote side, for [`cached`] to use later.
pub fn store(address: &OsStr, app_id: &str, data: &[u8]) {
    let Some(path) = cache_path(&[address.to_owned()], app_id) else { return };
    if let Err(err) = save(&path, data) {
        tracing::debug!("failed to cache {app_id}: {err}");
    }
}

/// Asks the remote machine for its name. Blocks, so call it on a background thread.
///
/// Not cached: the same address with another port, or at another time, may be a different machine,
/// and a wrong label is worse than none.
pub fn host_name(ssh: &[OsString]) -> Option<String> {
    let output = run_script(ssh, "uname -n", "")?;
    last_line(&output)
}

/// The remote shell's startup files may print something first; the result is on the last line.
fn last_line(output: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    Some(line.to_owned())
}

/// Write to a temporary file and rename it, so that other processes never read half the content.
pub fn save(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().expect("cache paths always have a parent");
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.persist(path)?;
    Ok(())
}

/// The remote side chooses the app_id, so it must not point to another directory.
fn cache_path(ssh: &[OsString], app_id: &str) -> Option<PathBuf> {
    if app_id.is_empty() || app_id.starts_with('.') || app_id.contains('/') {
        return None;
    }
    let host = ssh.last()?.to_str()?.replace('/', "_");
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Caches/maypipe/apps").join(host).join(app_id))
}

/// Runs a script over a separate ssh connection.
fn run_script(ssh: &[OsString], script: &str, arg: &str) -> Option<Vec<u8>> {
    let mut child = ssh_command(ssh)?
        .args(["sh", "-s", "--", arg])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(script.as_bytes()).ok()?;
    let output = child.wait_with_output().ok()?;
    // 255 is an error of ssh itself, such as a dropped connection, so the output is incomplete.
    (output.status.code() != Some(255)).then_some(output.stdout)
}

/// A separate ssh connection; append the command to run. Hosts that need a password simply fail,
/// without bothering the user.
pub fn ssh_command(ssh: &[OsString]) -> Option<Command> {
    let (host, options) = ssh.split_last()?;
    if host.to_string_lossy().starts_with("https://") {
        return None; // not connected over ssh, see websocket.rs
    }
    let mut command = Command::new("ssh");
    command
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ClearAllForwardings=yes"])
        // do not wait forever when the network is down
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
        .args(options)
        // after the user's options to override a possible -t; allocating a terminal would corrupt
        // binary output
        .arg("-T")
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
