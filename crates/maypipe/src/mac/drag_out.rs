//! Drags files out of remote programs to Finder.
//!
//! When the mouse leaves the remote window, a separate Mac drag is started. The Mac then no longer
//! sends mouse events to the window, so the drag relays them to the remote program. The remote drag
//! is not interrupted, and dragging back still drops into the original program. Files are only
//! fetched after letting go, and then go into the folder the user chose.

use std::{
    fs,
    io::{self, Read},
    os::fd::AsFd,
    path::{Path, PathBuf},
};

use block2::{DynBlock, RcBlock};
use dispatch2::DispatchQueue;
use objc2::{
    define_class, msg_send, rc::Retained, runtime::ProtocolObject, AnyThread, DefinedClass, MainThreadMarker,
    MainThreadOnly,
};
use objc2_app_kit::*;
use objc2_foundation::*;
use smithay::{
    reexports::wayland_server::{backend::ObjectId, protocol::wl_data_source::WlDataSource, Resource},
    wayland::selection::data_device::with_source_metadata,
};

use crate::{
    input::{
        clipboard::{pipe, URI_LIST},
        files::Destination,
        BTN_LEFT,
    },
    mac::ui::{self, Event, WaylandView},
    remote::files::{paths_from_uris, safe_name},
    wayland::state::App,
};

/// What the remote program is dragging
pub struct Drag {
    /// Without it, the drag only makes sense between the program's own windows
    pub source: Option<WlDataSource>,
    /// Already asked which files are being dragged; the value is the window it started in
    asked: Option<u64>,
}

impl Drag {
    pub fn new(source: Option<WlDataSource>) -> Self {
        Self { source, asked: None }
    }
}

/// A batch of files dragged to the Mac
pub struct Outgoing {
    id: u32,
    paths: Vec<String>,
    state: State,
    /// The system does not retain it; keep it until all files are in place
    _session: Retained<DragSession>,
}

enum State {
    /// Nobody has asked for them yet
    Dragging,
    /// Being fetched; put them in these places afterwards
    Fetching(Vec<Promise>),
    Fetched(Vec<PathBuf>),
    Failed,
}

/// Finder wants us to write file number `index` to `to` and report back when done.
#[derive(Debug)]
pub struct Promise {
    id: u32,
    index: usize,
    to: PathBuf,
    done: RcBlock<dyn Fn(*mut NSError)>,
}

// AppKit allows `done` to be called on any thread.
unsafe impl Send for Promise {}

impl Promise {
    fn fulfil(self, fetched: &Path) {
        match place(fetched, &self.to) {
            Ok(()) => self.done.call((std::ptr::null_mut(),)),
            Err(err) => {
                tracing::warn!("failed to save to {}: {err}", self.to.display());
                self.fail(NSFileWriteUnknownError);
            }
        }
    }

    /// The reason was already shown in the window. Telling Finder that the user cancelled keeps it
    /// from showing a dialog.
    fn cancel(self) {
        self.fail(NSUserCancelledError);
    }

    fn fail(self, code: NSInteger) {
        let error = unsafe { NSError::errorWithDomain_code_userInfo(NSCocoaErrorDomain, code, None) };
        self.done.call((Retained::as_ptr(&error).cast_mut(),));
    }
}

/// Across disks this has to copy and may take long, so do not call it on the main thread.
fn place(from: &Path, to: &Path) -> io::Result<()> {
    let to = free_path(to);
    if fs::rename(from, &to).is_ok() {
        return Ok(());
    }
    fs::copy(from, &to).map(drop).inspect_err(|_| {
        let _ = fs::remove_file(&to); // do not leave half a file behind
    })
}

/// If the name is taken, add a number like Finder does instead of overwriting the user's file.
fn free_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let extension = path.extension().map(|ext| format!(".{}", ext.to_string_lossy())).unwrap_or_default();
    let numbered = (2..).map(|n| path.with_file_name(format!("{stem} {n}{extension}")));
    std::iter::once(path.to_owned())
        .chain(numbered)
        .find(|path| !path.exists())
        .expect("numbers never run out")
}

