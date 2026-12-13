//! 双向剪贴板，支持文本、图片和文件。文件怎么传见 [`super::files`]。
//!
//! Mac 上的内容等远端真正粘贴时才读取和传输；远端的内容则在复制时就取回来。

use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
};

use dispatch2::DispatchQueue;
use objc2::{runtime::ProtocolObject, AnyThread};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardType, NSPasteboardTypeFileURL,
    NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL};
use smithay::{
    delegate_data_device,
    input::Seat,
    wayland::selection::{
        data_device::{
            request_data_device_client_selection, set_data_device_selection, DataDeviceHandler,
            DataDeviceState,
        },
        SelectionHandler, SelectionSource, SelectionTarget,
    },
};

use crate::{
    input::files::Destination,
    mac::ui::{self, Event},
    remote::files,
    wayland::state::App,
};

/// 按优先顺序排列。
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
/// 内容是文件在远端的路径
pub const URI_LIST: &str = "text/uri-list";
/// GTK 3 的文件管理器只认这个
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const PNG_MIME: &str = "image/png";
/// PNG 不用转换，优先；其余是 Mac 也能解码的格式。
const IMAGE_MIMES: [&str; 5] = [PNG_MIME, "image/jpeg", "image/webp", "image/tiff", "image/bmp"];

/// 从远端取回的内容。
#[derive(Debug)]
pub enum Content {
    Text(String),
    Png(Vec<u8>),
    /// 远端的路径，还没取回来
    RemoteFiles(Vec<String>),
    /// 已经取到 Mac 上的
    Files(Vec<PathBuf>),
}

