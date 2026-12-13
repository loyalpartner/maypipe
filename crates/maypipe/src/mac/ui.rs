//! The AppKit side: application, windows and views. Only turns system events into queued [`Event`]s
//! and never touches protocol state directly.

use std::{cell::RefCell, collections::VecDeque, path::PathBuf};

use dispatch2::DispatchQueue;
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject, Sel},
    sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::*;
use objc2_foundation::*;
use smithay::reexports::wayland_server::{backend::ObjectId, Display};

use crate::{
    config::Appearance,
    i18n::pick,
    input::{
        clipboard::{self, Content, Version},
        drop::Spot,
        files, ibus, ime,
        text_input::Composition,
    },
    mac::drag_out::Promise,
    wayland::state::App,
};

#[derive(Debug)]
pub enum Event {
    Motion { win: u64, x: f64, y: f64 },
    Leave { win: u64 },
    Button { win: u64, x: f64, y: f64, button: u32, pressed: bool },
    Scroll { dx: f64, dy: f64, precise: bool, ended: bool },
    Key { code: u16, pressed: bool, cmd: Option<char> },
    Flags { code: u16, flags: NSEventModifierFlags },
    Focus { win: u64, focused: bool },
    Resized { win: u64 },
    Close { win: u64 },
    Occlusion { win: u64 },
    Scale { win: u64 },
    Fullscreen { win: u64, on: bool },
    AppResigned,
    LayoutChanged,
    FetchSelection(Vec<String>), // try these formats in turn
    SetPasteboard(Content, Version),
    ToggleMaximize { win: u64 },
    Compose(Composition),
    IbusInput(Option<ibus::Input>),
    AppInfoLoaded,
    HostName(String),
    Appearance(Appearance),
    Disconnected(bool),
    Files(files::Message),
    PasteUploaded,
    FilesDropped(Vec<PathBuf>, Spot), // dragged in from Finder
    FilesReady(Vec<String>, Spot),    // the files dragged in are on the remote side
    DropStep,
    DraggedFiles(ObjectId, Vec<String>), // files being dragged out of a remote program
    DragCancelled,
    FilePromised(Promise), // dropped in Finder; to be written there
    NoticeAnswered { id: u32, confirmed: bool },
    Tick,
    Quit,
}

struct Ctx {
    display: Display<App>,
    app: App,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    static QUEUE: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static LAST_MOUSE_DOWN: RefCell<Option<Retained<NSEvent>>> = const { RefCell::new(None) };
    static CURSOR: RefCell<Option<Retained<NSCursor>>> = const { RefCell::new(None) };
}

pub fn install(display: Display<App>, app: App) {
    CTX.with(|c| *c.borrow_mut() = Some(Ctx { display, app }));
}

/// Queues an event and handles it right away. If protocol handling is in progress (AppKit calls
/// back synchronously), it waits until after this round.
pub fn post(event: Event) {
    QUEUE.with(|q| q.borrow_mut().push_back(event));
    if !pump() {
        DispatchQueue::main().exec_async(|| {
            pump();
        });
    }
}

/// Handles everything pending: client requests and window events. Returns false when re-entered.
pub fn pump() -> bool {
    CTX.with(|ctx| {
        let Ok(mut guard) = ctx.try_borrow_mut() else { return false };
        let Some(Ctx { display, app }) = guard.as_mut() else { return true };

        if let Err(err) = display.dispatch_clients(app) {
            tracing::warn!("failed to handle client requests: {err}");
        }
        while let Some(event) = QUEUE.with(|q| q.borrow_mut().pop_front()) {
            app.handle_event(event);
        }
        app.maybe_tick();
        if let Err(err) = display.flush_clients() {
            tracing::debug!("flush failed: {err}");
        }
        true
    })
}

pub fn last_mouse_down() -> Option<Retained<NSEvent>> {
    LAST_MOUSE_DOWN.with(|e| e.borrow().clone())
}

pub fn set_cursor(cursor: Retained<NSCursor>) {
    cursor.set();
    CURSOR.with(|c| *c.borrow_mut() = Some(cursor));
}

// ---- Views ----

/// Views and window delegates only remember which window they belong to.
pub struct WindowId {
    win: u64,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeView"]
    #[ivars = WindowId]
    pub struct WaylandView;

