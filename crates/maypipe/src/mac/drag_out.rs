//! 把远端程序里的文件拖到访达。
//!
//! 鼠标离开远端窗口后，另外发起一次 Mac 的拖放，这时 Mac 不再把鼠标事件交给窗口，由它转告远端程序。
//! 远端的拖放并不中断，拖回来仍能放进原来的程序。松手之后才去取文件，取到后放进用户选的文件夹。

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

/// 远端程序正在拖的东西
pub struct Drag {
    /// 没有的话，只在程序自己的窗口之间有意义
    pub source: Option<WlDataSource>,
    /// 已经问过拖的是哪些文件；值是起点的窗口
    asked: Option<u64>,
}

impl Drag {
    pub fn new(source: Option<WlDataSource>) -> Self {
        Self { source, asked: None }
    }
}

/// 拖到 Mac 上的一批文件
pub struct Outgoing {
    id: u32,
    paths: Vec<String>,
    state: State,
    /// 系统不持有它，要留到文件都放好
    _session: Retained<DragSession>,
}

enum State {
    /// 还没有人要
    Dragging,
    /// 正在取，取到后要放到这些地方
    Fetching(Vec<Promise>),
    Fetched(Vec<PathBuf>),
    Failed,
}

/// 访达要我们把第 `index` 个文件写到 `to`，写好后告诉它。
#[derive(Debug)]
pub struct Promise {
    id: u32,
    index: usize,
    to: PathBuf,
    done: RcBlock<dyn Fn(*mut NSError)>,
}

// AppKit 允许在任何线程上调用 `done`。
unsafe impl Send for Promise {}

impl Promise {
    fn fulfil(self, fetched: &Path) {
        match place(fetched, &self.to) {
            Ok(()) => self.done.call((std::ptr::null_mut(),)),
            Err(err) => {
                tracing::warn!("保存到 {} 失败: {err}", self.to.display());
                self.fail(NSFileWriteUnknownError);
            }
        }
    }

    /// 原因已经在窗口里提示过，告诉访达是用户取消的，它就不再弹窗。
    fn cancel(self) {
        self.fail(NSUserCancelledError);
    }

    fn fail(self, code: NSInteger) {
        let error = unsafe { NSError::errorWithDomain_code_userInfo(NSCocoaErrorDomain, code, None) };
        self.done.call((Retained::as_ptr(&error).cast_mut(),));
    }
}

/// 磁盘不同时要复制，可能很久，所以不在主线程上调用。
fn place(from: &Path, to: &Path) -> io::Result<()> {
    let to = free_path(to);
    if fs::rename(from, &to).is_ok() {
        return Ok(());
    }
    fs::copy(from, &to).map(drop).inspect_err(|_| {
        let _ = fs::remove_file(&to); // 不留下只有一半的文件
    })
}

/// 已经有同名文件时，像访达那样在后面加数字，不覆盖用户的文件。
fn free_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let extension = path.extension().map(|ext| format!(".{}", ext.to_string_lossy())).unwrap_or_default();
    let numbered = (2..).map(|n| path.with_file_name(format!("{stem} {n}{extension}")));
    std::iter::once(path.to_owned()).chain(numbered).find(|path| !path.exists()).expect("数字用不完")
}

fn deliver(promises: Vec<Promise>, fetched: &[PathBuf]) {
    let files: Vec<_> =
        promises.into_iter().map(|promise| (fetched[promise.index].clone(), promise)).collect();
    std::thread::spawn(move || files.into_iter().for_each(|(file, promise)| promise.fulfil(&file)));
}

impl App {
    /// 拖着东西离开了窗口 `win`，可能要拖到 Mac 上。先问程序拖的是哪些文件。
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
                Err(err) => tracing::debug!("不知道拖的是哪些文件: {err}"),
            }
        });
    }

    /// 知道拖的是哪些文件了，发起 Mac 的拖放。
    pub fn drag_files_to_mac(&mut self, source: ObjectId, paths: Vec<String>) {
        let Some(drag) = &self.drag else { return }; // 已经松手了
        let is_same = drag.source.as_ref().is_some_and(|current| current.id() == source);
        // 已经松手时不能发起，否则系统等不到松手，这次拖放就一直不结束。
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

    /// 用户在访达里松手了。每个文件各来一次，第一次时把这一批都取过来。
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

    /// 这一批取到了；没取成或者用户取消了时是 `None`。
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
            // 按 Esc 取消时鼠标还按着。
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

/// 是这一批里的第几个文件
fn index_of(provider: &NSFilePromiseProvider) -> usize {
    let index = provider.userInfo().and_then(|info| info.downcast::<NSNumber>().ok());
    index.expect("创建时都写了编号").as_usize()
}

impl DragSession {
    /// 上一次 Mac 的拖放还没结束时，不能再发起，返回 `None`。
    fn start(mtm: MainThreadMarker, session: Session, event: &NSEvent) -> Option<Retained<Self>> {
        let this = Self::alloc(mtm).set_ivars(session);
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        let Session { view, paths, .. } = this.ivars();

        let at = view.convertPoint_fromView(event.locationInWindow(), None);
        let frame = NSRect::new(at, NSSize::new(1.0, 1.0));
        // 图标由我们自己的窗口显示，见 [`super::drag::DragIcon`]。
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
        // objc2 生成的接口以为不会返回空，遇到了会崩溃。
        let dragging: Option<Retained<NSDraggingSession>> = unsafe {
            msg_send![&**view, beginDraggingSessionWithItems: &*items, event: event, source: &*this]
        };
        dragging?.setAnimatesToStartingPositionsOnCancelOrFail(false);
        Some(this)
    }

    /// 屏幕上的位置换成起点窗口里的；窗口已经关了时没有。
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
