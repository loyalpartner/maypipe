//! 和远端互传文件：复制粘贴，或者从访达拖进来。
//!
//! 剪贴板里是文件的路径，换一台机器就不存在，所以要先把文件传过去，再给程序新的路径。
//! 按下 Cmd+V 时先传完，再把按键交给程序：程序读剪贴板时往往只等一两秒。
//! 拖进来的也是先传完再交给程序，见 [`super::drop`]。从远端复制的，在复制时就传过来。
//! 超过 [`Clipboard::auto_transfer_limit`] 的先问用户。
//!
//! [`Clipboard::auto_transfer_limit`]: crate::config::Clipboard

use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};

use dispatch2::DispatchQueue;

use crate::{
    config::ByteSize,
    input::{
        clipboard::{self, Content, Version},
        drop::{Dropping, Spot},
        notices::{post_after, Notices, ASKING},
    },
    mac::{
        drag_out::Outgoing,
        notice::Buttons,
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
const FOCUS_DELAY: Duration = Duration::from_millis(300);
/// 正忙的时候，隔这么久再看一次。
const RETRY: Duration = Duration::from_millis(500);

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
    /// 要取的远端文件都有多大
    Offered {
        result: Result<Vec<RemoteFile>, String>,
        to: Destination,
    },
    Downloaded {
        id: u32,
        result: Result<Vec<PathBuf>, String>,
        to: Destination,
    },
}

#[derive(Default)]
pub struct Files {
    pub remote: Option<Remote>,
    uploaded: Vec<Uploaded>,
    /// 一次只处理一批
    current: Option<Job>,
    /// 排在后面的
    queue: VecDeque<Request>,
    pub notices: Notices,
    /// 正在往程序里放，或者放完了程序还可能来读
    pub dropping: Option<Dropping>,
    /// 这次通告之后程序来读过，可能记住了读到的内容
    pub was_read: bool,
    /// 暂时让程序读到这些文件，而不是 Mac 剪贴板里的：用户按过粘贴之后又复制了别的
    pub offered: Option<Vec<String>>,
    /// 等程序读到新内容后，替用户在这个窗口里粘贴
    pub paste_into: Option<u64>,
    /// 拖到 Mac 上的
    pub outgoing: Vec<Outgoing>,
    /// 对剪贴板的这个版本提示过怎么粘贴
    hinted: Option<isize>,
}

impl Files {
    /// 同样的文件正在传或者在排队，要放到同一个地方
    fn is_waiting(&self, request: &Request) -> bool {
        let current = match &self.current {
            Some(Job { transfer: Transfer::Upload(current), .. }) => Some(current),
            _ => None,
        };
        current.into_iter().chain(&self.queue).any(|waiting| waiting == request)
    }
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
        Self::new(clipboard::pasteboard_files())
    }

    fn new(files: Vec<PathBuf>) -> Self {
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

/// 用户要把这些文件放到哪里
#[derive(Clone, PartialEq)]
struct Request {
    local: Local,
    target: Target,
}

#[derive(Clone)]
enum Transfer {
    Upload(Request),
    Download { files: Vec<RemoteFile>, to: Destination },
}

/// 从远端取来的文件给谁
#[derive(Debug, Clone, Copy)]
pub enum Destination {
    /// 远端程序复制的。剪贴板换到别的版本就不用取了
    Clipboard(Version),
    /// 拖到 Mac 上的，值是 [`Outgoing`] 的编号
    Drag(u32),
}

/// 文件要放到哪里
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    /// 在这个窗口里粘贴，它有焦点时才行
    Paste(u64),
    /// 拖到这里放下。不需要焦点，传好就放
    Drop(Spot),
}

impl Target {
    pub fn window(self) -> u64 {
        match self {
            Self::Paste(window) => window,
            Self::Drop(spot) => spot.win,
        }
    }
}

/// 正在处理的一批文件
struct Job {
    /// 也是它的提示的编号，开始传时会换
    id: u32,
    transfer: Transfer,
    total: ByteSize,
    stage: Stage,
}

enum Stage {
    /// 等用户确认
    Asking,
    Running {
        /// 大文件在 Dock 图标上也显示进度
        large: bool,
        done: u64,
        /// 用户取消了，后台线程看到就停下
        cancelled: Arc<AtomicBool>,
    },
}

impl Job {
    fn buttons(&self) -> Buttons<'static> {
        match self.stage {
            Stage::Asking if self.transfer.is_upload() => Buttons::Confirm("仍要发送"),
            Stage::Asking => Buttons::Confirm("下载"),
            Stage::Running { .. } => Buttons::Cancel,
        }
    }

    /// 还没开始传的没有进度。
    fn percent(&self) -> Option<u64> {
        let Stage::Running { done, .. } = self.stage else { return None };
        Some((done * 100).checked_div(self.total.0).unwrap_or(100))
    }
}