    impl WaylandView {
        /// Wayland's origin is the top-left corner.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool { true }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) { self.motion(e) }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) { self.motion(e) }
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, e: &NSEvent) { self.motion(e) }
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, e: &NSEvent) { self.motion(e) }
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, e: &NSEvent) { self.motion(e) }
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _e: &NSEvent) {
            // otherwise the program's cursor would stay over the title bar
            NSCursor::arrowCursor().set();
            post(Event::Leave { win: self.ivars().win });
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            LAST_MOUSE_DOWN.with(|l| *l.borrow_mut() = Some(e.copy()));
            self.button(e, true)
        }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) { self.button(e, false) }
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, e: &NSEvent) { self.button(e, true) }
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, e: &NSEvent) { self.button(e, false) }
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, e: &NSEvent) { self.button(e, true) }
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, e: &NSEvent) { self.button(e, false) }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            // Only report the end once momentum has ended too. If it were reported when the fingers
            // lift, GTK would add momentum of its own.
            let done = NSEventPhase::Ended | NSEventPhase::Cancelled;
            post(Event::Scroll {
                dx: e.scrollingDeltaX(),
                dy: e.scrollingDeltaY(),
                precise: e.hasPreciseScrollingDeltas(),
                ended: e.momentumPhase().intersects(done),
            });
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, e: &NSEvent) {
            // Remote programs generate key repeat themselves.
            if !ime::key_down(self, e) && !e.isARepeat() {
                self.key(e, true);
            }
        }
        #[unsafe(method(keyUp:))]
        fn key_up(&self, e: &NSEvent) { self.key(e, false) }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, e: &NSEvent) {
            // Some input methods switch between Chinese and English with Shift alone.
            if ime::is_active() {
                if let Some(context) = self.inputContext() {
                    context.handleEvent(e);
                }
            }
            post(Event::Flags { code: e.keyCode(), flags: e.modifierFlags() });
        }

        /// Do not use the system's performClose:, which needs a visible close button and does
        /// nothing for windows that draw their own title bar.
        #[unsafe(method(closeRemoteWindow:))]
        fn close_remote_window(&self, _sender: Option<&AnyObject>) {
            post(Event::Close { win: self.ivars().win });
        }

        /// Do not use the system's zoom:, which cannot restore windows maximized by the remote
        /// program itself.
        #[unsafe(method(maximizeRemoteWindow:))]
        fn maximize_remote_window(&self, _sender: Option<&AnyObject>) {
            post(Event::ToggleMaximize { win: self.ivars().win });
        }

        /// If a menu item used toggleFullScreen: directly, the system would replace its title with
        /// English.
        #[unsafe(method(fullscreenRemoteWindow:))]
        fn fullscreen_remote_window(&self, sender: Option<&AnyObject>) {
            if let Some(window) = self.window() {
                window.toggleFullScreen(sender);
            }
        }

        /// See [`pop_up_window_menu`].
        #[unsafe(method(popUpWindowMenu:))]
        fn pop_up_menu(&self, at: &NSValue) {
            // Menu actions go to the window with keyboard focus, and a right click does not give it
            // focus.
            if let Some(window) = self.window() {
                window.makeKeyAndOrderFront(None);
            }
            let at = at.get_point().unwrap_or(NSPoint::ZERO);
            new_window_menu(self.mtm()).popUpMenuPositioningItem_atLocation_inView(None, at, Some(self));
        }

        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, _drag: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            NSDragOperation::Copy // only files are registered, nothing else can get here
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag(&self, drag: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            let files = clipboard::files_in(&drag.draggingPasteboard());
            let at = self.convertPoint_fromView(drag.draggingLocation(), None);
            let dropped = !files.is_empty();
            if dropped {
                // The user will most likely continue here: answering whether to send, or pressing
                // send. Do not switch again when the files arrive, so as not to interrupt anything
                // else.
                bring_to_front(self);
                post(Event::FilesDropped(files, Spot { win: self.ivars().win, x: at.x, y: at.y }));
            }
            dropped
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _e: &NSEvent) {
            CURSOR.with(|c| match &*c.borrow() {
                Some(cursor) => cursor.set(),
                None => NSCursor::arrowCursor().set(),
            });
        }
    }

    /// Input method callbacks; for what they mean see `ime`. We do not have the remote text, so
    /// every query about it is answered with "none".
    unsafe impl NSTextInputClient for WaylandView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, text: &AnyObject, _replace: NSRange) {
            ime::insert(plain_text(text), self.has_key_focus())
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(&self, text: &AnyObject, selected: NSRange, _replace: NSRange) {
            ime::set_marked(plain_text(text), selected, self.has_key_focus())
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) { ime::unmark() }

        #[unsafe(method(doCommandBySelector:))]
        fn do_command(&self, _selector: Sel) { ime::command() }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool { ime::marked_len().is_some() }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            ime::marked_len().map_or(NSRange::new(NSNotFound as usize, 0), |len| NSRange::new(0, len))
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange { NSRange::new(ime::marked_len().unwrap_or(0), 0) }

        #[unsafe(method(validAttributesForMarkedText))]
        fn valid_attributes(&self) -> *mut NSArray<NSAttributedStringKey> {
            Retained::autorelease_return(NSArray::new())
        }

        #[unsafe(method(attributedSubstringForProposedRange:actualRange:))]
        fn substring(&self, _range: NSRange, _actual: NSRangePointer) -> *mut NSAttributedString {
            std::ptr::null_mut()
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index(&self, _point: NSPoint) -> usize { NSNotFound as usize }

        /// Where the candidate window goes, in screen coordinates.
        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect(&self, _range: NSRange, _actual: NSRangePointer) -> NSRect {
            ime::cursor_on_screen()
        }
    }
);

