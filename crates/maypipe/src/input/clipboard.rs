//! The two-way clipboard, with text, images and files. For how files are sent see [`super::files`].
//!
//! Content on the Mac is only read and sent when something is actually pasted remotely; remote
//! content is fetched as soon as it is copied.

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

/// In order of preference.
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
/// Contains the paths of the files on the remote side
pub const URI_LIST: &str = "text/uri-list";
/// GTK 3 file managers only accept this one
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const PNG_MIME: &str = "image/png";
/// PNG comes first as it needs no conversion; the Mac can decode the others too.
const IMAGE_MIMES: [&str; 5] = [PNG_MIME, "image/jpeg", "image/webp", "image/tiff", "image/bmp"];

/// Content fetched from the remote side.
#[derive(Debug)]
pub enum Content {
    Text(String),
    Png(Vec<u8>),
    /// Remote paths, not fetched yet
    RemoteFiles(Vec<String>),
    /// Already fetched to the Mac
    Files(Vec<PathBuf>),
}

impl Content {
    /// Converting images can be slow, so call this on a background thread.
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

/// Versions of both clipboards. Compare them before and after fetching remote content: if they
/// changed, what was fetched is outdated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Version {
    /// How many times something was copied remotely
    remote: u32,
    mac: isize,
}

impl App {
    pub fn offer_pasteboard(&mut self) {
        if self.files.offered.is_some() && self.files.paste_into.is_some() {
            return; // still pasting
        }
        if pasteboard_change_count() != self.pasteboard_seen || self.files.offered.is_some() {
            self.announce_pasteboard();
        }
    }

    /// Tells the remote side which formats the Mac's clipboard holds.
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
        // Programs clear the clipboard before filling it and we may be right in between, so an
        // empty one does not count as seen.
        if !mimes.is_empty() {
            self.pasteboard_seen = count;
            set_data_device_selection(&self.dh, &self.seat, mimes, ());
        }
    }

    /// Temporarily offers these remote files instead. The Mac clipboard's content returns the next
    /// time the user pastes or comes back to a window.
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
            tracing::debug!("failed to read the remote clipboard: {err}");
            return;
        }
        let version = self.clipboard_version();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Err(err) = read.read_to_end(&mut bytes) {
                tracing::debug!("failed to read the remote clipboard: {err}");
                return;
            }
            match Content::decode(&mime, bytes) {
                Some(content) => {
                    DispatchQueue::main().exec_async(move || ui::post(Event::SetPasteboard(content, version)))
                }
                None => {
                    tracing::debug!("{mime} on the remote clipboard is empty or cannot be decoded");
                    DispatchQueue::main().exec_async(move || ui::post(Event::FetchSelection(mimes)));
                }
            }
        });
    }

    /// `version` is the version when fetching began.
    pub fn store_pasteboard(&mut self, content: Content, version: Version) {
        // Images take seconds to transfer. Something else may have been copied meanwhile and must
        // not be overwritten.
        if version != self.clipboard_version() {
            return;
        }
        if let Content::RemoteFiles(paths) = content {
            return self.fetch_remote_files(paths, Destination::Clipboard(version));
        }
        set_pasteboard(&content);
        // We caused this change ourselves, so do not announce it back to the remote side.
        self.pasteboard_seen = pasteboard_change_count();
        self.pasteboard_written = self.pasteboard_seen;
    }

    /// The clipboard holds content fetched from the remote side.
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
        // A program that exits right after copying clears the clipboard. Content already being
        // fetched is still valid, so this does not count as a new copy.
        let Some(source) = source else { return };
        self.remote_copies = self.remote_copies.wrapping_add(1);
        let offered = source.mime_types();
        // If both are present only the text is taken: it is probably a table or document, and the
        // image just a preview.
        let is_offered = |wanted: &&&str| offered.iter().any(|mime| mime == **wanted);
        let mut mimes: Vec<_> = TEXT_MIMES.iter().chain(&IMAGE_MIMES).find(is_offered).into_iter().collect();
        // File managers also offer the paths as text, so check for files first. Web addresses use
        // this format too, in which case take the text. A lone image file is taken as an image, so
        // that it can be pasted into documents.
        if !mimes.iter().any(|mime| IMAGE_MIMES.contains(mime)) {
            mimes.splice(..0, Some(&URI_LIST).filter(is_offered));
        }
        // Smithay has not registered the new selection yet, so fetch it after this round.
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
            // As in Linux file managers, the text of a file is its path, or just its name if it was
            // not sent.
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

/// A pipe for the remote program to write into; returns the reading and writing ends.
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

/// The other side may take its time to read and the content may need converting, so use a separate
/// thread.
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

/// Accepts any image the system can decode; returns `None` if it cannot.
fn to_png(image: &[u8]) -> Option<Vec<u8>> {
    let image = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &NSData::with_bytes(image))?;
    let options = NSDictionary::new();
    let png = unsafe { image.representationUsingType_properties(NSBitmapImageFileType::PNG, &options) }?;
    Some(png.to_vec())
}

pub fn pasteboard_change_count() -> isize {
    NSPasteboard::generalPasteboard().changeCount()
}

/// Look only at the types: reading the content would trigger the system's paste permission prompt,
/// so leave that until something is actually pasted remotely.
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
        Content::RemoteFiles(_) => unreachable!("must be fetched first"),
        Content::Png(png) => {
            pb.setData_forType(Some(&NSData::with_bytes(png)), unsafe { NSPasteboardTypePNG })
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1×1 white BMP
    const BMP: &[u8] = b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\x18\0\0\0\0\0\x04\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\xff\xff\xff\0";

    #[test]
    fn remote_images_become_png() {
        let Some(Content::Png(png)) = Content::decode("image/bmp", BMP.to_vec()) else {
            panic!("not converted")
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