impl App {
    /// 要粘贴的是文件、还没传到远端时，返回 true，表示传完再粘贴，现在不要把按键交给程序。
    pub fn paste_files_first(&mut self) -> bool {
        if self.files.paste_into.is_some() {
            return true; // 马上就要替用户粘贴了
        }
        let Some(window) = self.key_window else { return false };
        if self.upload_is_needed() {
            self.send_files(Local::current(), Target::Paste(window));
            return true;
        }
        self.files.notices.close_ready();
        if self.files.offered.is_some() {
            self.announce_pasteboard(); // 这次要粘贴的是 Mac 剪贴板里的
        }
        false
    }

    /// 用户从访达拖来文件，在这里松手了。
    pub fn files_dropped(&mut self, files: Vec<PathBuf>, spot: Spot) {
        self.send_files(Local::new(files), Target::Drop(spot));
    }

    /// 用户要把文件放到 `target`：传过的直接放，没传的先传，正忙就排队。
    fn send_files(&mut self, local: Local, target: Target) {
        self.files.notices.close_message();
        self.files.notices.window = Some(target.window());
        let request = Request { local, target };
        if self.uploaded(&request.local).is_none() && self.files.current.is_some() {
            // 等得不耐烦又按一次 Cmd+V 的，不用粘贴两遍。
            let repeated = matches!(target, Target::Paste(_)) && self.files.is_waiting(&request);
            if !repeated {
                self.files.queue.push_back(request);
            }
            self.show_job();
            return self.update_progress();
        }
        self.upload_or_deliver(request);
    }

    fn upload_or_deliver(&mut self, request: Request) {
        match self.uploaded(&request.local).map(<[_]>::to_vec) {
            Some(paths) => self.deliver(paths, &request),
            None => self.upload(request),
        }
    }

    /// 文件已经在远端了。能直接放就放，不能就留一个按钮。
    fn deliver(&mut self, paths: Vec<String>, request: &Request) {
        let (name, target) = (name_of(&request.local.files), request.target);
        if self.win(target.window()).is_none() {
            self.tell(&format!("{name}已传好，但窗口已经关了"));
        } else if self.can_put(target) {
            self.put(paths, target);
        } else {
            self.offer_files(&format!("{name}已传好"), paths, target);
        }
    }

    /// 粘贴要窗口有焦点，不会为此把焦点切过去，那会打断用户。
    fn can_put(&self, target: Target) -> bool {
        match target {
            Target::Paste(window) => self.key_window == Some(window),
            Target::Drop(_) => true,
        }
    }

    fn put(&mut self, paths: Vec<String>, target: Target) {
        match target {
            Target::Paste(window) => self.paste_uploaded(paths, window),
            Target::Drop(spot) => self.drop_into_app(paths, spot),
        }
    }

    /// 手上这批处理完了，接着做下一批。
    fn next_job(&mut self) {
        // 等上一批粘贴完，不然剪贴板会被这一批换掉
        while self.files.current.is_none() && self.files.paste_into.is_none() {
            let Some(request) = self.files.queue.pop_front() else { return };
            self.upload_or_deliver(request);
        }
    }

    /// 用右键菜单粘贴时，程序来读也不会传，所以先说明。
    pub fn hint_how_to_paste(&mut self) {
        let version = clipboard::pasteboard_change_count();
        if self.files.hinted != Some(version) && self.files.current.is_none() && self.upload_is_needed() {
            self.files.hinted = Some(version);
            self.tell("要粘贴文件，请按 Cmd+V");
        }
    }

