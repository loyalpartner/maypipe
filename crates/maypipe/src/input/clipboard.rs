//! 双向剪贴板，支持文本和图片。
//!
//! Mac 上的内容等远端真正粘贴时才读取和传输；远端的内容则在复制时就取回来。

use std::{
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use dispatch2::DispatchQueue;
use objc2::AnyThread;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardType, NSPasteboardTypePNG,
    NSPasteboardTypeString, NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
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
    mac::ui::{self, Event},
    wayland::state::App,
};

/// 按优先顺序排列。
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
const PNG_MIME: &str = "image/png";
/// PNG 不用转换，优先；其余是 Mac 也能解码的格式。
const IMAGE_MIMES: [&str; 5] = [PNG_MIME, "image/jpeg", "image/webp", "image/tiff", "image/bmp"];

/// 从远端取回的内容。
#[derive(Debug)]
pub enum Content {
    Text(String),
    Png(Vec<u8>),
}

impl Content {
    /// 转换图片可能较慢，在后台线程调用。
    fn decode(mime: &str, bytes: Vec<u8>) -> Option<Self> {
        if bytes.is_empty() {
            None
        } else if mime == PNG_MIME {
            Some(Self::Png(bytes))
        } else if IMAGE_MIMES.contains(&mime) {
            to_png(&bytes).map(Self::Png)
        } else {
            Some(Self::Text(String::from_utf8_lossy(&bytes).into_owned()))
        }
    }
}

/// 两边剪贴板的版本。取远端内容前后各看一次，变了说明取到的已经过时。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Version {
    /// 远端第几次复制
    remote: u32,
    mac: isize,
}

impl App {
    pub fn offer_pasteboard(&mut self) {
        let count = pasteboard_change_count();
        if count == self.pasteboard_seen {
            return;
        }
        let mut mimes = Vec::new();
        if pasteboard_has(&[unsafe { NSPasteboardTypeString }]) {
            mimes.extend(TEXT_MIMES.map(String::from));
        }
        if pasteboard_has(&unsafe { [NSPasteboardTypePNG, NSPasteboardTypeTIFF] }) {
            mimes.push(PNG_MIME.into());
        }
        // 程序先清空再放内容，可能正好在中间，所以没内容时不算看过。
        if !mimes.is_empty() {
            self.pasteboard_seen = count;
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
        if let Err(err) = request_data_device_client_selection(&self.seat, mime.clone(), write) {
            tracing::debug!("读取远端剪贴板失败: {err}");
            return;
        }
        let version = self.clipboard_version();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Err(err) = File::from(read).read_to_end(&mut bytes) {
                tracing::debug!("读取远端剪贴板失败: {err}");
                return;
            }
            match Content::decode(&mime, bytes) {
                Some(content) => {
                    DispatchQueue::main().exec_async(move || ui::post(Event::SetPasteboard(content, version)))
                }
                None => tracing::debug!("远端剪贴板的 {mime} 为空或无法解码"),
            }
        });
    }

    /// `version` 是开始取的时候的版本。
    pub fn store_pasteboard(&mut self, content: &Content, version: Version) {
        // 图片要传几秒，这期间可能又复制了别的，不能盖掉。
        if version != self.clipboard_version() {
            return;
        }
        set_pasteboard(content);
        // 这次变化是我们自己写的，不用再通告回远端。
        self.pasteboard_seen = pasteboard_change_count();
    }

    fn clipboard_version(&self) -> Version {
        Version { remote: self.remote_copies, mac: pasteboard_change_count() }
    }
}

impl SelectionHandler for App {
    type SelectionUserData = ();

    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        // 程序复制完就退出时会清空，已经在取的内容仍然有效，所以不算新的一次。
        let Some(source) = source else { return };
        self.remote_copies = self.remote_copies.wrapping_add(1);
        let offered = source.mime_types();
        // 两者都有时只取文本：多半是表格、文档之类，图片只是它的预览。
        let wanted = TEXT_MIMES.iter().chain(&IMAGE_MIMES).find(|w| offered.iter().any(|o| o == *w));
        if let Some(mime) = wanted {
            // 此刻 Smithay 还没登记新的 selection，排到这一轮之后再取。
            let mime = mime.to_string();
            DispatchQueue::main().exec_async(move || ui::post(Event::FetchSelection(mime)));
        }
    }

    fn send_selection(
        &mut self,
        _ty: SelectionTarget,
        mime: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _data: &(),
    ) {
        if mime != PNG_MIME {
            if let Some(text) = pasteboard_text() {
                write_to_fd(fd, || Some(text.into_bytes()));
            }
        } else if let Some(png) = pasteboard_data(unsafe { NSPasteboardTypePNG }) {
            write_to_fd(fd, || Some(png));
        } else if let Some(tiff) = pasteboard_data(unsafe { NSPasteboardTypeTIFF }) {
            write_to_fd(fd, move || to_png(&tiff));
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

/// 对端可能迟迟不读，内容也可能要转换，放到单独线程。
fn write_to_fd(fd: OwnedFd, content: impl FnOnce() -> Option<Vec<u8>> + Send + 'static) {
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
    }
    std::thread::spawn(move || {
        if let Some(bytes) = content() {
            let _ = File::from(fd).write_all(&bytes);
        }
    });
}

/// 系统能解码的图片都可以，解不开返回 `None`。
fn to_png(image: &[u8]) -> Option<Vec<u8>> {
    let image = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &NSData::with_bytes(image))?;
    let options = NSDictionary::new();
    let png = unsafe { image.representationUsingType_properties(NSBitmapImageFileType::PNG, &options) }?;
    Some(png.to_vec())
}

fn pasteboard_change_count() -> isize {
    NSPasteboard::generalPasteboard().changeCount()
}

/// 只看类型不读内容：读内容会触发系统的粘贴授权提示，留到远端真正粘贴时再读。
fn pasteboard_has(types: &[&NSPasteboardType]) -> bool {
    NSPasteboard::generalPasteboard().availableTypeFromArray(&NSArray::from_slice(types)).is_some()
}

fn pasteboard_text() -> Option<String> {
    NSPasteboard::generalPasteboard().stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())
}

fn pasteboard_data(kind: &NSPasteboardType) -> Option<Vec<u8>> {
    NSPasteboard::generalPasteboard().dataForType(kind).map(|data| data.to_vec())
}

fn set_pasteboard(content: &Content) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    match content {
        Content::Text(text) => {
            pb.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString })
        }
        Content::Png(png) => {
            pb.setData_forType(Some(&NSData::with_bytes(png)), unsafe { NSPasteboardTypePNG })
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1×1 的白色 BMP
    const BMP: &[u8] = b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\x18\0\0\0\0\0\x04\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\xff\xff\xff\0";

    #[test]
    fn remote_images_become_png() {
        let Some(Content::Png(png)) = Content::decode("image/bmp", BMP.to_vec()) else {
            panic!("没有转换")
        };
        assert!(png.starts_with(b"\x89PNG"));
        assert!(Content::decode("image/jpeg", b"not an image".to_vec()).is_none());
        assert!(Content::decode(PNG_MIME, Vec::new()).is_none());
    }

    #[test]
    fn text_is_kept() {
        let content = Content::decode("text/plain", "你好".into());
        assert!(matches!(content, Some(Content::Text(text)) if text == "你好"));
    }
}
