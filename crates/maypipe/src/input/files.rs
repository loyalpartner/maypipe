//! 复制粘贴文件。
//!
//! 剪贴板里是文件的路径，换一台机器就不存在，所以要先把文件传过去，再给程序新的路径。
//! 按下 Cmd+V 时先传完，再把按键交给程序：程序读剪贴板时往往只等一两秒。
//! 从远端复制的，在复制时就传过来。超过 [`Clipboard::auto_transfer_limit`] 的先问用户。
//!
//! [`Clipboard::auto_transfer_limit`]: crate::config::Clipboard

use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};

use dispatch2::{DispatchQueue, DispatchTime};
use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
use objc2_foundation::NSString;

use crate::{
    config::ByteSize,
    input::clipboard::{self, Content, Version},
    mac::{
        notice::{Buttons, Notice},
        ui::{self, Event},
    },
    remote::files::{Remote, RemoteFile},
    wayland::state::App,
};

/// 再大就不传，免得占满磁盘。
const MAX_SIZE: ByteSize = ByteSize(1_000_000_000);
/// 传过的文件在远端至少保留一天，半天之内一定还在，不用重新传。
const REUSE: Duration = Duration::from_secs(12 * 3600);
/// 重新通告剪贴板后，最多等这么久让程序来读；读到后再留一点时间给它处理。
const READ_TIMEOUT: Duration = Duration::from_secs(1);
const READ_DELAY: Duration = Duration::from_millis(100);
/// 等用户操作的提示留久一点。
const ASKING: Duration = Duration::from_secs(15);
const TELLING: Duration = Duration::from_secs(5);

/// 传的时候剪贴板又换了内容
const REPLACED: &str = "文件已传好，但剪贴板已经换了内容，没有粘贴，请重新复制";

/// 传文件时后台线程发回来的消息。
#[derive(Debug)]
pub enum Message {
    /// 已经传了多少
    Progress {
        id: u32,
        done: u64,
    },
    Uploaded {
        id: u32,
        result: Result<Vec<String>, String>,
    },
    /// 远端程序复制了这些文件
    Offered {
        result: Result<Vec<RemoteFile>, String>,
        version: Version,
    },
    Downloaded {
        id: u32,
        result: Result<Vec<PathBuf>, String>,
        version: Version,
    },
}

#[derive(Default)]
pub struct Files {
    pub remote: Option<Remote>,
    uploaded: Vec<Uploaded>,
    /// 在等用户点确认
    asking: Option<(Transfer, u64)>,
    running: Option<Running>,
    notice: Option<Notice>,
    last_id: u32,
    /// 这条提示在说文件可以粘贴了，要等用户看到
    ready: Option<u32>,
    /// 用户上次粘贴文件的窗口
    window: Option<u64>,
    /// 这次通告之后程序来读过，可能记住了读到的内容
    pub was_read: bool,
    /// 等程序读到新内容后，替用户在这个窗口里粘贴
    paste_into: Option<u64>,
    /// 对剪贴板的这个版本提示过怎么粘贴
    hinted: Option<isize>,
}

/// 已经传到远端的，再次复制时直接用。
struct Uploaded {
    at: SystemTime,
    local: Local,
    paths: Vec<String>,
}

/// 传之前 Mac 上的样子，文件改过就要重新传。
#[derive(Debug, Clone, PartialEq)]
struct Local {
    files: Vec<PathBuf>,
    /// 大小和修改时间
    states: Vec<Option<(u64, SystemTime)>>,
}

impl Local {
    /// 剪贴板里的文件
    fn current() -> Self {
        let files = clipboard::pasteboard_files();
        let state = |path: &PathBuf| {
            let meta = path.metadata().ok()?;
            Some((meta.len(), meta.modified().ok()?))
        };
        let states = files.iter().map(state).collect();
        Self { files, states }
    }
}

impl Uploaded {
    fn is_kept(&self) -> bool {
        self.at.elapsed().is_ok_and(|age| age < REUSE)
    }
}

#[derive(Clone)]
enum Transfer {
    Upload { local: Local, paste: Paste },
    Download { files: Vec<RemoteFile>, version: Version },
}

/// 传完之后怎么粘贴
#[derive(Debug, Clone, Copy, PartialEq)]
enum Paste {
    /// 替用户在这个窗口里按下
    Into(u64),
    /// 等用户再粘贴一次
    Again,
}

struct Running {
    id: u32,
    transfer: Transfer,
    /// 传之前问过用户
    asked: bool,
    done: u64,
    total: u64,
    /// 用户取消了，后台线程看到就停下
    cancelled: Arc<AtomicBool>,
}

impl Running {
    fn percent(&self) -> u64 {
        (self.done * 100).checked_div(self.total).unwrap_or(100)
    }