    /// 已经传到远端的文件的路径。没传的不会因为程序来读就传：有的程序在剪贴板变化时就自动读，不是用户要粘贴。
    pub fn uploaded_files(&self) -> Option<&[String]> {
        if self.files.uploaded.is_empty() {
            return None;
        }
        self.uploaded(&Local::current())
    }

    fn uploaded(&self, local: &Local) -> Option<&[String]> {
        let uploaded = self.files.uploaded.iter().find(|old| old.local == *local && old.is_kept())?;
        Some(&uploaded.paths)
    }

    fn upload_is_needed(&self) -> bool {
        self.files.remote.is_some()
            && !self.pasteboard_is_ours()
            && clipboard::pasteboard_has_files()
            && self.uploaded_files().is_none()
    }

    fn upload(&mut self, request: Request) {
        if request.local.files.is_empty() {
            return self.tell("读不到复制的文件");
        }
        let mut total = 0;
        for path in &request.local.files {
            match path.metadata() {
                Ok(meta) if meta.is_file() => total += meta.len(),
                Ok(_) => {
                    return self.tell("还不能发送文件夹，可以先压缩");
                }
                Err(err) => {
                    return self.tell(&format!("读取 {} 失败: {err}", path.display()));
                }
            }
        }
        self.ask_or_start(Transfer::Upload(request), ByteSize(total));
    }

    fn ask_or_start(&mut self, transfer: Transfer, total: ByteSize) {
        if total > MAX_SIZE {
            self.tell(&format!("{}有 {total}，超过 {MAX_SIZE}，不能传", transfer.name()));
            self.give_up(&transfer);
            return;
        }
        let large = total > self.config.clipboard.auto_transfer_limit;
        // 拖到访达的不问：松手就是要，而且用户正看着访达，看不到这里的提示。
        let dragged = matches!(transfer, Transfer::Download { to: Destination::Drag(_), .. });
        if !large || dragged {
            self.start(transfer, total, large);
        } else {
            let id = self.files.notices.next_id();
            self.files.current = Some(Job { id, transfer, total, stage: Stage::Asking });
            self.files.notices.close_message();
            self.show_job();
            post_after(ASKING, Event::NoticeAnswered { id, confirmed: false });
        }
    }

    fn start(&mut self, transfer: Transfer, total: ByteSize, large: bool) {
        let Some(remote) = self.files.remote.clone() else { return };
        let keep_days = self.config.clipboard.keep_days;
        let id = self.files.notices.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stage = Stage::Running { large, done: 0, cancelled: cancelled.clone() };
        self.files.current = Some(Job { id, transfer: transfer.clone(), total, stage });
        self.show_job();

        let mut reported = 0;
        let progress = move |done: u64| {
            if cancelled.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            // 每多百分之一才报一次
            if (done - reported) * 100 >= total.0 {
                reported = done;
                send(Message::Progress { id, done });
            }
            Ok(())
        };
        std::thread::spawn(move || {
            send(match transfer {
                Transfer::Upload(Request { local, .. }) => {
                    Message::Uploaded { id, result: remote.upload(&local.files, keep_days, progress) }
                }
                Transfer::Download { files, to } => {
                    Message::Downloaded { id, result: remote.download(&files, keep_days, progress), to }
                }
            })
        });
    }

    /// 把远端的文件取过来。先问清楚大小。
    pub fn fetch_remote_files(&mut self, paths: Vec<String>, to: Destination) {
        let Some(remote) = self.files.remote.clone() else { return };
        std::thread::spawn(move || {
            let result = remote.sizes(&paths).and_then(|sizes| {
                let files = paths.into_iter().zip(sizes);
                files
                    .map(|(path, size)| Some(RemoteFile { path, size: size? }))
                    .collect::<Option<_>>()
                    .ok_or_else(|| "还不能取文件夹，可以先压缩".into())
            });
            send(Message::Offered { result, to });
        });
    }

