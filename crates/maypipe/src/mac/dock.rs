//! 程序在 Dock 和 Cmd+Tab 里的样子：用远端程序自己的名称和图标，图标带 maypipe 角标。

use std::{
    collections::HashMap,
    ffi::OsString,
    sync::mpsc::{channel, Receiver, Sender},
    time::Duration,
};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplication, NSImage};

use crate::{
    display,
    mac::{
        icon,
        ui::{self, Event},
        window::{app_id_of, Win},
    },
    remote::app_info::{self, AppInfo},
    wayland::state::App,
};

/// 第一次启动某个程序时，最多等这么久去取它的名称；之后有缓存，不用等。
const NAME_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Dock {
    /// 到远端的 ssh 参数（选项加主机），经 WebSocket 连接时是网址。
    /// 都不是时没有，用 app_id 和默认图标。
    pub remote: Option<Vec<OsString>>,
    /// app_id → 图标。`None` 表示正在取。
    icons: HashMap<String, Option<Retained<NSImage>>>,
    shown: Option<String>,
    loaded: (Sender<Loaded>, Receiver<Loaded>),
}

type Loaded = (String, AppInfo);

impl Dock {
    pub fn new(remote: Option<Vec<OsString>>) -> Self {
        Self { remote, icons: HashMap::new(), shown: None, loaded: channel() }
    }

    /// 在后台取名称和图标，结果进 `loaded`，并用事件通知主线程。
    ///
    /// 有缓存就先用，同时再取一次新的：远端可能换了图标主题，或者更新了程序。
    fn request(&mut self, app_id: &str) {
        self.icons.insert(app_id.to_owned(), None);
        let (app_id, ssh, tx) = (app_id.to_owned(), self.remote.clone(), self.loaded.0.clone());
        let ssh = ssh.unwrap_or_default();
        std::thread::spawn(move || {
            let send = |info| {
                let _ = tx.send((app_id.clone(), info));
                DispatchQueue::main().exec_async(|| ui::post(Event::AppInfoLoaded));
            };
            let cached = app_info::cached(&ssh, &app_id);
            if let Some(info) = cached.clone() {
                send(info);
            }
            match app_info::fetch(&ssh, &app_id) {
                Some(fresh) if cached.as_ref() != Some(&fresh) => send(fresh),
                None if cached.is_none() => send(AppInfo::default()),
                _ => {}
            }
        });
    }

    fn store_icon(&mut self, app_id: String, info: &AppInfo) {
        if self.shown.as_ref() == Some(&app_id) {
            self.shown = None; // 换成新的
        }
        self.icons.insert(app_id, icon::with_badge(&info.icon).or_else(icon::mascot));
    }
}

impl App {
    /// 程序第一次请求窗口时调用：确定应用名称，然后启动 AppKit。
    ///
    /// 应用名称只在进程向系统登记时读一次。AppKit 启动时会登记，
    /// `NSScreen` 和键盘布局接口也会，所以都要放到改名之后。
    pub fn start_app_kit(&mut self, i: usize) {
        let name = safe_app_id(&self.windows[i]).map(|app_id| self.load_app_name(app_id));
        display::set_app_name(name.as_deref().unwrap_or("maypipe"));
        ui::init_app(self.mtm);
        self.follow_mac_layout();
    }

    /// 等待取回名称；取不到时用 app_id 的最后一段：org.gnome.Console → Console。
    fn load_app_name(&mut self, app_id: String) -> String {
        self.dock.request(&app_id);
        let fallback = app_id.rsplit('.').next().unwrap_or(&app_id).to_owned();
        let Ok((app_id, info)) = self.dock.loaded.1.recv_timeout(NAME_TIMEOUT) else { return fallback };
        self.dock.store_icon(app_id, &info);
        if info.name.is_empty() {
            fallback
        } else {
            info.name
        }
    }

    /// 让 Dock 图标跟上当前窗口所属的程序。
    ///
    /// 窗口全关时不从 Dock 隐藏：程序常常关掉启动窗口、紧接着开主窗口，而刚隐藏就重新显示，
    /// macOS 会丢掉自定义图标。
    pub fn update_dock(&mut self) {
        // 窗口出现时不一定拿得到焦点，这时用任一窗口的图标，不能留着通用图标。
        let key = self.key_window.and_then(|id| self.win(id));
        let Some(win) = key.or_else(|| self.windows.iter().find(|w| is_shown(w))) else { return };
        let Some(app_id) = safe_app_id(win).filter(|id| self.dock.shown.as_ref() != Some(id)) else { return };
        match self.dock.icons.get(&app_id) {
            Some(Some(icon)) => {
                let ns_app = NSApplication::sharedApplication(self.mtm);
                unsafe { ns_app.setApplicationIconImage(Some(icon)) };
                self.dock.shown = Some(app_id);
            }
            Some(None) => {}
            None => self.dock.request(&app_id),
        }
    }

    pub fn app_info_loaded(&mut self) {
        while let Ok((app_id, info)) = self.dock.loaded.1.try_recv() {
            self.dock.store_icon(app_id, &info);
        }
        self.update_dock();
    }
}

/// app_id 来自远端程序，会用作文件名和脚本参数，含有其他字符的一律不用。
fn safe_app_id(win: &Win) -> Option<String> {
    let valid = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let app_id = app_id_of(win.surface());
    let safe = !app_id.is_empty() && !app_id.starts_with(['.', '-']) && app_id.chars().all(valid);
    safe.then_some(app_id)
}

fn is_shown(win: &Win) -> bool {
    win.toplevel().is_some() && win.native.is_some()
}
