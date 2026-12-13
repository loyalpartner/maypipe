//! Sends files to and from the remote side: by copy and paste, or by dragging them in from Finder.
//!
//! The clipboard holds file paths, which do not exist on another machine, so the files are sent
//! first and the program gets the new paths. On Cmd+V the files are sent before the key reaches the
//! program, because programs usually wait only a second or two for the clipboard. Files dragged in
//! are also sent before the program gets them, see [`super::drop`]. Files copied remotely are
//! fetched as soon as they are copied. Anything over [`Clipboard::auto_transfer_limit`] asks the
//! user first.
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
    i18n::{pick, tr},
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

/// Refuse anything larger, so as not to fill up the disk.
const MAX_SIZE: ByteSize = ByteSize(1_000_000_000);
/// Sent files stay on the remote side for at least a day, so within half a day they are certainly
/// still there and need not be sent again.
const REUSE: Duration = Duration::from_secs(12 * 3600);
/// After announcing the clipboard again, wait at most this long for the program to read it, then
/// leave it a little time to process.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
const READ_DELAY: Duration = Duration::from_millis(100);
const FOCUS_DELAY: Duration = Duration::from_millis(300);
/// While busy, look again after this long.
const RETRY: Duration = Duration::from_millis(500);

/// Messages from the background thread during a transfer.
#[derive(Debug)]
pub enum Message {
    /// How much has been sent
    Progress {
        id: u32,
        done: u64,
    },
    Uploaded {
        id: u32,
        result: Result<Vec<String>, String>,
    },
    /// The sizes of the remote files to fetch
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
    /// Only one batch is handled at a time
    current: Option<Job>,
    /// Waiting their turn
    queue: VecDeque<Request>,
    pub notices: Notices,
    /// Being dropped into a program, or dropped but possibly still to be read
    pub dropping: Option<Dropping>,
    /// A program has read the clipboard since it was announced and may remember the content
    pub was_read: bool,
    /// Offer these files to programs instead of the Mac clipboard's content: the user pasted and
    /// then copied something else
    pub offered: Option<Vec<String>>,
    /// Once the program has read the new content, paste in this window for the user
    pub paste_into: Option<u64>,
    /// Dragged out to the Mac
    pub outgoing: Vec<Outgoing>,
    /// The clipboard version for which we already explained how to paste
    hinted: Option<isize>,
}

impl Files {
    /// The same files are already being sent or queued for the same place
    fn is_waiting(&self, request: &Request) -> bool {
        let current = match &self.current {
            Some(Job { transfer: Transfer::Upload(current), .. }) => Some(current),
            _ => None,
        };
        current.into_iter().chain(&self.queue).any(|waiting| waiting == request)
    }
}

/// Files already on the remote side are reused when copied again.
struct Uploaded {
    at: SystemTime,
    local: Local,
    paths: Vec<String>,
}

/// What they looked like on the Mac before sending; changed files must be sent again.
#[derive(Debug, Clone, PartialEq)]
struct Local {
    files: Vec<PathBuf>,
    /// Size and modification time
    states: Vec<Option<(u64, SystemTime)>>,
}

impl Local {
    /// Files on the clipboard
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

/// Where the user wants to put these files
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

/// Who gets the files fetched from the remote side
#[derive(Debug, Clone, Copy)]
pub enum Destination {
    /// Copied by a remote program. No longer needed if the clipboard moves on to another version
    Clipboard(Version),
    /// Dragged out to the Mac; the value is the number of the [`Outgoing`]
    Drag(u32),
}

/// Where to put the files
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    /// Paste in this window, which requires it to have focus
    Paste(u64),
    /// Drop here. Needs no focus, so do it as soon as the files arrive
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

/// The batch of files being handled
struct Job {
    /// Also the number of its notice; it changes when sending starts
    id: u32,
    transfer: Transfer,
    total: ByteSize,
    stage: Stage,
}

enum Stage {
    /// Waiting for the user's approval
    Asking,
    Running {
        /// Large files also show progress on the Dock icon
        large: bool,
        done: u64,
        /// Set when the user cancels; the background thread stops when it sees it
        cancelled: Arc<AtomicBool>,
    },
}

impl Job {
    fn buttons(&self) -> Buttons<'static> {
        match self.stage {
            Stage::Asking if self.transfer.is_upload() => Buttons::Confirm(pick("Send Anyway", "仍要发送")),
            Stage::Asking => Buttons::Confirm(pick("Download", "下载")),
            Stage::Running { .. } => Buttons::Cancel,
        }
    }