    pub fn handle_files(&mut self, message: Message) {
        match message {
            Message::Progress { id, done: now } => {
                if let Some(Job { id: current, stage: Stage::Running { done, .. }, .. }) =
                    &mut self.files.current
                {
                    if *current == id {
                        *done = now;
                        self.update_progress();
                    }
                }
            }
            Message::Uploaded { id, result } => {
                let Some(job) = self.finish_job(id) else { return };
                let Transfer::Upload(request) = job.transfer else { return };
                match result {
                    Ok(paths) => {
                        let local = request.local.clone();
                        self.files.uploaded.retain(|old| old.is_kept() && old.local.files != local.files);
                        let uploaded = Uploaded { at: SystemTime::now(), local, paths: paths.clone() };
                        self.files.uploaded.push(uploaded);
                        self.deliver(paths, &request);
                    }
                    Err(err) => self.tell(&format!("发送{}失败: {err}", name_of(&request.local.files))),
                }
                self.next_job();
            }
            Message::Offered { to, .. } if !self.is_wanted(to) => {}
            Message::Offered { .. } if self.files.current.is_some() => {
                post_after(RETRY, Event::Files(message))
            }
            Message::Offered { result: Ok(files), to } => {
                let total = files.iter().fold(0, |total: u64, file| total.saturating_add(file.size));
                self.ask_or_start(Transfer::Download { files, to }, ByteSize(total));
            }
            Message::Offered { result: Err(err), to } => {
                self.tell(&format!("取不到文件: {err}"));
                self.give_up(&Transfer::Download { files: Vec::new(), to });
            }
            Message::Downloaded { id, result, to } => {
                let Some(job) = self.finish_job(id) else { return };
                match (result, to) {
                    (Ok(_), _) if !self.is_wanted(to) => {
                        self.tell("文件已取回，但剪贴板已经换了内容，请重新复制")
                    }
                    (Ok(files), Destination::Clipboard(version)) => {
                        self.store_pasteboard(Content::Files(files), version);
                        self.tell_ready(&format!("{}已取回，可以在 Mac 上粘贴了", job.transfer.name()));
                    }
                    (Ok(files), Destination::Drag(id)) => self.dragged_files_fetched(id, Some(files)),
                    (Err(err), _) => {
                        self.tell(&format!("取回文件失败: {err}"));
                        self.give_up(&job.transfer);
                    }
                }
                self.next_job();
            }
        }
    }

    /// 替用户在窗口里粘贴。
    fn paste_uploaded(&mut self, paths: Vec<String>, window: u64) {
        // Qt 和 Nemo 会记住读到过的内容（没传好时是空的，文件改过时是旧的），重新通告才会再来读。
        let was_read = self.files.was_read;
        if self.uploaded_files() != Some(&paths) {
            self.announce_files(paths);
        } else if was_read || self.files.offered.is_some() {
            self.announce_pasteboard();
        }
        self.files.paste_into = Some(window);
        // Nemo 收到通告后要先读过，才接受粘贴；不来读的程序等一会儿就行。
        let wait = match self.key_window == Some(window) {
            _ if was_read => READ_TIMEOUT,
            true => Duration::ZERO,
            false => FOCUS_DELAY, // 用户刚点了按钮，窗口还没到前面
        };
        post_after(wait, Event::PasteUploaded);
    }

    /// 程序来读文件的路径。
    pub fn read_uploaded_files(&mut self) -> Option<Vec<String>> {
        self.files.was_read = true;
        let paths = self.files.offered.clone().or_else(|| Some(self.uploaded_files()?.to_vec()));
        if paths.is_some() && self.files.paste_into.is_some() {
            post_after(READ_DELAY, Event::PasteUploaded);
        }
        paths
    }

    pub fn paste_into_window(&mut self) {
        let Some(window) = self.files.paste_into.take() else { return };
        if self.key_window == Some(window) && !self.disconnected {
            self.send_shortcut('v');
        } else if let Some(paths) =
            self.files.offered.clone().or_else(|| Some(self.uploaded_files()?.to_vec()))
        {
            self.offer_files("文件已传好", paths, Target::Paste(window));
        }
        self.next_job();
    }

    fn is_wanted(&self, to: Destination) -> bool {
        match to {
            Destination::Clipboard(version) => version == self.clipboard_version(),
            Destination::Drag(_) => true,
        }
    }

    /// 不取了，访达还在等的话要告诉它。
    fn give_up(&mut self, transfer: &Transfer) {
        if let Transfer::Download { to: Destination::Drag(id), .. } = transfer {
            self.dragged_files_fetched(*id, None);
        }
    }

