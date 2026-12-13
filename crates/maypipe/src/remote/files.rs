//! Sends files to and from the remote side over a separate connection, without affecting the
//! picture. For both ssh and web addresses, `files.sh` does the work remotely.
//!
//! Everything here blocks, so call it on a background thread. Errors are reasons meant for the
//! user.

use std::{
    ffi::{CString, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    i18n::{pick, tr},
    remote::app_info,
};

const SCRIPT: &str = include_str!("files.sh");
/// The first line the script prints; the results follow it.
const START: &str = "maypipe-files\n";
/// The curl configuration in the session directory for web addresses: the address and the token. It
/// is a file so that others cannot see them in the process list.
pub const CURL_CONFIG: &str = "files.curl";
const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub enum Remote {
    Ssh(Vec<OsString>),
    /// Contains the path of [`CURL_CONFIG`]
    Web(PathBuf),
}

impl Remote {
    /// `ssh` is the arguments the display process received. They may be empty, in which case no
    /// files can be sent.
    pub fn new(ssh: &[OsString], session_dir: &Path) -> Option<Self> {
        let host = ssh.last()?;
        Some(if host.to_string_lossy().starts_with("https://") {
            Self::Web(session_dir.join(CURL_CONFIG))
        } else {
            Self::Ssh(ssh.to_vec())
        })
    }

    /// Returns the files' paths on the remote side. Also deletes files sent more than `keep_days`
    /// days ago. `progress` is called with the number of bytes sent so far; returning an error
    /// stops the transfer.
    pub fn upload(
        &self,
        files: &[PathBuf],
        keep_days: u32,
        mut progress: impl FnMut(u64) -> io::Result<()>,
    ) -> Result<Vec<String>, String> {
        let (mut call, mut stdin) = Call::start(self, "upload")?;
        writeln!(stdin, "{keep_days}").map_err(|err| call.failure(err))?;
        let mut sent = 0;
        for path in files {
            let at = |err: io::Error| tr!("failed to read {}: {err}", "读取 {} 失败: {err}", path.display());
            let mut file = File::open(path).map_err(at)?;
            let size = file.metadata().map_err(at)?.len();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.contains('\n') {
                return Err(tr!("file names cannot contain newlines: {name:?}", "文件名不能换行: {name:?}"));
            }
            let result = writeln!(stdin, "{size} {name}").and_then(|()| {
                copy(&mut file, &mut stdin, size, |len| {
                    sent += len;
                    progress(sent)
                })
            });
            match result {
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Err(changed()),
                result => result.map_err(|err| call.failure(err))?,
            }
        }
        drop(stdin);
        call.lines(files.len())
    }

    /// Anything that is not a regular file has no size.
    pub fn sizes(&self, paths: &[String]) -> Result<Vec<Option<u64>>, String> {
        let (mut call, stdin) = Call::start(self, "sizes")?;
        send_lines(stdin, paths).map_err(|err| call.failure(err))?;
        Ok(call.lines(paths.len())?.iter().map(|size| size.parse().ok()).collect())
    }

    /// Stores files in the Mac's cache directory and returns their paths. For `keep_days` see
    /// [`Self::upload`].
    pub fn download(
        &self,
        files: &[RemoteFile],
        keep_days: u32,
        mut progress: impl FnMut(u64) -> io::Result<()>,
    ) -> Result<Vec<PathBuf>, String> {
        let dir = new_download_dir(keep_days)
            .map_err(|err| tr!("cannot create the cache directory: {err}", "建不了缓存目录: {err}"))?;
        let (mut call, stdin) = Call::start(self, "download")?;
        let paths = files.iter().map(|file| file.path.clone()).collect::<Vec<_>>();
        send_lines(stdin, &paths).map_err(|err| call.failure(err))?;
        let mut received = 0;
        let mut saved = Vec::new();
        for (i, file) in files.iter().enumerate() {
            let size = call.line()?;
            // The size was asked for before starting, and is what the user agreed to.
            if size.parse() != Ok(file.size) {
                return Err(changed());
            }
            let dir = dir.path().join(i.to_string());
            let path = dir.join(safe_name(&file.path));
            let mut local = fs::create_dir(&dir)
                .and_then(|()| File::create_new(&path))
                .map_err(|err| tr!("failed to save {}: {err}", "保存 {} 失败: {err}", path.display()))?;
            let result = copy(&mut call.stdout, &mut local, file.size, |len| {
                received += len;
                progress(received)
            });
            result.map_err(|err| call.failure(err))?;
            quarantine(&path);
            saved.push(path);
        }
        call.finish()?;
        let _ = dir.keep();
        Ok(saved)
    }

    fn command(&self, operation: &str) -> Option<Command> {
        Some(match self {
            Self::Ssh(ssh) => {
                let mut command = app_info::ssh_command(ssh)?;
                // Standard input carries the data, so the script goes into the command, where the
                // remote login shell removes the quotes.
                let script = SCRIPT.replace('\'', r"'\''");
                command.arg(format!("exec sh -c '{script}' files.sh {operation}"));
                command
            }
            Self::Web(config) => {
                let mut command = Command::new("/usr/bin/curl");
                command
                    .args(["-q", "-sS", "--fail", "--no-buffer", "--noproxy", "*"])
                    .args(["--connect-timeout", "10", "--speed-limit", "1", "--speed-time", "30"])
                    .arg("--config")
                    .arg(config)
                    .args(["-H", &format!("maypipe-files: {operation}"), "-H", "Expect:"])
                    .args(["-X", "POST", "-T", "-"]);
                command
            }
        })
    }
}

/// A `files.sh` running on the remote side. Dropping it early ends it.
struct Call {
    child: Child,
    stdout: BufReader<ChildStdout>,
    /// [`START`] has been read
    started: bool,
}

impl Call {
    fn start(remote: &Remote, operation: &str) -> Result<(Self, ChildStdin), String> {
        let mut child = remote
            .command(operation)
            .ok_or(pick("not connected to a remote machine", "没有连到远端"))?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| tr!("failed to connect: {err}", "连接远端失败: {err}"))?;
        let stdin = child.stdin.take().expect("piped above");
        let stdout = BufReader::with_capacity(CHUNK, child.stdout.take().expect("piped above"));
        Ok((Self { child, stdout, started: false }, stdin))
    }

    fn line(&mut self) -> Result<String, String> {
        while !self.started {
            self.started = self.raw_line()?.ends_with(START.trim_end());
        }
        self.raw_line()
    }

    fn raw_line(&mut self) -> Result<String, String> {
        let mut line = Vec::new();
        match self.stdout.read_until(b'\n', &mut line) {
            Ok(_) if line.pop() == Some(b'\n') => Ok(String::from_utf8_lossy(&line).into_owned()),
            Ok(_) => Err(self.failure(io::ErrorKind::UnexpectedEof.into())),
            Err(err) => Err(self.failure(err)),
        }
    }

    /// Reads `count` lines and makes sure the remote side succeeded.
    fn lines(mut self, count: usize) -> Result<Vec<String>, String> {
        let lines = (0..count).map(|_| self.line()).collect::<Result<_, _>>()?;
        self.finish()?;
        Ok(lines)
    }

    fn finish(mut self) -> Result<(), String> {
        match self.child.wait() {
            Ok(status) if status.success() => Ok(()),
            _ => Err(self.failure(io::ErrorKind::BrokenPipe.into())),
        }
    }

    /// Turns an error into a reason the user can understand. If the remote side hung up first, its
    /// error output has the reason.
    fn failure(&mut self, err: io::Error) -> String {
        if !matches!(err.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof) {
            return err.to_string();
        }
        let mut output = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_string(&mut output);
        }
        if output.contains("error: 404") {
            return pick("the remote version is too old to transfer files", "远端的版本太旧，不支持传文件")
                .into();
        }
        let reason = output.lines().map(str::trim).rfind(|line| !line.is_empty());
        reason.map_or(pick("the connection was lost", "连接断开了").into(), str::to_owned)
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Copies exactly `size` bytes, reporting the length of each chunk.
fn copy(
    from: &mut impl Read,
    to: &mut impl Write,
    size: u64,
    mut progress: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let mut buffer = vec![0; CHUNK];
    let mut from = from.take(size);
    while from.limit() > 0 {
        let len = from.read(&mut buffer)?;
        if len == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        to.write_all(&buffer[..len])?;
        progress(len as u64)?;
    }
    Ok(())
}

fn send_lines(mut stdin: ChildStdin, lines: &[String]) -> io::Result<()> {
    lines.iter().try_for_each(|line| writeln!(stdin, "{line}"))
}

/// Uses a new directory for every download, and deletes old ones.
fn new_download_dir(keep_days: u32) -> io::Result<tempfile::TempDir> {
    let home = std::env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?;
    let dir = PathBuf::from(home).join("Library/Caches/maypipe/files");
    fs::create_dir_all(&dir)?;
    let keep = Duration::from_secs(u64::from(keep_days) * 24 * 3600);
    for old in fs::read_dir(&dir)?.flatten() {
        let age = old.metadata().and_then(|meta| meta.modified()).ok().and_then(|time| time.elapsed().ok());
        if age.is_some_and(|age| age > keep) {
            let _ = fs::remove_dir_all(old.path());
        }
    }
    tempfile::tempdir_in(dir)
}

/// The remote side chooses the path, so keep only the file name and no control characters.
pub fn safe_name(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or_default().replace(char::is_control, "_");
    match name.as_str() {
        "" | "." | ".." => pick("Untitled", "未命名").into(),
        _ => name,
    }
}

/// Mark it as coming from an unknown source, like files downloaded by browsers, so that the system
/// checks it on opening.
fn quarantine(path: &Path) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let value = format!("0081;{now:x};maypipe;");
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else { return };
    let (name, value) = (c"com.apple.quarantine", value.as_bytes());
    let result =
        unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) };
    if result != 0 {
        tracing::warn!("failed to mark a downloaded file: {}", io::Error::last_os_error());
    }
}