    /// There is no progress before sending starts.
    fn percent(&self) -> Option<u64> {
        let Stage::Running { done, .. } = self.stage else { return None };
        Some((done * 100).checked_div(self.total.0).unwrap_or(100))
    }
}

impl App {
    /// Returns true if files are being pasted that are not on the remote side yet: the paste
    /// happens after sending, so do not pass the key to the program now.
    pub fn paste_files_first(&mut self) -> bool {
        if self.files.paste_into.is_some() {
            return true; // about to paste for the user
        }
        let Some(window) = self.key_window else { return false };
        if self.upload_is_needed() {
            self.send_files(Local::current(), Target::Paste(window));
            return true;
        }
        self.files.notices.close_ready();
        if self.files.offered.is_some() {
            self.announce_pasteboard(); // this paste is for what is on the Mac's clipboard
        }
        false
    }

    /// The user dropped files from Finder here.
    pub fn files_dropped(&mut self, files: Vec<PathBuf>, spot: Spot) {
        self.send_files(Local::new(files), Target::Drop(spot));
    }

    /// The user wants the files at `target`: put them there if already sent, otherwise send them
    /// first, or queue them while busy.
    fn send_files(&mut self, local: Local, target: Target) {
        self.files.notices.close_message();
        self.files.notices.window = Some(target.window());
        let request = Request { local, target };
        if self.uploaded(&request.local).is_none() && self.files.current.is_some() {
            // An impatient second Cmd+V must not paste twice.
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

    /// The files are on the remote side. Put them in place if possible, otherwise leave a button.
    fn deliver(&mut self, paths: Vec<String>, request: &Request) {
        let (name, target) = (name_of(&request.local.files), request.target);
        if self.win(target.window()).is_none() {
            self.tell(&tr!("{name} sent, but the window has closed", "{name}已传好，但窗口已经关了"));
        } else if self.can_put(target) {
            self.put(paths, target);
        } else {
            self.offer_files(&tr!("{name} sent", "{name}已传好"), paths, target);
        }
    }

    /// Pasting needs the window to have focus. Do not move the focus for this, as it would
    /// interrupt the user.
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

    /// This batch is done; go on with the next.
    fn next_job(&mut self) {
        // wait until the previous batch has been pasted, or this one would replace it on the
        // clipboard
        while self.files.current.is_none() && self.files.paste_into.is_none() {
            let Some(request) = self.files.queue.pop_front() else { return };
            self.upload_or_deliver(request);
        }
    }

    /// Pasting from a context menu does not send files even though the program reads the clipboard,
    /// so explain this in advance.
    pub fn hint_how_to_paste(&mut self) {
        let version = clipboard::pasteboard_change_count();
        if self.files.hinted != Some(version) && self.files.current.is_none() && self.upload_is_needed() {
            self.files.hinted = Some(version);
            self.tell(pick("To paste files, press Cmd+V", "要粘贴文件，请按 Cmd+V"));
        }
    }

    /// Paths of files already on the remote side. A program reading the clipboard never triggers
    /// sending: some read it automatically whenever it changes, without the user pasting.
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
            return self.tell(pick("Cannot read the copied files", "读不到复制的文件"));
        }
        let mut total = 0;
        for path in &request.local.files {
            match path.metadata() {
                Ok(meta) if meta.is_file() => total += meta.len(),
                Ok(_) => {
                    return self.tell(pick(
                        "Folders cannot be sent yet; compress them first",
                        "还不能发送文件夹，可以先压缩",
                    ));
                }
                Err(err) => {
                    return self.tell(&tr!(
                        "Failed to read {}: {err}",
                        "读取 {} 失败: {err}",
                        path.display()
                    ));
                }
            }
        }
        self.ask_or_start(Transfer::Upload(request), ByteSize(total));
    }

