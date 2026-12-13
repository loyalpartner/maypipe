//! 和远端互传文件，另开一条连接，不影响画面。ssh 和网址两种方式都由远端的 `files.sh` 收发。
//!
//! 都会阻塞，在后台线程调用。错误是给用户看的原因。

use std::{
    ffi::{CString, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::remote::app_info;

const SCRIPT: &str = include_str!("files.sh");
/// 脚本输出的第一行，之后才是结果。
const START: &str = "maypipe-files\n";
/// 用网址连接时，会话目录里的 curl 配置：网址和令牌。放在文件里，免得别人从进程列表看到。
pub const CURL_CONFIG: &str = "files.curl";
const CHANGED: &str = "文件在传的时候变了";
const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub enum Remote {
    Ssh(Vec<OsString>),
    /// 内容是 [`CURL_CONFIG`] 的路径
    Web(PathBuf),
}

impl Remote {
    /// `ssh` 是显示进程收到的参数，可能是空的，那样就传不了。
    pub fn new(ssh: &[OsString], session_dir: &Path) -> Option<Self> {
        let host = ssh.last()?;
        Some(if host.to_string_lossy().starts_with("https://") {
            Self::Web(session_dir.join(CURL_CONFIG))
        } else {
            Self::Ssh(ssh.to_vec())
        })
    }

    /// 返回文件在远端的路径。顺便删掉以前传的、超过 `keep_days` 天的。
    /// `progress` 的参数是已经传了多少字节，返回错误就停下。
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
            let at = |err: io::Error| format!("读取 {} 失败: {err}", path.display());
            let mut file = File::open(path).map_err(at)?;
            let size = file.metadata().map_err(at)?.len();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.contains('\n') {
                return Err(format!("文件名不能换行: {name:?}"));
            }
            let result = writeln!(stdin, "{size} {name}").and_then(|()| {
                copy(&mut file, &mut stdin, size, |len| {
                    sent += len;
                    progress(sent)
                })
            });
            match result {
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Err(CHANGED.into()),
                result => result.map_err(|err| call.failure(err))?,
            }
        }
        drop(stdin);
        call.lines(files.len())
    }

    /// 不是普通文件的没有大小。
    pub fn sizes(&self, paths: &[String]) -> Result<Vec<Option<u64>>, String> {
        let (mut call, stdin) = Call::start(self, "sizes")?;
        send_lines(stdin, paths).map_err(|err| call.failure(err))?;
        Ok(call.lines(paths.len())?.iter().map(|size| size.parse().ok()).collect())
    }

    /// 存到 Mac 的缓存目录，返回路径。`keep_days` 同 [`Self::upload`]。
    pub fn download(
        &self,
        files: &[RemoteFile],
        keep_days: u32,
        mut progress: impl FnMut(u64) -> io::Result<()>,
    ) -> Result<Vec<PathBuf>, String> {
        let dir = new_download_dir(keep_days).map_err(|err| format!("建不了缓存目录: {err}"))?;
        let (mut call, stdin) = Call::start(self, "download")?;
        let paths = files.iter().map(|file| file.path.clone()).collect::<Vec<_>>();
        send_lines(stdin, &paths).map_err(|err| call.failure(err))?;
        let mut received = 0;
        let mut saved = Vec::new();
        for (i, file) in files.iter().enumerate() {
            let size = call.line()?;
            // 开始之前问过大小，用户同意的也是那个大小。
            if size.parse() != Ok(file.size) {
                return Err(CHANGED.into());
            }
            let dir = dir.path().join(i.to_string());
            let path = dir.join(safe_name(&file.path));
            let mut local = fs::create_dir(&dir)
                .and_then(|()| File::create_new(&path))
                .map_err(|err| format!("保存 {} 失败: {err}", path.display()))?;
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
                // 标准输入要传数据，所以脚本放在命令里，由远端的登录 shell 去掉引号。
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

/// 正在远端运行的一次 `files.sh`。中途放弃就结束它。
struct Call {
    child: Child,
    stdout: BufReader<ChildStdout>,
    /// 读过 [`START`] 了
    started: bool,
}

impl Call {
    fn start(remote: &Remote, operation: &str) -> Result<(Self, ChildStdin), String> {
        let mut child = remote
            .command(operation)
            .ok_or("没有连到远端")?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("连接远端失败: {err}"))?;
        let stdin = child.stdin.take().expect("上面设了管道");
        let stdout = BufReader::with_capacity(CHUNK, child.stdout.take().expect("上面设了管道"));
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

    /// 读 `count` 行，并确认远端成功了。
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

    /// 换成用户看得懂的原因。远端先断开的，原因在它的错误输出里。
    fn failure(&mut self, err: io::Error) -> String {
        if !matches!(err.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof) {
            return err.to_string();
        }
        let mut output = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_string(&mut output);
        }
        if output.contains("error: 404") {
            return "远端的版本太旧，不支持传文件".into();
        }
        let reason = output.lines().map(str::trim).rfind(|line| !line.is_empty());
        reason.map_or("连接断开了".into(), str::to_owned)
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 复制正好 `size` 字节，每传一段就报告这一段有多长。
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

/// 每次下载一个新目录，顺便删掉旧的。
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

/// 路径由远端决定，只取文件名，也不留控制字符。
pub fn safe_name(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or_default().replace(char::is_control, "_");
    match name.as_str() {
        "" | "." | ".." => "未命名".into(),
        _ => name,
    }
}

/// 和浏览器下载的文件一样标上来源不明，打开时由系统检查。
fn quarantine(path: &Path) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let value = format!("0081;{now:x};maypipe;");
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else { return };
    let (name, value) = (c"com.apple.quarantine", value.as_bytes());
    let result =
        unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) };
    if result != 0 {
        tracing::warn!("没能标记下载的文件: {}", io::Error::last_os_error());
    }
}

/// `text/uri-list` 里本机文件的路径，其他网址忽略。
pub fn paths_from_uris(list: &str) -> Vec<String> {
    list.lines().filter_map(|line| decode(line.trim().strip_prefix("file://")?)).collect()
}

/// 文件列表的 `text/uri-list` 格式。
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

/// 主机名可以有也可以没有。不能有换行，否则会被当成两个路径。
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 在本机运行脚本，代替远端。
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

    /// 一次只传一个，也不传空的：Mac 的 `head` 会多读，也不接受 0，Linux 的没有这些问题。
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
        let list = format!("# 注释\r\n{}\r\nfile://box/a%20b\r\nhttps://example.com/\r\n", uri(path));
        assert_eq!(paths_from_uris(&list), [path, "/a b"]);
        assert!(paths_from_uris("file:///a%0Ab\nfile:///%zz\nfile:///%e6").is_empty());
    }

    #[test]
    fn remote_names_stay_in_the_directory() {
        let names = ["/a/报告.pdf", "/a/..", "/", "/a/x\ry"].map(safe_name);
        assert_eq!(names, ["报告.pdf", "未命名", "未命名", "x_y"]);
    }
}