    /// 除了进度，还要说清传好之后会怎样。
    fn text(&self) -> String {
        let percent = self.percent();
        let name = self.transfer.name();
        match &self.transfer {
            Transfer::Upload { paste: Paste::Into(_), .. } => {
                format!("正在发送{name} {percent}%，传好后自动粘贴到这里")
            }
            Transfer::Upload { paste: Paste::Again, .. } => {
                format!("正在发送{name} {percent}%，传好后需要再按一次 Cmd+V")
            }
            Transfer::Download { .. } => format!("正在下载{name} {percent}%，传好后才能在 Mac 上粘贴"),
        }
    }

    fn set_paste(&mut self, new: Paste) {
        if let Transfer::Upload { paste, .. } = &mut self.transfer {
            *paste = new;
        }
    }
}

impl App {
    /// 要粘贴的是文件、还没传到远端时，返回 true，表示传完再粘贴，现在不要把按键交给程序。
    pub fn paste_files_first(&mut self) -> bool {
        if self.files.paste_into.is_some() {
            return true; // 马上就要替用户粘贴了
        }
        let Some(window) = self.key_window else { return false };
        self.files.window = Some(window);
        if self.start_upload(Paste::Into(window)) {
            return true;
        }
        let Files { notice, ready, .. } = &mut self.files;
        notice.take_if(|notice| Some(notice.id) == ready.take()); // 用户已经在粘贴了
        false
    }

    /// 用右键菜单粘贴时，程序来读也不会传，所以先说明。
    pub fn hint_how_to_paste(&mut self) {
        let version = clipboard::pasteboard_change_count();
        if self.files.hinted != Some(version) && self.files.running.is_none() && self.upload_is_needed() {
            self.files.hinted = Some(version);
            self.tell("要粘贴文件，请按 Cmd+V");
        }
    }

    /// 已经传到远端的文件的路径。没传的不会因为程序来读就传：有的程序在剪贴板变化时就自动读，不是用户要粘贴。
    pub fn uploaded_files(&self) -> Option<&[String]> {
        if self.files.uploaded.is_empty() {
            return None;
        }
        let local = Local::current();
        let uploaded =
            self.files.uploaded.iter().find(|uploaded| uploaded.local == local && uploaded.is_kept())?;
        Some(&uploaded.paths)
    }

    fn upload_is_needed(&self) -> bool {
        self.files.remote.is_some()
            && !self.pasteboard_is_ours()
            && clipboard::pasteboard_has_files()
            && self.uploaded_files().is_none()
    }

    fn start_upload(&mut self, paste: Paste) -> bool {
        if !self.upload_is_needed() {
            return false;
        }
        if let Some(running) = &mut self.files.running {
            running.set_paste(paste); // 又按了一次，就是还想贴在这里
            self.show_progress();
            return true;
        }
        let local = Local::current();
        if local.files.is_empty() {
            return false;
        }
        let mut total = 0;
        for path in &local.files {
            match path.metadata() {
                Ok(meta) if meta.is_file() => total += meta.len(),
                Ok(_) => {
                    self.tell("还不能发送文件夹，可以先压缩再复制");
                    return true;
                }
                Err(err) => {
                    self.tell(&format!("读取 {} 失败: {err}", path.display()));
                    return true;
                }
            }
        }
        self.ask_or_start(Transfer::Upload { local, paste }, total);
        true
    }

    fn ask_or_start(&mut self, transfer: Transfer, total: u64) {
        let total = ByteSize(total);
        let limit = self.config.clipboard.auto_transfer_limit;
        let name = transfer.name();
        if total > MAX_SIZE {
            self.tell(&format!("{name}有 {total}，超过 {MAX_SIZE}，不能传"));
        } else if total <= limit {
            self.start(transfer, total.0, false);
        } else {
            let confirm = if transfer.is_upload() { "仍要发送" } else { "下载" };
            let over = if limit.0 > 0 { format!("，超过 {limit}") } else { String::new() };
            self.notify(&format!("{name}有 {total}{over}"), Buttons::Confirm(confirm), Some(ASKING));
            self.files.asking = Some((transfer, total.0));
        }
    }

    /// 大文件传的时候用户又打字或点击了，传完就不能再替用户粘贴，免得贴错地方。小文件很快，不用管。
    pub fn user_went_on(&mut self) {
        if self.files.running.as_ref().is_some_and(|running| running.asked) {
            self.paste_later();
        }
    }

    /// 用户离开了窗口，回来时也不再替他粘贴，提示里已经这么说了。
    pub fn paste_later(&mut self) {
        if let Some(running) = &mut self.files.running {
            running.set_paste(Paste::Again);
            self.show_progress();
        }
    }

