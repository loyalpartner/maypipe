//! Icons and menus in the Mac menu bar. The interface runs on the main thread; clicks are passed to
//! [`tray`](crate::tray).

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::PathBuf,
    sync::{mpsc::Sender, OnceLock},
};

use dispatch2::DispatchQueue;
use objc2::{
    define_class, msg_send, rc::Retained, runtime::AnyObject, sel, AnyThread, DefinedClass, MainThreadMarker,
    MainThreadOnly,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBitmapImageRep, NSControlStateValueOn,
    NSDeviceRGBColorSpace, NSEventMask, NSEventModifierFlags, NSEventType, NSImage, NSMenu, NSMenuItem,
    NSStatusBar, NSStatusItem, NSVariableStatusItemLength, NSWorkspace,
};
use objc2_foundation::{NSData, NSDataBase64DecodingOptions, NSObject, NSPoint, NSSize, NSString};

use crate::{
    display,
    i18n::{pick, tr},
    mac::icon,
    remote::shared,
    tray::{Event, Icon, Key, MenuEntry},
};

/// The height of menu bar icons.
const HEIGHT: f64 = 18.0;
/// maypipe's own icon. Program icons all include an object path, so they cannot have the same name.
const CONNECTION: &str = "maypipe";

struct Context {
    events: Sender<Event>,
    session_dir: PathBuf,
}

static CONTEXT: OnceLock<Context> = OnceLock::new();

type Item = (Retained<NSStatusItem>, Retained<Clicks>);

thread_local! {
    static ITEMS: RefCell<HashMap<Key, Item>> = RefCell::default();
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeTrayClicks"]
    #[ivars = Key]
    struct Clicks;

    impl Clicks {
        /// A left click opens the window; a right click or Control-click opens the menu.
        #[unsafe(method(click:))]
        fn click(&self, _sender: &AnyObject) {
            let event = NSApplication::sharedApplication(self.mtm()).currentEvent();
            let wants_menu = event.is_some_and(|event| {
                event.r#type() == NSEventType::RightMouseUp
                    || event.modifierFlags().contains(NSEventModifierFlags::Control)
            });
            send(Event::Click { key: self.ivars().clone(), wants_menu });
        }

        #[unsafe(method(pick:))]
        fn pick(&self, sender: &NSMenuItem) {
            if self.ivars() == CONNECTION {
                shared::disconnect(); // this menu has only one selectable item
            }
            send(Event::Pick { key: self.ivars().clone(), id: sender.tag() as i32 });
        }
    }
);

fn send(event: Event) {
    if let Some(context) = CONTEXT.get() {
        let _ = context.events.send(event);
    }
}

/// Icons queued earlier are shown after starting.
pub fn run(mtm: MainThreadMarker, events: Sender<Event>, session_dir: PathBuf) -> ! {
    let _ = CONTEXT.set(Context { events, session_dir });
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.run();
    unreachable!("NSApplication.run never returns")
}

/// Shows or updates an icon. Programs without one get the little monster.
pub fn show(key: Key, title: String, icon: Option<Icon>) {
    on_main(move |mtm| {
        let Some(image) = icon.as_ref().and_then(to_image).or_else(icon::mascot) else { return };
        let size = image.size();
        image.setSize(NSSize::new(size.width * HEIGHT / size.height, HEIGHT));
        ITEMS.with_borrow_mut(|items| {
            let (item, _) = items.entry(key).or_insert_with_key(|key| new_item(mtm, key));
            if let Some(button) = item.button(mtm) {
                button.setImage(Some(&image));
                button.setToolTip(Some(&NSString::from_str(&title)));
            }
        });
    });
}

/// An icon that is always shown with multiplexing, as a reminder that programs share a connection.
pub fn show_connection(address: &str) {
    let title = tr!("maypipe sharing: {address}", "maypipe 多路复用：{address}");
    let entry = |label: Option<&str>, enabled| MenuEntry {
        id: 0,
        label: label.map(str::to_owned),
        enabled,
        checked: false,
        children: Vec::new(),
    };
    let entries = [
        entry(Some(&title), false),
        entry(None, false),
        entry(Some(pick("Disconnect and Close All Programs", "断开连接并关闭所有程序")), true),
    ];
    on_main(move |mtm| {
        let key = CONNECTION.to_owned();
        let (item, clicks) = new_item(mtm, &key);
        item.setMenu(Some(&build_menu(mtm, &entries, &clicks)));
        ITEMS.with_borrow_mut(|items| items.insert(key.clone(), (item, clicks)));
        show(key, title, None);
    });
}

pub fn remove(key: Key) {
    on_main(move |_| {
        if let Some((item, _)) = ITEMS.with_borrow_mut(|items| items.remove(&key)) {
            NSStatusBar::systemStatusBar().removeStatusItem(&item);
        }
    });
}