/// The input method may pass an NSString or a styled NSAttributedString.
fn plain_text(text: &AnyObject) -> String {
    if let Some(text) = text.downcast_ref::<NSAttributedString>() {
        return text.string().to_string();
    }
    text.downcast_ref::<NSString>().map(|s| s.to_string()).unwrap_or_default()
}

impl WaylandView {
    pub fn new(mtm: MainThreadMarker, win: u64, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(WindowId { win });
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::CursorUpdate
            | NSTrackingAreaOptions::ActiveInActiveApp
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                options,
                Some(&this),
                None,
            )
        };
        this.addTrackingArea(&area);
        this.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }]));
        this
    }

    fn has_key_focus(&self) -> bool {
        self.window().is_some_and(|window| window.isKeyWindow())
    }

    fn position(&self, e: &NSEvent) -> NSPoint {
        self.convertPoint_fromView(e.locationInWindow(), None)
    }

    fn motion(&self, e: &NSEvent) {
        let p = self.position(e);
        post(Event::Motion { win: self.ivars().win, x: p.x, y: p.y });
    }

    fn button(&self, e: &NSEvent, pressed: bool) {
        // evdev: BTN_LEFT=0x110, RIGHT=0x111, MIDDLE=0x112, SIDE=0x113 ...
        let Ok(n) = u32::try_from(e.buttonNumber()) else { return };
        if pressed {
            ime::finish_before_click(self.mtm());
        }
        let p = self.position(e);
        post(Event::Button { win: self.ivars().win, x: p.x, y: p.y, button: 0x110 + n.min(15), pressed });
    }

    fn key(&self, e: &NSEvent, pressed: bool) {
        // Shortcuts go by character, not position: Cmd+C is on different keys in Dvorak and QWERTY.
        let cmd = e
            .modifierFlags()
            .contains(NSEventModifierFlags::Command)
            .then(|| e.characters().and_then(|s| s.to_string().chars().next()))
            .flatten();
        post(Event::Key { code: e.keyCode(), pressed, cmd });
    }
}

// ---- Window delegate ----

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeWindowDelegate"]
    #[ivars = WindowId]
    pub struct WindowDelegate;

    unsafe impl NSObjectProtocol for WindowDelegate {}

    unsafe impl NSWindowDelegate for WindowDelegate {
        /// The remote program decides whether to close (it may want to offer saving first).
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, _sender: &NSWindow) -> bool {
            post(Event::Close { win: self.ivars().win });
            false
        }
        #[unsafe(method(windowDidResize:))]
        fn did_resize(&self, _n: &NSNotification) {
            post(Event::Resized { win: self.ivars().win })
        }
        #[unsafe(method(windowDidEndLiveResize:))]
        fn did_end_live_resize(&self, _n: &NSNotification) {
            post(Event::Resized { win: self.ivars().win })
        }
        #[unsafe(method(windowDidBecomeKey:))]
        fn did_become_key(&self, _n: &NSNotification) {
            post(Event::Focus { win: self.ivars().win, focused: true })
        }
        #[unsafe(method(windowDidResignKey:))]
        fn did_resign_key(&self, _n: &NSNotification) {
            post(Event::Focus { win: self.ivars().win, focused: false })
        }
        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn did_change_occlusion(&self, _n: &NSNotification) {
            post(Event::Occlusion { win: self.ivars().win })
        }
        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn did_change_backing(&self, _n: &NSNotification) {
            post(Event::Scale { win: self.ivars().win })
        }
        #[unsafe(method(windowDidEnterFullScreen:))]
        fn did_enter_fullscreen(&self, _n: &NSNotification) {
            post(Event::Fullscreen { win: self.ivars().win, on: true })
        }
        #[unsafe(method(windowDidExitFullScreen:))]
        fn did_exit_fullscreen(&self, _n: &NSNotification) {
            post(Event::Fullscreen { win: self.ivars().win, on: false })
        }
    }
);