impl Content {
    /// 转换图片可能较慢，在后台线程调用。
    fn decode(mime: &str, bytes: Vec<u8>) -> Option<Self> {
        if bytes.is_empty() {
            None
        } else if mime == URI_LIST {
            let paths = files::paths_from_uris(&String::from_utf8_lossy(&bytes));
            (!paths.is_empty()).then_some(Self::RemoteFiles(paths))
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
        if self.files.offered.is_some() && self.files.paste_into.is_some() {
            return; // 还没粘贴完
        }
        if pasteboard_change_count() != self.pasteboard_seen || self.files.offered.is_some() {
            self.announce_pasteboard();
        }
    }

    /// 告诉远端 Mac 剪贴板里有哪些格式。
    pub fn announce_pasteboard(&mut self) {
        self.files.was_read = false;
        self.files.offered = None;
        let count = pasteboard_change_count();
        let mut mimes = Vec::new();
        if pasteboard_has(&[unsafe { NSPasteboardTypeString }]) {
            mimes.extend(TEXT_MIMES.map(String::from));
        }
        if self.files.remote.is_some() && pasteboard_has_files() {
            mimes.extend([URI_LIST, GNOME_FILES].map(String::from));
        } else if pasteboard_has(&unsafe { [NSPasteboardTypePNG, NSPasteboardTypeTIFF] }) {
            mimes.push(PNG_MIME.into());
        }
        // 程序先清空再放内容，可能正好在中间，所以没内容时不算看过。
        if !mimes.is_empty() {
            self.pasteboard_seen = count;
            set_data_device_selection(&self.dh, &self.seat, mimes, ());
        }
    }

    /// 暂时换成这些远端的文件。用户下次自己粘贴或回到窗口时，再换回 Mac 剪贴板里的内容。
    pub fn announce_files(&mut self, paths: Vec<String>) {
        self.files.was_read = false;
        self.files.offered = Some(paths);
        let mimes = TEXT_MIMES.iter().chain(&[URI_LIST, GNOME_FILES]).map(|mime| mime.to_string());
        set_data_device_selection(&self.dh, &self.seat, mimes.collect(), ());
    }

    pub fn fetch_selection(&mut self, mut mimes: Vec<String>) {
        if mimes.is_empty() {
            return;
        }
        let mime = mimes.remove(0);
        let Ok((mut read, write)) = pipe() else { return };
        if let Err(err) = request_data_device_client_selection(&self.seat, mime.clone(), write) {
            tracing::debug!("读取远端剪贴板失败: {err}");
            return;
        }
        let version = self.clipboard_version();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Err(err) = read.read_to_end(&mut bytes) {
                tracing::debug!("读取远端剪贴板失败: {err}");
                return;
            }
            match Content::decode(&mime, bytes) {
                Some(content) => {
                    DispatchQueue::main().exec_async(move || ui::post(Event::SetPasteboard(content, version)))
                }
                None => {
                    tracing::debug!("远端剪贴板的 {mime} 为空或无法解码");
                    DispatchQueue::main().exec_async(move || ui::post(Event::FetchSelection(mimes)));
                }
            }
        });
    }

    /// `version` 是开始取的时候的版本。
    pub fn store_pasteboard(&mut self, content: Content, version: Version) {
        // 图片要传几秒，这期间可能又复制了别的，不能盖掉。
        if version != self.clipboard_version() {
            return;
        }
        if let Content::RemoteFiles(paths) = content {
            return self.fetch_remote_files(paths, Destination::Clipboard(version));
        }
        set_pasteboard(&content);
        // 这次变化是我们自己写的，不用再通告回远端。
        self.pasteboard_seen = pasteboard_change_count();
        self.pasteboard_written = self.pasteboard_seen;
    }

    /// 剪贴板里是从远端取来的内容。
    pub fn pasteboard_is_ours(&self) -> bool {
        self.pasteboard_written == pasteboard_change_count()
    }

    pub fn clipboard_version(&self) -> Version {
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
        let is_offered = |wanted: &&&str| offered.iter().any(|mime| mime == **wanted);
        let mut mimes: Vec<_> = TEXT_MIMES.iter().chain(&IMAGE_MIMES).find(is_offered).into_iter().collect();
        // 文件管理器还会给出路径的文本，所以先看是不是文件。网址也用这种格式，那就还是取文本。
        // 只有图片时按图片取，才能贴进文档里。
        if !mimes.iter().any(|mime| IMAGE_MIMES.contains(mime)) {
            mimes.splice(..0, Some(&URI_LIST).filter(is_offered));
        }
        // 此刻 Smithay 还没登记新的 selection，排到这一轮之后再取。
        let mimes = mimes.into_iter().map(|mime| mime.to_string()).collect();
        DispatchQueue::main().exec_async(move || ui::post(Event::FetchSelection(mimes)));
    }

    fn send_selection(
        &mut self,
        _ty: SelectionTarget,
        mime: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _data: &(),
    ) {
        if mime == URI_LIST || mime == GNOME_FILES {
            if let Some(paths) = self.read_uploaded_files() {
                let list = if mime == URI_LIST {
                    files::uri_list(&paths)
                } else {
                    format!("copy\n{}", files::uri_list(&paths).trim_end().replace("\r\n", "\n"))
                };
                write_to_fd(fd, || Some(list.into_bytes()));
            }
        } else if mime != PNG_MIME {
            // 和 Linux 的文件管理器一样，文件的文本是它的路径；没传过去就只有文件名。
            let paths = self.files.offered.as_deref().or_else(|| self.uploaded_files());
            let paths = paths.map(|paths| paths.join("\n"));
            if let Some(text) = paths.or_else(pasteboard_text) {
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

delegate_data_device!(App);

/// 让远端程序往里写的管道，返回读和写的两端。
pub fn pipe() -> io::Result<(File, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// 对端可能迟迟不读，内容也可能要转换，放到单独线程。
pub fn write_to_fd(fd: OwnedFd, content: impl FnOnce() -> Option<Vec<u8>> + Send + 'static) {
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

pub fn pasteboard_change_count() -> isize {
    NSPasteboard::generalPasteboard().changeCount()
}

/// 只看类型不读内容：读内容会触发系统的粘贴授权提示，留到远端真正粘贴时再读。
fn pasteboard_has(types: &[&NSPasteboardType]) -> bool {
    NSPasteboard::generalPasteboard().availableTypeFromArray(&NSArray::from_slice(types)).is_some()
}

pub fn pasteboard_has_files() -> bool {
    pasteboard_has(&[unsafe { NSPasteboardTypeFileURL }])
}

pub fn pasteboard_files() -> Vec<PathBuf> {
    files_in(&NSPasteboard::generalPasteboard())
}

pub fn files_in(pasteboard: &NSPasteboard) -> Vec<PathBuf> {
    let items = pasteboard.pasteboardItems();
    let urls = items.iter().flatten().filter_map(|item| {
        let url = item.stringForType(unsafe { NSPasteboardTypeFileURL })?;
        NSURL::URLWithString(&url)?.path().map(|path| PathBuf::from(path.to_string()))
    });
    urls.collect()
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
        Content::Files(paths) => {
            let urls = paths.iter().filter_map(NSURL::from_file_path);
            let urls: Vec<_> = urls.map(ProtocolObject::from_retained).collect();
            pb.writeObjects(&NSArray::from_retained_slice(&urls))
        }
        Content::RemoteFiles(_) => unreachable!("要先取回来"),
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
