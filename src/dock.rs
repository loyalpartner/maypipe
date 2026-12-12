//! Dock 图标：有窗口时显示，图标用远端程序自己的。

use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use dispatch2::DispatchQueue;
use objc2::{rc::Retained, AnyThread, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSImage};
use objc2_foundation::{NSData, NSSize};

use crate::{
    state::App,
    ui::{self, Event},
    window::app_id_of,
};

const FIND_ICON: &str = include_str!("find_icon.sh");
const CACHE_LIFETIME: Duration = Duration::from_secs(30 * 24 * 3600);

pub struct Dock {
    /// 到远端的 ssh 参数（选项加主机）；不是 ssh 模式时没有，用默认图标。
    ssh: Option<Vec<OsString>>,
    /// app_id → 图标。`None` 表示正在取，或远端没有。
    icons: HashMap<String, Option<Retained<NSImage>>>,
    shown: Option<String>,
}

impl Dock {
    pub fn new(ssh: Option<Vec<OsString>>) -> Self {
        Self { ssh, icons: HashMap::new(), shown: None }
    }
}

impl App {
    /// 让 Dock 跟上当前的窗口：没有窗口就隐藏，有就显示当前窗口所属程序的图标。
    pub fn update_dock(&mut self) {
        let ns_app = NSApplication::sharedApplication(self.mtm);
        if !self.windows.iter().any(|w| w.toplevel().is_some() && w.native.is_some()) {
            ns_app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            self.dock.shown = None;
            return;
        }
        show(self.mtm);

        let Some(win) = self.key_window.and_then(|id| self.win(id)) else { return };
        let app_id = app_id_of(win.surface());
        // app_id 来自远端程序，会用作文件名和脚本参数。
        let valid = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        if app_id.is_empty() || app_id.starts_with(['.', '-']) || !app_id.chars().all(valid) {
            return;
        }
        match self.dock.icons.get(&app_id) {
            Some(Some(icon)) if self.dock.shown.as_ref() != Some(&app_id) => {
                unsafe { ns_app.setApplicationIconImage(Some(icon)) };
                self.dock.shown = Some(app_id);
            }
            Some(_) => {}
            None => {
                if let Some(ssh) = self.dock.ssh.clone() {
                    self.dock.icons.insert(app_id.clone(), None);
                    std::thread::spawn(move || {
                        if let Some(data) = load_icon(&ssh, &app_id) {
                            DispatchQueue::main()
                                .exec_async(move || ui::post(Event::IconLoaded { app_id, data }));
                        }
                    });
                }
            }
        }
    }

    pub fn icon_loaded(&mut self, app_id: String, data: &[u8]) {
        let Some(icon) = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(data)) else {
            tracing::debug!("{app_id} 的图标无法解析");
            return;
        };
        // SVG 的标称尺寸可能很小，Dock 会按它栅格化。
        icon.setSize(NSSize::new(512.0, 512.0));
        self.dock.icons.insert(app_id, Some(icon));
        self.update_dock();
    }
}

#[allow(deprecated)] // 新的 activate() 对从终端启动的进程不一定生效
fn show(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        app.activateIgnoringOtherApps(true);
    }
}

/// 先查本地缓存，没有再去远端取。会阻塞，在后台线程调用。
fn load_icon(ssh: &[OsString], app_id: &str) -> Option<Vec<u8>> {
    let cache = cache_path(ssh, app_id);
    if let Some(path) = &cache {
        let age = fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|age| age < CACHE_LIFETIME) {
            return fs::read(path).ok();
        }
    }
    let data = fetch_icon(ssh, app_id)?;
    if let Some(path) = cache {
        if let Err(err) = save_icon(&path, &data) {
            tracing::debug!("缓存图标失败: {err}");
        }
    }
    Some(data)
}

/// 先写临时文件再改名，别的 maypipe 进程不会读到写了一半的图标。
fn save_icon(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().expect("缓存路径总有上级目录");
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.persist(path)?;
    Ok(())
}

fn cache_path(ssh: &[OsString], app_id: &str) -> Option<PathBuf> {
    let host = ssh.last()?.to_str()?.replace('/', "_");
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Caches/maypipe/icons").join(host).join(app_id))
}

/// 另开一条 ssh 连接。需要输密码的主机直接放弃，不打扰用户。
fn fetch_icon(ssh: &[OsString], app_id: &str) -> Option<Vec<u8>> {
    let mut child = Command::new("ssh")
        .args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ClearAllForwardings=yes"])
        .args(ssh)
        .args(["sh", "-s", "--", app_id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(FIND_ICON.as_bytes()).ok()?;
    let output = child.wait_with_output().ok()?;
    if output.stdout.is_empty() {
        tracing::debug!("远端没有找到 {app_id} 的图标: {}", output.status);
        return None;
    }
    Some(output.stdout)
}