pub fn show_menu(key: Key, entries: Vec<MenuEntry>) {
    on_main(move |mtm| {
        // Other updates are handled while the menu is open, so ITEMS must not stay borrowed.
        let Some((item, clicks)) = ITEMS.with_borrow(|items| items.get(&key).cloned()) else { return };
        let Some(button) = item.button(mtm) else { return };
        let menu = build_menu(mtm, &entries, &clicks);
        button.highlight(true);
        let below = NSPoint::new(0.0, button.bounds().size.height + 5.0);
        menu.popUpMenuPositioningItem_atLocation_inView(None, below, Some(&button));
        button.highlight(false);
    });
}

/// Another process shows the program's windows; bring it to the front here. With several programs,
/// look for the name, and do nothing if it is not found rather than pick the wrong one.
pub fn bring_program_to_front(names: Vec<String>) {
    on_main(move |_| {
        let Some(context) = CONTEXT.get() else { return };
        let Ok(session_dir) = context.session_dir.canonicalize() else { return };
        let ours: Vec<_> = NSWorkspace::sharedWorkspace()
            .runningApplications()
            .iter()
            .map(|app| app.processIdentifier())
            .filter_map(|pid| Some((pid, executable(pid)?)))
            .filter(|(_, path)| path.starts_with(&session_dir))
            .collect();
        // A display process's file name is the program's name, see `display::set_app_name`.
        let named = |(_, path): &&(libc::pid_t, PathBuf)| {
            let file = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            names.iter().any(|name| name.to_lowercase() == file)
        };
        let program = if let [only] = &ours[..] { Some(only) } else { ours.iter().find(named) };
        if let Some((pid, _)) = program {
            display::bring_forward(*pid);
        }
    });
}

/// Where the process's executable is now. `NSRunningApplication` gives the path from before
/// renaming.
fn executable(pid: libc::pid_t) -> Option<PathBuf> {
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    path.truncate(usize::try_from(len).ok().filter(|len| *len > 0)?);
    Some(PathBuf::from(OsString::from_vec(path)))
}

fn on_main(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || work(MainThreadMarker::new().expect("on the main queue")));
}

fn new_item(mtm: MainThreadMarker, key: &Key) -> Item {
    let clicks: Retained<Clicks> =
        unsafe { msg_send![super(Clicks::alloc(mtm).set_ivars(key.clone())), init] };
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        unsafe {
            button.setTarget(Some(&clicks));
            button.setAction(Some(sel!(click:)));
        }
        button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
    }
    (item, clicks)
}

fn build_menu(mtm: MainThreadMarker, entries: &[MenuEntry], clicks: &Clicks) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    for entry in entries {
        let Some(label) = &entry.label else {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            continue;
        };
        let item = NSMenuItem::new(mtm);
        item.setTitle(&NSString::from_str(label));
        item.setEnabled(entry.enabled);
        if entry.checked {
            item.setState(NSControlStateValueOn);
        }
        if entry.children.is_empty() {
            item.setTag(entry.id as isize);
            unsafe {
                item.setTarget(Some(clicks));
                item.setAction(Some(sel!(pick:)));
            }
        } else {
            item.setSubmenu(Some(&build_menu(mtm, &entry.children, clicks)));
        }
        menu.addItem(&item);
    }
    menu
}

fn to_image(icon: &Icon) -> Option<Retained<NSImage>> {
    let image = match icon {
        Icon::File(base64) => {
            let data = NSData::initWithBase64EncodedString_options(
                NSData::alloc(),
                &NSString::from_str(base64),
                NSDataBase64DecodingOptions::empty(),
            )?;
            NSImage::initWithData(NSImage::alloc(), &data)?
        }
        Icon::Pixels(width, height, rgba) => {
            let bitmap = unsafe {
                NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                    NSBitmapImageRep::alloc(), std::ptr::null_mut(), *width as isize, *height as isize, 8, 4, true, false, NSDeviceRGBColorSpace, *width as isize * 4, 32,
                )
            }?;
            let target = unsafe { std::slice::from_raw_parts_mut(bitmap.bitmapData(), rgba.len()) };
            for (target, source) in
                target.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0.iter())
            {
                // The bitmap needs premultiplied alpha.
                let alpha = source[3] as u16;
                for channel in 0..3 {
                    target[channel] = (source[channel] as u16 * alpha / 255) as u8;
                }
                target[3] = source[3];
            }
            let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(*width as f64, *height as f64));
            image.addRepresentation(&bitmap);
            image
        }
    };
    let size = image.size();
    (size.width > 0.0 && size.height > 0.0).then_some(image)
}