/// The paths of local files in a `text/uri-list`; other addresses are ignored.
pub fn paths_from_uris(list: &str) -> Vec<String> {
    list.lines().filter_map(|line| decode(line.trim().strip_prefix("file://")?)).collect()
}

/// A file list in `text/uri-list` format.
pub fn uri_list(paths: &[String]) -> String {
    paths.iter().map(|path| uri(path) + "\r\n").collect()
}

fn uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte.into());
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The host name is optional. There must be no newline, or it would be taken for two paths.
fn decode(uri: &str) -> Option<String> {
    let path = &uri[uri.find('/')?..];
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok().filter(|path| !path.contains('\n'))
}

fn changed() -> String {
    pick("the file changed during the transfer", "文件在传的时候变了").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the script locally in place of the remote side.
    fn run(operation: &str, home: &Path, input: &[u8]) -> (bool, Vec<u8>) {
        let mut child = Command::new("sh")
            .args(["-c", SCRIPT, "files.sh", operation])
            .env("XDG_CACHE_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        (output.status.success(), output.stdout.strip_prefix(START.as_bytes()).unwrap().to_vec())
    }

    /// Send one file at a time and no empty ones: the Mac's `head` reads too far and rejects 0,
    /// unlike the one on Linux.
    #[test]
    fn files_survive_a_round_trip() {
        let home = tempfile::tempdir().unwrap();
        for (name, content) in [("it's 100%.txt", &b"a\nb\0c"[..]), (" x ", b"abc")] {
            let file = [format!("7\n{} {name}\n", content.len()).as_bytes(), content].concat();
            let (ok, path) = run("upload", home.path(), &file);
            assert!(ok && path.ends_with(format!("/1/{name}\n").as_bytes()));
            let file = [format!("{}\n", content.len()).as_bytes(), content].concat();
            assert_eq!(run("download", home.path(), &path), (true, file));
        }
        let sizes = run("sizes", home.path(), b"/\n/no/such/file\n/etc/hosts\n").1;
        assert!(sizes.starts_with(b"-\n-\n") && sizes.len() > 5);
    }

    #[test]
    fn incomplete_or_unsafe_uploads_leave_nothing() {
        let home = tempfile::tempdir().unwrap();
        for input in [&b"7\n5 short\nabc"[..], b"7\n3 ../up\nabc", b"7\n3 ..\nabc", b"0\n3 a\nabc"] {
            let (ok, output) = run("upload", home.path(), input);
            assert!(!ok && output.is_empty());
            assert_eq!(fs::read_dir(home.path().join("maypipe/files")).unwrap().count(), 0);
        }
    }

    #[test]
    fn old_uploads_are_removed() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("maypipe/files");
        for (name, hours) in [("expired", 49), ("kept", 47)] {
            fs::create_dir_all(dir.join(name)).unwrap();
            let time = SystemTime::now() - Duration::from_secs(hours * 3600);
            File::open(dir.join(name)).unwrap().set_modified(time).unwrap();
        }
        assert!(run("upload", home.path(), b"2\n1 a\nb").0);
        assert!(!dir.join("expired").exists() && dir.join("kept").exists());
    }

    #[test]
    fn uris_and_paths() {
        let path = "/tmp/报告 100%#?.pdf";
        assert!(uri(path).is_ascii());
        let list = format!("# comment\r\n{}\r\nfile://box/a%20b\r\nhttps://example.com/\r\n", uri(path));
        assert_eq!(paths_from_uris(&list), [path, "/a b"]);
        assert!(paths_from_uris("file:///a%0Ab\nfile:///%zz\nfile:///%e6").is_empty());
    }

    #[test]
    fn remote_names_stay_in_the_directory() {
        let untitled = pick("Untitled", "未命名");
        let names = ["/a/报告.pdf", "/a/..", "/", "/a/x\ry"].map(safe_name);
        assert_eq!(names, ["报告.pdf", untitled, untitled, "x_y"]);
    }
}