    /// 用户回到了窗口，「可以粘贴了」的提示再留一会儿。
    pub fn user_is_back(&mut self) {
        if let Some(id) = self.files.ready {
            post_after(ASKING, Event::NoticeAnswered { id, confirmed: false });
        }
    }

    fn start(&mut self, transfer: Transfer, total: u64, asked: bool) {
        let Some(remote) = self.files.remote.clone() else { return };
        let keep_days = self.config.clipboard.keep_days;
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut running = Running {
            id: 0,
            transfer: transfer.clone(),
            asked,
            done: 0,
            total,
            cancelled: cancelled.clone(),
        };
        if !matches!(transfer, Transfer::Upload { paste: Paste::Into(window), .. } if self.key_window == Some(window))
        {
            running.set_paste(Paste::Again);
        }
        let id = self.notify(&running.text(), Buttons::Cancel, None);
        self.files.running = Some(Running { id, ..running });

        let mut reported = 0;
        let progress = move |done: u64| {
            if cancelled.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            // 每多百分之一才报一次
            if (done - reported) * 100 >= total {
                reported = done;
                send(Message::Progress { id, done });
            }
            Ok(())
        };
        std::thread::spawn(move || {
            send(match transfer {
                Transfer::Upload { local, .. } => {
                    Message::Uploaded { id, result: remote.upload(&local.files, keep_days, progress) }
                }
                Transfer::Download { files, version } => {
                    Message::Downloaded { id, result: remote.download(&files, keep_days, progress), version }
                }
            })
        });
    }

    /// 远端程序复制了文件，问清楚大小。
    pub fn remote_files_copied(&mut self, paths: Vec<String>, version: Version) {
        let Some(remote) = self.files.remote.clone() else { return };
        std::thread::spawn(move || {
            let result = remote.sizes(&paths).and_then(|sizes| {
                let files = paths.into_iter().zip(sizes);
                files
                    .map(|(path, size)| Some(RemoteFile { path, size: size? }))
                    .collect::<Option<_>>()
                    .ok_or_else(|| "还不能复制文件夹，可以先压缩再复制".into())
            });
            send(Message::Offered { result, version });
        });
    }

    pub fn handle_files(&mut self, message: Message) {
        match message {
            Message::Progress { id, done } => {
                if let Some(running) = self.files.running.as_mut().filter(|running| running.id == id) {
                    running.done = done;
                    self.show_progress();
                }
            }
            Message::Uploaded { id, result } => {
                let Some(running) = self.finished(id) else { return };
                let name = running.transfer.name();
                let Transfer::Upload { local, paste } = running.transfer else { return };
                match result {
                    Ok(paths) => {
                        self.files.uploaded.retain(|old| old.is_kept() && old.local.files != local.files);
                        self.files.uploaded.push(Uploaded { at: SystemTime::now(), local, paths });
                        self.paste_uploaded(paste, &name, running.asked);
                    }
                    Err(err) => self.tell(&format!("发送文件失败: {err}")),
                }
            }
            Message::Offered { result, version } => {
                if version != self.clipboard_version() || self.files.running.is_some() {
                    return;
                }
                match result {
                    Ok(files) => {
                        let total = files.iter().fold(0, |total: u64, file| total.saturating_add(file.size));
                        self.ask_or_start(Transfer::Download { files, version }, total);
                    }
                    Err(err) => self.tell(&format!("取不到复制的文件: {err}")),
                }
            }
            Message::Downloaded { id, result, version } => {
                let Some(running) = self.finished(id) else { return };
                match result {
                    Ok(_) if version != self.clipboard_version() => self.tell(REPLACED),
                    Ok(files) => {
                        self.store_pasteboard(Content::Files(files), version);
                        self.notify_ready(&format!("{}已取回，可以在 Mac 上粘贴了", running.transfer.name()));
                    }
                    Err(err) => self.tell(&format!("取回文件失败: {err}")),
                }
            }
        }
    }

    fn paste_uploaded(&mut self, paste: Paste, name: &str, asked: bool) {
        if self.uploaded_files().is_none() {
            return self.tell(REPLACED);
        }
        // Qt 和 Nemo 会记住读到过的内容（没传好时是空的，文件改过时是旧的），重新通告才会再来读。
        let was_read = self.files.was_read;
        if was_read {
            self.announce_pasteboard();
        }
        match paste {
            Paste::Into(window) if self.key_window == Some(window) => {
                if asked {
                    self.tell(&format!("{name}已传好，正在粘贴"));
                }
                self.files.paste_into = Some(window);
                // Nemo 收到通告后要先读过，才接受粘贴；不来读的程序等一会儿就行。
                let wait = if was_read { READ_TIMEOUT } else { Duration::ZERO };
                post_after(wait, Event::PasteUploaded);
            }
            _ => self.notify_ready(&format!("{name}已传好，还没有粘贴，请在要粘贴的地方按 Cmd+V")),
        }
    }