impl WindowDelegate {
    pub fn new(mtm: MainThreadMarker, win: u64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(WindowId { win });
        unsafe { msg_send![super(this), init] }
    }
}

// ---- Application ----

/// Brings this program to the front.
pub fn activate(mtm: MainThreadMarker) {
    // The newer activate() does not always work for processes started from a terminal, and never
    // from the background.
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

/// Brings the view's window to the front and gives it focus.
pub fn bring_to_front(view: &NSView) {
    activate(view.mtm());
    if let Some(window) = view.window() {
        window.makeKeyAndOrderFront(None);
    }
}

/// The tray icon was clicked: come to the front and restore minimized windows.
pub fn come_forward(mtm: MainThreadMarker) {
    for window in NSApplication::sharedApplication(mtm).windows() {
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
    }
    activate(mtm);
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeAppDelegate"]
    struct AppDelegate;

    impl AppDelegate {
        #[unsafe(method(keyboardLayoutChanged:))]
        fn keyboard_layout_changed(&self, _n: &NSNotification) { post(Event::LayoutChanged) }
    }

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationDidResignActive:))]
        fn did_resign_active(&self, _n: &NSNotification) { post(Event::AppResigned) }

        /// Activation requests made before the main loop starts are ignored, and the window would
        /// not get focus.
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _note: &NSNotification) {
            activate(self.mtm());
        }

        /// Cmd+Q: instead of exiting, ask the remote program to close its windows; the process ends
        /// once it disconnects.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            post(Event::Quit);
            NSApplicationTerminateReply::TerminateCancel
        }
    }
);

thread_local! {
    static DELEGATE: RefCell<Option<Retained<AppDelegate>>> = const { RefCell::new(None) };
}

pub fn app_kit_started() -> bool {
    DELEGATE.with(|d| d.borrow().is_some())
}

/// Starts AppKit; from here on the program appears in the Dock.
pub fn init_app(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let delegate: Retained<AppDelegate> =
        unsafe { msg_send![super(AppDelegate::alloc(mtm).set_ivars(())), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    unsafe {
        NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
            &delegate,
            sel!(keyboardLayoutChanged:),
            Some(NSTextInputContextKeyboardSelectionDidChangeNotification),
            None,
        );
    }
    DELEGATE.with(|d| *d.borrow_mut() = Some(delegate));

    let bar = NSMenu::new(mtm);
    add_menu(
        &bar,
        new_menu(
            mtm,
            "maypipe",
            &[(pick("Hide", "隐藏"), sel!(hide:), "h"), (pick("Quit", "退出"), sel!(terminate:), "q")],
        ),
    );
    add_menu(&bar, new_window_menu(mtm));
    app.setMainMenu(Some(&bar));
}

fn new_window_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let items = [
        (pick("Minimize", "最小化"), sel!(miniaturize:), "m"),
        (pick("Maximize / Restore", "最大化 / 还原"), sel!(maximizeRemoteWindow:), ""),
        (pick("Enter / Exit Full Screen", "进入 / 退出全屏"), sel!(fullscreenRemoteWindow:), ""),
        (pick("Close", "关闭"), sel!(closeRemoteWindow:), "w"),
    ];
    new_menu(mtm, pick("Window", "窗口"), &items)
}

/// Pops up the same window menu in the window as in the menu bar. `at` is in view coordinates.
///
/// This does not return until the menu closes, so the event loop triggers it later rather than
/// while handling the protocol. It must not go on the main queue either, or picture updates waiting
/// there would be stuck while the menu is open.
pub fn pop_up_window_menu(view: &WaylandView, at: NSPoint) {
    let at = NSValue::new(at);
    unsafe { view.performSelector_withObject_afterDelay(sel!(popUpWindowMenu:), Some(&at), 0.0) };
}

/// `items`: title, action, Cmd shortcut.
fn new_menu(mtm: MainThreadMarker, title: &str, items: &[(&str, Sel, &str)]) -> Retained<NSMenu> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    for (label, action, key) in items {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(label),
                Some(*action),
                &NSString::from_str(key),
            )
        };
        menu.addItem(&item);
    }
    menu
}

fn add_menu(bar: &NSMenu, menu: Retained<NSMenu>) {
    let holder = NSMenuItem::new(bar.mtm());
    holder.setSubmenu(Some(&menu));
    bar.addItem(&holder);
}

pub fn run_app(mtm: MainThreadMarker) {
    NSApplication::sharedApplication(mtm).run();
}
