//! 双向文本剪贴板。

use std::{
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use dispatch2::DispatchQueue;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::{NSArray, NSString};
use smithay::{
    delegate_data_device,
    input::Seat,
    wayland::selection::{
        data_device::{
            request_data_device_client_selection, set_data_device_selection, ClientDndGrabHandler,
            DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
        },
        SelectionHandler, SelectionSource, SelectionTarget,
    },
};

use crate::{
    state::App,
    ui::{self, Event},
};

/// 按优先顺序排列。
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

impl App {
    pub fn offer_pasteboard(&mut self) {
        let count = pasteboard_change_count();
        if count == self.pasteboard_seen {
            return;
        }
        self.pasteboard_seen = count;
        if pasteboard_has_text() {
            let mimes = TEXT_MIMES.map(String::from).to_vec();
            set_data_device_selection(&self.dh, &self.seat, mimes, ());
        }
    }

    pub fn fetch_selection(&mut self, mime: String) {
        let mut fds = [0; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        for fd in fds {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        if let Err(err) = request_data_device_client_selection(&self.seat, mime, write) {
            tracing::debug!("读取远端剪贴板失败: {err}");
            return;
        }
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if File::from(read).read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                DispatchQueue::main().exec_async(move || ui::post(Event::SetPasteboard(text)));
            }
        });
    }

    pub fn store_pasteboard(&mut self, text: &str) {
        set_pasteboard_text(text);
        // 这次变化是我们自己写的，不用再通告回远端。
        self.pasteboard_seen = pasteboard_change_count();
    }
}

impl SelectionHandler for App {
    type SelectionUserData = ();

    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        let offered = source.map(|s| s.mime_types()).unwrap_or_default();
        if let Some(mime) = TEXT_MIMES.iter().find(|w| offered.iter().any(|o| o == *w)) {
            // 此刻 Smithay 还没登记新的 selection，排到这一轮之后再取。
            let mime = mime.to_string();
            DispatchQueue::main().exec_async(move || ui::post(Event::FetchSelection(mime)));
        }
    }

    fn send_selection(
        &mut self,
        _ty: SelectionTarget,
        _mime: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _data: &(),
    ) {
        if let Some(text) = pasteboard_text() {
            write_to_fd(fd, text);
        }
    }
}

impl DataDeviceHandler for App {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for App {}
impl ServerDndGrabHandler for App {}

delegate_data_device!(App);

/// 对端可能迟迟不读，放到单独线程写。
pub fn write_to_fd(fd: OwnedFd, text: String) {
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
    }
    std::thread::spawn(move || {
        let _ = File::from(fd).write_all(text.as_bytes());
    });
}

fn pasteboard_change_count() -> isize {
    NSPasteboard::generalPasteboard().changeCount()
}

/// 只看类型不读内容：读内容会触发系统的粘贴授权提示，留到远端真正粘贴时再读。
fn pasteboard_has_text() -> bool {
    let types = NSArray::from_slice(&[unsafe { NSPasteboardTypeString }]);
    NSPasteboard::generalPasteboard().availableTypeFromArray(&types).is_some()
}

fn pasteboard_text() -> Option<String> {
    NSPasteboard::generalPasteboard().stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())
}

fn set_pasteboard_text(text: &str) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    pb.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
}