    /// 程序来读文件的路径。
    pub fn read_uploaded_files(&mut self) -> Option<Vec<String>> {
        self.files.was_read = true;
        let paths = self.uploaded_files().map(<[_]>::to_vec);
        if paths.is_some() && self.files.paste_into.is_some() {
            post_after(READ_DELAY, Event::PasteUploaded);
        }
        paths
    }

    pub fn paste_into_window(&mut self) {
        let Some(window) = self.files.paste_into.take() else { return };
        if self.key_window == Some(window) && !self.disconnected {
            self.paste_shortcut();
        } else {
            self.notify_ready("文件已传好，还没有粘贴，请在要粘贴的地方按 Cmd+V");
        }
    }

    fn finished(&mut self, id: u32) -> Option<Running> {
        if self.files.notice.as_ref().is_some_and(|notice| notice.id == id) {
            self.files.notice = None;
        }
        let running = self.files.running.take_if(|running| running.id == id)?;
        self.set_dock_badge(None);
        Some(running)
    }

    fn show_progress(&self) {
        let Files { running: Some(running), notice: Some(notice), .. } = &self.files else { return };
        if running.id == notice.id {
            notice.set_text(&running.text());
        }
        // 窗口可能被挡住，所以 Dock 图标上也显示。小文件一闪而过，就不显示了。
        if running.asked {
            self.set_dock_badge(Some(&format!("{}%", running.percent())));
        }
    }

    fn set_dock_badge(&self, text: Option<&str>) {
        let tile = NSApplication::sharedApplication(self.mtm).dockTile();
        tile.setBadgeLabel(text.map(NSString::from_str).as_deref());
    }

    pub fn notice_answered(&mut self, id: u32, confirmed: bool) {
        if self.files.notice.as_ref().is_none_or(|notice| notice.id != id) {
            return;
        }
        if let Some(running) = self.finished(id) {
            running.cancelled.store(true, Ordering::Relaxed);
            return self.tell("已取消");
        }
        self.files.notice = None;
        if let Some((transfer, total)) = self.files.asking.take().filter(|_| confirmed) {
            self.start(transfer, total, true);
        }
    }

    /// 文件可以粘贴了。用户不在时让 Dock 图标跳一下，提示留到用户回来。
    fn notify_ready(&mut self, text: &str) {
        let here = self.key_window.is_some();
        let id = self.notify(text, Buttons::None, here.then_some(ASKING));
        self.files.ready = Some(id);
        if !here {
            NSApplication::sharedApplication(self.mtm)
                .requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
        }
    }

    fn tell(&mut self, text: &str) {
        self.notify(text, Buttons::None, Some(TELLING));
    }

    /// 同时只有一条提示，新的换掉旧的。
    fn notify(&mut self, text: &str, buttons: Buttons, lasts: Option<Duration>) -> u32 {
        self.files.last_id = self.files.last_id.wrapping_add(1);
        let id = self.files.last_id;
        self.files.asking = None;
        self.files.ready = None;
        let is_toplevel = |id| self.win(id).filter(|win| win.toplevel().is_some());
        let focused = self.key_window.and_then(is_toplevel);
        let window = focused.or_else(|| self.files.window.and_then(is_toplevel));
        let window = window.or_else(|| self.windows.iter().find(|win| win.toplevel().is_some()));
        let view = window.and_then(|win| win.native.as_ref()).map(|native| native.view.clone());
        self.files.notice = view.map(|view| Notice::new(self.mtm, &view, id, text, buttons));
        if let Some(lasts) = lasts {
            post_after(lasts, Event::NoticeAnswered { id, confirmed: false });
        }
        id
    }
}

impl Transfer {
    fn is_upload(&self) -> bool {
        matches!(self, Self::Upload { .. })
    }

    /// 给用户看的名称
    fn name(&self) -> String {
        let names: Vec<_> = match self {
            Self::Upload { local, .. } => local
                .files
                .iter()
                .map(|path| path.file_name().unwrap_or_default().to_string_lossy())
                .collect(),
            Self::Download { files, .. } => {
                files.iter().map(|file| file.path.rsplit('/').next().unwrap_or_default().into()).collect()
            }
        };
        match &names[..] {
            [name] => format!("「{name}」"),
            names => format!(" {} 个文件", names.len()),
        }
    }
}

fn post_after(wait: Duration, event: Event) {
    let when = DispatchTime::try_from(wait).unwrap_or(DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, move || ui::post(event));
}

fn send(message: Message) {
    DispatchQueue::main().exec_async(move || ui::post(Event::Files(message)));
}