fn deliver(promises: Vec<Promise>, fetched: &[PathBuf]) {
    let files: Vec<_> =
        promises.into_iter().map(|promise| (fetched[promise.index].clone(), promise)).collect();
    std::thread::spawn(move || files.into_iter().for_each(|(file, promise)| promise.fulfil(&file)));
}

impl App {
    /// A drag left the window `win` and may be heading for the Mac. First ask the program which
    /// files it holds.
    pub fn dragged_out(&mut self, win: u64) {
        let Some(drag) = self.drag.as_mut().filter(|drag| drag.asked.is_none()) else { return };
        drag.asked = Some(win);
        let Some(source) = drag.source.clone().filter(|_| self.files.remote.is_some()) else { return };
        if !with_source_metadata(&source, |data| data.mime_types.iter().any(|mime| mime == URI_LIST))
            .unwrap_or(false)
        {
            return;
        }
        let Ok((mut read, write)) = pipe() else { return };
        source.send(URI_LIST.into(), write.as_fd());
        let source = source.id();
        std::thread::spawn(move || {
            let mut list = String::new();
            match read.read_to_string(&mut list) {
                Ok(_) => {
                    let paths = paths_from_uris(&list);
                    DispatchQueue::main().exec_async(move || ui::post(Event::DraggedFiles(source, paths)));
                }
                Err(err) => tracing::debug!("cannot tell which files are being dragged: {err}"),
            }
        });
    }

    /// Now that the files are known, start the Mac drag.
    pub fn drag_files_to_mac(&mut self, source: ObjectId, paths: Vec<String>) {
        let Some(drag) = &self.drag else { return }; // already let go
        let is_same = drag.source.as_ref().is_some_and(|current| current.id() == source);
        // Must not be started after letting go: the system would never see the release and the drag
        // would never end.
        if !is_same || paths.is_empty() || !left_button_is_down() {
            return;
        }
        let Some(win) = drag.asked else { return };
        let Some(view) = self.win(win).and_then(|win| Some(win.native.as_ref()?.view.clone())) else {
            return;
        };
        let Some(event) = ui::last_mouse_down() else { return };
        let id = self.files.notices.next_id();
        let session = Session { id, win, view, paths: paths.clone() };
        let Some(session) = DragSession::start(self.mtm, session, &event) else { return };
        self.files.notices.window = Some(win);
        self.files.outgoing.retain(|old| matches!(old.state, State::Fetching(_)));
        self.files.outgoing.push(Outgoing { id, paths, state: State::Dragging, _session: session });
    }

    /// The user let go in Finder. This is called once per file; the first call fetches the whole
    /// batch.
    pub fn file_promised(&mut self, promise: Promise) {
        let id = promise.id;
        let Some(outgoing) = self.files.outgoing.iter_mut().find(|outgoing| outgoing.id == id) else {
            return promise.cancel();
        };
        match &mut outgoing.state {
            State::Dragging => {
                outgoing.state = State::Fetching(vec![promise]);
                let paths = outgoing.paths.clone();
                self.fetch_remote_files(paths, Destination::Drag(id));
            }
            State::Fetching(promises) => promises.push(promise),
            State::Fetched(files) => deliver(vec![promise], files),
            State::Failed => promise.cancel(),
        }
    }

    /// The batch has arrived; `None` if it failed or the user cancelled.
    pub fn dragged_files_fetched(&mut self, id: u32, files: Option<Vec<PathBuf>>) {
        let Some(outgoing) = self.files.outgoing.iter_mut().find(|outgoing| outgoing.id == id) else {
            return;
        };
        let next = files.clone().map_or(State::Failed, State::Fetched);
        let State::Fetching(promises) = std::mem::replace(&mut outgoing.state, next) else { return };
        match files {
            Some(files) => deliver(promises, &files),
            None => promises.into_iter().for_each(Promise::cancel),
        }
    }
}

pub struct Session {
    id: u32,
    win: u64,
    view: Retained<WaylandView>,
    paths: Vec<String>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeDragSession"]
    #[ivars = Session]
    pub struct DragSession;

    unsafe impl NSObjectProtocol for DragSession {}