    fn ask_or_start(&mut self, transfer: Transfer, total: ByteSize) {
        if total > MAX_SIZE {
            self.tell(&tr!(
                "{} is {total}, over the limit of {MAX_SIZE}, and cannot be sent",
                "{}有 {total}，超过 {MAX_SIZE}，不能传",
                transfer.name()
            ));
            self.give_up(&transfer);
            return;
        }
        let large = total > self.config.clipboard.auto_transfer_limit;
        // Do not ask for files dragged to Finder: letting go means yes, and the user is looking at
        // Finder and would not see a notice here.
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
            // Report only once per additional percent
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

    /// Fetches remote files, asking for their sizes first.
    pub fn fetch_remote_files(&mut self, paths: Vec<String>, to: Destination) {
        let Some(remote) = self.files.remote.clone() else { return };
        std::thread::spawn(move || {
            let result = remote.sizes(&paths).and_then(|sizes| {
                let files = paths.into_iter().zip(sizes);
                files
                    .map(|(path, size)| Some(RemoteFile { path, size: size? }))
                    .collect::<Option<_>>()
                    .ok_or_else(|| {
                        pick(
                            "folders are not supported yet; compress them first",
                            "还不能取文件夹，可以先压缩",
                        )
                        .into()
                    })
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
                    Err(err) => self.tell(&tr!(
                        "Failed to send {}: {err}",
                        "发送{}失败: {err}",
                        name_of(&request.local.files)
                    )),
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
                self.tell(&tr!("Cannot get the files: {err}", "取不到文件: {err}"));
                self.give_up(&Transfer::Download { files: Vec::new(), to });
            }
            Message::Downloaded { id, result, to } => {
                let Some(job) = self.finish_job(id) else { return };
                match (result, to) {
                    (Ok(_), _) if !self.is_wanted(to) => self.tell(pick(
                        "Files downloaded, but the clipboard has changed. Please copy them again",
                        "文件已取回，但剪贴板已经换了内容，请重新复制",
                    )),
                    (Ok(files), Destination::Clipboard(version)) => {
                        self.store_pasteboard(Content::Files(files), version);
                        self.tell_ready(&tr!(
                            "{} downloaded and ready to paste on the Mac",
                            "{}已取回，可以在 Mac 上粘贴了",
                            job.transfer.name()
                        ));
                    }
                    (Ok(files), Destination::Drag(id)) => self.dragged_files_fetched(id, Some(files)),
                    (Err(err), _) => {
                        self.tell(&tr!("Failed to download the files: {err}", "取回文件失败: {err}"));
                        self.give_up(&job.transfer);
                    }
                }
                self.next_job();
            }
        }
    }

    /// Pastes in a window for the user.
    fn paste_uploaded(&mut self, paths: Vec<String>, window: u64) {
        // Qt and Nemo remember what they read before (empty before the files were sent, outdated
        // after they changed) and only read again after a new announcement.
        let was_read = self.files.was_read;
        if self.uploaded_files() != Some(&paths) {
            self.announce_files(paths);
        } else if was_read || self.files.offered.is_some() {
            self.announce_pasteboard();
        }
        self.files.paste_into = Some(window);
        // Nemo only accepts a paste after reading the announced content; for programs that do not
        // read it, a short wait is enough.
        let wait = match self.key_window == Some(window) {
            _ if was_read => READ_TIMEOUT,
            true => Duration::ZERO,
            // the user just clicked the button and the window is not in front yet
            false => FOCUS_DELAY,
        };
        post_after(wait, Event::PasteUploaded);
    }

    /// A program is reading the file paths.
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
            self.offer_files(pick("Files sent", "文件已传好"), paths, Target::Paste(window));
        }
        self.next_job();
    }

    fn is_wanted(&self, to: Destination) -> bool {
        match to {
            Destination::Clipboard(version) => version == self.clipboard_version(),
            Destination::Drag(_) => true,
        }
    }

    /// The files will not be fetched; tell Finder if it is still waiting.
    fn give_up(&mut self, transfer: &Transfer) {
        if let Transfer::Download { to: Destination::Drag(id), .. } = transfer {
            self.dragged_files_fetched(*id, None);
        }
    }

    /// This batch is over. Returns `None` if it was cancelled.
    fn finish_job(&mut self, id: u32) -> Option<Job> {
        let job = self.files.current.take_if(|job| job.id == id)?;
        self.files.notices.close(id);
        self.set_dock_badge(None);
        Some(job)
    }

    /// Shows the batch being handled. Let the user finish reading any message first, unless this
    /// needs an answer.
    fn show_job(&mut self) {
        let Some(job) = &self.files.current else { return };
        if self.files.notices.has_message() {
            return;
        }
        let (id, text, buttons) = (job.id, self.job_text(job), job.buttons());
        self.show_notice(id, &text, buttons);
    }

    /// Besides progress, say what will happen once the files have arrived.
    fn job_text(&self, job: &Job) -> String {
        let (name, total) = (job.transfer.name(), job.total);
        let Some(percent) = job.percent() else {
            let limit = self.config.clipboard.auto_transfer_limit;
            let over = if limit.0 > 0 { tr!(", over {limit}", "，超过 {limit}") } else { String::new() };
            return tr!("{name}: {total}{over}", "{name}有 {total}{over}");
        };
        let (verb, then) = match &job.transfer {
            Transfer::Download { to: Destination::Clipboard(_), .. } => (
                pick("Downloading", "正在下载"),
                pick("then ready to paste on the Mac", "传好后才能在 Mac 上粘贴"),
            ),
            Transfer::Download { to: Destination::Drag(_), .. } => (
                pick("Downloading", "正在下载"),
                pick("then goes into the folder you chose", "传好后放进你选的文件夹"),
            ),
            Transfer::Upload(request) => match request.target {
                target if !self.can_put(target) => (
                    pick("Sending", "正在发送"),
                    pick("then leaves a “Paste” button", "传好后会留一个「粘贴」按钮"),
                ),
                Target::Paste(_) => (
                    pick("Sending", "正在发送"),
                    pick("then pastes here automatically", "传好后自动粘贴到这里"),
                ),
                Target::Drop(_) => (
                    pick("Sending", "正在发送"),
                    pick(
                        "then drops here automatically; feel free to do something else",
                        "传好后自动放进去，可以先做别的",
                    ),
                ),
            },
        };
        let queue = match self.files.queue.len() {
            0 => String::new(),
            waiting => tr!(" ({waiting} more queued)", "（后面还有 {waiting} 批）"),
        };
        tr!("{verb} {name} {percent}%, {then}{queue}", "{verb}{name} {percent}%，{then}{queue}")
    }

    /// Whether files can be pasted automatically depends on the focus, so update this when the
    /// focus changes too.
    pub fn update_progress(&self) {
        let Some(job) = &self.files.current else { return };
        self.files.notices.set_text(job.id, &self.job_text(job));
        // The window may be covered, so show this on the Dock icon as well. Small files are over in
        // a flash and are not shown.
        if let (Stage::Running { large: true, .. }, Some(percent)) = (&job.stage, job.percent()) {
            self.set_dock_badge(Some(&format!("{percent}%")));
        }
    }

    /// The user clicked a button on the notice, or it timed out.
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
                self.tell(pick("Cancelled", "已取消"));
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

    /// The name shown to the user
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
        [name] => tr!("“{}”", "「{}」", name.to_string_lossy()),
        names => tr!("{} files", " {} 个文件", names.len()),
    }
}

fn send(message: Message) {
    DispatchQueue::main().exec_async(move || ui::post(Event::Files(message)));
}