    /// 这一批结束了。已经取消的返回 `None`。
    fn finish_job(&mut self, id: u32) -> Option<Job> {
        let job = self.files.current.take_if(|job| job.id == id)?;
        self.files.notices.close(id);
        self.set_dock_badge(None);
        Some(job)
    }

    /// 显示正在处理的这一批。有消息时先让用户看完，但要他确认的不等。
    fn show_job(&mut self) {
        let Some(job) = &self.files.current else { return };
        if self.files.notices.has_message() {
            return;
        }
        let (id, text, buttons) = (job.id, self.job_text(job), job.buttons());
        self.show_notice(id, &text, buttons);
    }

    /// 除了进度，还要说清传好之后会怎样。
    fn job_text(&self, job: &Job) -> String {
        let (name, total) = (job.transfer.name(), job.total);
        let Some(percent) = job.percent() else {
            let limit = self.config.clipboard.auto_transfer_limit;
            let over = if limit.0 > 0 { format!("，超过 {limit}") } else { String::new() };
            return format!("{name}有 {total}{over}");
        };
        let (verb, then) = match &job.transfer {
            Transfer::Download { to: Destination::Clipboard(_), .. } => ("下载", "才能在 Mac 上粘贴"),
            Transfer::Download { to: Destination::Drag(_), .. } => ("下载", "放进你选的文件夹"),
            Transfer::Upload(request) => match request.target {
                target if !self.can_put(target) => ("发送", "会留一个「粘贴」按钮"),
                Target::Paste(_) => ("发送", "自动粘贴到这里"),
                Target::Drop(_) => ("发送", "自动放进去，可以先做别的"),
            },
        };
        let queue = match self.files.queue.len() {
            0 => String::new(),
            waiting => format!("（后面还有 {waiting} 批）"),
        };
        format!("正在{verb}{name} {percent}%，传好后{then}{queue}")
    }

    /// 传好后能不能自动粘贴，要看焦点在哪里，所以焦点变了也要更新。
    pub fn update_progress(&self) {
        let Some(job) = &self.files.current else { return };
        self.files.notices.set_text(job.id, &self.job_text(job));
        // 窗口可能被挡住，所以 Dock 图标上也显示。小文件一闪而过，就不显示了。
        if let (Stage::Running { large: true, .. }, Some(percent)) = (&job.stage, job.percent()) {
            self.set_dock_badge(Some(&format!("{percent}%")));
        }
    }

    /// 用户点了提示上的按钮，或者提示到时间了。
    pub fn notice_answered(&mut self, id: u32, confirmed: bool) {
        let Some(job) = self.finish_job(id) else {
            if let Some((paths, target)) = self.files.notices.take_offer(id).filter(|_| confirmed) {
                if let Some(native) = self.win(target.window()).and_then(|win| win.native.as_ref()) {
                    ui::bring_to_front(&native.view);
                }
                self.put(paths, target);
            }
            self.files.notices.close(id);
            if !self.files.notices.has_message() {
                self.show_job();
            }
            return;
        };
        match job.stage {
            Stage::Asking if confirmed => return self.start(job.transfer, job.total, true),
            Stage::Asking => {}
            Stage::Running { cancelled, .. } => {
                cancelled.store(true, Ordering::Relaxed);
                self.tell("已取消");
                self.give_up(&job.transfer);
            }
        }
        self.next_job();
    }
}

impl Transfer {
    fn is_upload(&self) -> bool {
        matches!(self, Self::Upload(_))
    }

    /// 给用户看的名称
    fn name(&self) -> String {
        match self {
            Self::Upload(request) => name_of(&request.local.files),
            Self::Download { files, .. } => name_of(files.iter().map(|file| &file.path)),
        }
    }
}

fn name_of(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> String {
    let names: Vec<_> =
        paths.into_iter().map(|path| path.as_ref().file_name().unwrap_or_default().to_owned()).collect();
    match &names[..] {
        [name] => format!("「{}」", name.to_string_lossy()),
        names => format!(" {} 个文件", names.len()),
    }
}

fn send(message: Message) {
    DispatchQueue::main().exec_async(move || ui::post(Event::Files(message)));
}