    unsafe impl NSDraggingSource for DragSession {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingSession:movedToPoint:))]
        fn moved(&self, _session: &NSDraggingSession, at: NSPoint) {
            if let Some(at) = self.in_view(at) {
                ui::post(Event::Motion { win: self.ivars().win, x: at.x, y: at.y });
            }
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, at: NSPoint, operation: NSDragOperation) {
            // When cancelled with Esc, the mouse button is still down.
            let released = !left_button_is_down();
            match self.in_view(at).filter(|_| released && operation.is_empty()) {
                Some(at) => ui::post(Event::Button {
                    win: self.ivars().win,
                    x: at.x,
                    y: at.y,
                    button: BTN_LEFT,
                    pressed: false,
                }),
                None => ui::post(Event::DragCancelled),
            }
        }
    }

    unsafe impl NSFilePromiseProviderDelegate for DragSession {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name(&self, provider: &NSFilePromiseProvider, _type: &NSString) -> Retained<NSString> {
            NSString::from_str(&safe_name(&self.ivars().paths[index_of(provider)]))
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write(
            &self,
            provider: &NSFilePromiseProvider,
            url: &NSURL,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let to = url.path().map(|path| PathBuf::from(path.to_string())).unwrap_or_default();
            let promise = Promise { id: self.ivars().id, index: index_of(provider), to, done: done.copy() };
            ui::post(Event::FilePromised(promise));
        }
    }
);

fn left_button_is_down() -> bool {
    NSEvent::pressedMouseButtons() & 1 != 0
}

/// Which file of the batch this is
fn index_of(provider: &NSFilePromiseProvider) -> usize {
    let index = provider.userInfo().and_then(|info| info.downcast::<NSNumber>().ok());
    index.expect("numbered on creation").as_usize()
}

impl DragSession {
    /// Cannot be started while the previous Mac drag has not ended; returns `None` then.
    fn start(mtm: MainThreadMarker, session: Session, event: &NSEvent) -> Option<Retained<Self>> {
        let this = Self::alloc(mtm).set_ivars(session);
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        let Session { view, paths, .. } = this.ivars();

        let at = view.convertPoint_fromView(event.locationInWindow(), None);
        let frame = NSRect::new(at, NSSize::new(1.0, 1.0));
        // Our own window shows the icon, see [`super::drag::DragIcon`].
        let image = NSImage::initWithSize(NSImage::alloc(), frame.size);
        let items = (0..paths.len()).map(|index| {
            let provider = NSFilePromiseProvider::initWithFileType_delegate(
                NSFilePromiseProvider::alloc(),
                ns_string!("public.data"),
                ProtocolObject::from_ref(&*this),
            );
            unsafe { provider.setUserInfo(Some(&NSNumber::new_usize(index))) };
            let item = NSDraggingItem::initWithPasteboardWriter(
                NSDraggingItem::alloc(),
                ProtocolObject::from_ref(&*provider),
            );
            unsafe { item.setDraggingFrame_contents(frame, Some(&image)) };
            item
        });
        let items = NSArray::from_retained_slice(&items.collect::<Vec<_>>());
        // The objc2 binding assumes this never returns null, and would crash if it did.
        let dragging: Option<Retained<NSDraggingSession>> = unsafe {
            msg_send![&**view, beginDraggingSessionWithItems: &*items, event: event, source: &*this]
        };
        dragging?.setAnimatesToStartingPositionsOnCancelOrFail(false);
        Some(this)
    }

    /// Converts a position on the screen to one in the window where the drag started; none if that
    /// window has closed.
    fn in_view(&self, at: NSPoint) -> Option<NSPoint> {
        let view = &self.ivars().view;
        Some(view.convertPoint_fromView(view.window()?.convertPointFromScreen(at), None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_files_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("报告.txt");
        for text in ["一", "二", "三"] {
            let from = dir.path().join("fetched");
            fs::write(&from, text).unwrap();
            place(&from, &to).unwrap();
        }
        let read = |name| fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!([read("报告.txt"), read("报告 2.txt"), read("报告 3.txt")], ["一", "二", "三"]);
    }
}
