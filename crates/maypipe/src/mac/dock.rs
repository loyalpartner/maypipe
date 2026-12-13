//! How the program appears in the Dock and Cmd+Tab: with the remote program's own name and icon,
//! plus a maypipe badge.

use std::{
    collections::HashMap,
    ffi::OsString,
    sync::mpsc::{channel, Receiver, Sender},
    time::Duration,
};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplication, NSImage};

use crate::{
    display,
    mac::{
        icon,
        ui::{self, Event},
        window::{app_id_of, Win},
    },
    remote::app_info::{self, AppInfo},
    wayland::state::App,
};

/// When a program is started for the first time, wait at most this long for its name; later it is
/// cached.
const NAME_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Dock {
    /// The ssh arguments for reaching the remote machine (options and host), or the address for
    /// WebSocket connections. Absent otherwise, in which case the app_id and the default icon are
    /// used.
    pub remote: Option<Vec<OsString>>,
    /// app_id → icon. `None` means it is being fetched.
    icons: HashMap<String, Option<Retained<NSImage>>>,
    shown: Option<String>,
    loaded: (Sender<Loaded>, Receiver<Loaded>),
}

type Loaded = (String, AppInfo);

impl Dock {
    pub fn new(remote: Option<Vec<OsString>>) -> Self {
        Self { remote, icons: HashMap::new(), shown: None, loaded: channel() }
    }

    /// Fetches the name and icon in the background, puts the result in `loaded` and notifies the
    /// main thread with an event.
    ///
    /// Uses the cache first if there is one and fetches again at the same time: the remote side may
    /// have changed its icon theme or updated the program.
    fn request(&mut self, app_id: &str) {
        self.icons.insert(app_id.to_owned(), None);
        let (app_id, ssh, tx) = (app_id.to_owned(), self.remote.clone(), self.loaded.0.clone());
        let ssh = ssh.unwrap_or_default();
        std::thread::spawn(move || {
            let send = |info| {
                let _ = tx.send((app_id.clone(), info));
                DispatchQueue::main().exec_async(|| ui::post(Event::AppInfoLoaded));
            };
            let cached = app_info::cached(&ssh, &app_id);
            if let Some(info) = cached.clone() {
                send(info);
            }
            match app_info::fetch(&ssh, &app_id) {
                Some(fresh) if cached.as_ref() != Some(&fresh) => send(fresh),
                None if cached.is_none() => send(AppInfo::default()),
                _ => {}
            }
        });
    }

    fn store_icon(&mut self, app_id: String, info: &AppInfo) {
        if self.shown.as_ref() == Some(&app_id) {
            self.shown = None; // replace with the new one
        }
        self.icons.insert(app_id, icon::with_badge(&info.icon).or_else(icon::mascot));
    }
}

impl App {
    /// Called when the program first asks for a window: settles the application's name, then starts
    /// AppKit.
    ///
    /// The name is only read once, when the process registers with the system. Starting AppKit
    /// registers it, and so do `NSScreen` and the keyboard layout functions, so all of those have
    /// to come after renaming.
    pub fn start_app_kit(&mut self, i: usize) {
        let name = safe_app_id(&self.windows[i]).map(|app_id| self.load_app_name(app_id));
        display::set_app_name(name.as_deref().unwrap_or("maypipe"));
        ui::init_app(self.mtm);
        self.follow_mac_layout();
    }

    /// Waits for the name; without one, uses the last part of the app_id: org.gnome.Console →
    /// Console.
    fn load_app_name(&mut self, app_id: String) -> String {
        self.dock.request(&app_id);
        let fallback = app_id.rsplit('.').next().unwrap_or(&app_id).to_owned();
        let Ok((app_id, info)) = self.dock.loaded.1.recv_timeout(NAME_TIMEOUT) else { return fallback };
        self.dock.store_icon(app_id, &info);
        if info.name.is_empty() {
            fallback
        } else {
            info.name
        }
    }

    /// Makes the Dock icon match the program the current window belongs to.
    ///
    /// Does not leave the Dock when all windows are closed: programs often close a splash screen
    /// right before opening the main window, and macOS loses the custom icon when hiding is
    /// followed immediately by showing.
    pub fn update_dock(&mut self) {
        // A new window does not always get focus. Use any window's icon then, rather than keeping
        // the generic one.
        let key = self.key_window.and_then(|id| self.win(id));
        let Some(win) = key.or_else(|| self.windows.iter().find(|w| is_shown(w))) else { return };
        let Some(app_id) = safe_app_id(win).filter(|id| self.dock.shown.as_ref() != Some(id)) else { return };
        match self.dock.icons.get(&app_id) {
            Some(Some(icon)) => {
                let ns_app = NSApplication::sharedApplication(self.mtm);
                unsafe { ns_app.setApplicationIconImage(Some(icon)) };
                self.dock.shown = Some(app_id);
            }
            Some(None) => {}
            None => self.dock.request(&app_id),
        }
    }

    pub fn app_info_loaded(&mut self) {
        while let Ok((app_id, info)) = self.dock.loaded.1.try_recv() {
            self.dock.store_icon(app_id, &info);
        }
        self.update_dock();
    }
}

/// The app_id comes from the remote program and is used as a file name and script argument, so
/// reject anything with other characters.
fn safe_app_id(win: &Win) -> Option<String> {
    let valid = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let app_id = app_id_of(win.surface());
    let safe = !app_id.is_empty() && !app_id.starts_with(['.', '-']) && app_id.chars().all(valid);
    safe.then_some(app_id)
}

fn is_shown(win: &Win) -> bool {
    win.toplevel().is_some() && win.native.is_some()
}
