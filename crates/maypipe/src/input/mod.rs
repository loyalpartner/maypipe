//! Turns the Mac's input and window events into Wayland events.

pub mod clipboard;
pub mod drop;
pub mod files;
pub mod ibus;
pub mod ime;
pub mod keymap;
pub mod layout;
pub mod notices;
pub mod text_input;

use objc2_app_kit::{NSEvent, NSEventModifierFlags};
use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState},
    desktop::{utils::under_from_surface_tree, WindowSurfaceType},
    input::{
        keyboard::FilterResult,
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::State as XdgState, wayland_server::Resource,
    },
    utils::{Logical, Point, SERIAL_COUNTER},
};

use crate::{
    input::{keymap::*, layout::Layout},
    mac::{decoration::DisconnectedNotice, ui::Event, window::app_id_of},
    wayland::state::App,
};

/// evdev numbers
pub const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

fn is_mouse(event: &Event) -> bool {
    matches!(event, Event::Motion { .. } | Event::Leave { .. } | Event::Button { .. } | Event::Scroll { .. })
}

/// Excludes window operations and quitting, which still work while disconnected.
fn is_user_input(event: &Event) -> bool {
    matches!(
        event,
        Event::Motion { .. }
            | Event::Leave { .. }
            | Event::Button { .. }
            | Event::Scroll { .. }
            | Event::Key { .. }
            | Event::Compose(_)
            | Event::Flags { .. }
            | Event::FilesDropped(..)
    )
}

impl App {
    pub fn handle_event(&mut self, event: Event) {
        if self.disconnected && is_user_input(&event) {
            return;
        }
        if self.is_dropping() && is_mouse(&event) {
            return;
        }
        match event {
            Event::Motion { win, x, y } => self.motion(win, x, y),
            Event::Leave { win } => self.leave(win),
            Event::Button { win, x, y, button, pressed } => {
                if pressed {
                    let client = self.win(win).and_then(|w| w.surface().client()).map(|c| c.id());
                    if client.is_some() {
                        self.dismiss_popups(client);
                    }
                }
                self.motion(win, x, y);
                self.button(button, pressed);
                if pressed && button == BTN_RIGHT {
                    self.hint_how_to_paste();
                }
            }
            Event::Scroll { dx, dy, precise, ended } => self.scroll(dx, dy, precise, ended),
            Event::Key { code, pressed, cmd } => self.mac_key(code, pressed, cmd),
            Event::Compose(composition) => self.compose(&composition),
            Event::IbusInput(input) => self.set_ibus_input(input),
            Event::Flags { code, flags } => self.flags(code, flags),
            Event::Focus { win, focused } => self.focus(win, focused),
            Event::Resized { win } => self.resized(win),
            Event::Close { win } => {
                if let Some(t) = self.win(win).and_then(|w| w.toplevel()) {
                    t.send_close();
                }
            }
            Event::ToggleMaximize { win } => self.toggle_maximize(win),
            Event::Occlusion { win } => self.mark_dirty(win),
            Event::Scale { win } => self.scale_changed(win),
            Event::Fullscreen { win, on } => {
                if let Some(t) = self.win(win).and_then(|w| w.toplevel()) {
                    t.with_pending_state(|s| {
                        if on {
                            s.states.set(XdgState::Fullscreen);
                        } else {
                            s.states.unset(XdgState::Fullscreen);
                        }
                    });
                }
                let native = self.win(win).and_then(|w| w.native.as_ref());
                if let Some(decoration) = native.and_then(|n| n.decoration.as_ref()) {
                    decoration.set_fullscreen(on);
                }
                self.resized(win);
            }
            Event::LayoutChanged => self.follow_mac_layout(),
            Event::AppResigned => self.dismiss_popups(None),
            Event::FetchSelection(mimes) => self.fetch_selection(mimes),
            Event::SetPasteboard(content, version) => self.store_pasteboard(content, version),
            Event::AppInfoLoaded => self.app_info_loaded(),
            Event::HostName(host) => self.host_name_known(host),
            Event::Appearance(new) => self.change_appearance(new),
            Event::Disconnected(on) => self.set_disconnected(on),
            Event::Files(message) => self.handle_files(message),
            Event::FilesDropped(files, spot) => self.files_dropped(files, spot),
            Event::FilesReady(paths, spot) => self.drop_into_app(paths, spot),
            Event::DropStep => self.drop_step(),
            Event::DraggedFiles(source, paths) => self.drag_files_to_mac(source, paths),
            Event::DragCancelled => self.cancel_pointer(),
            Event::FilePromised(promise) => self.file_promised(promise),
            Event::PasteUploaded => self.paste_into_window(),
            Event::NoticeAnswered { id, confirmed } => self.notice_answered(id, confirmed),
            Event::Tick => self.timer_fired(),
            Event::Quit => self.quit(),
        }
    }

    /// Ignore input while disconnected, or it would all be sent at once after reconnecting.
    fn set_disconnected(&mut self, disconnected: bool) {
        if self.disconnected == disconnected {
            return;
        }
        if disconnected {
            self.release_all_keys();
            self.cancel_pointer();
        } else {
            self.sync_caps_lock(NSEvent::modifierFlags_class());
        }
        self.disconnected = disconnected;
        self.refresh_focus();
        let toplevels = self.windows.iter_mut().filter(|win| win.toplevel().is_some());
        for native in toplevels.filter_map(|win| win.native.as_mut()) {
            native.notice = disconnected.then(|| DisconnectedNotice::new(native));
        }
    }

    /// The first Cmd+Q asks the program to close itself; with no windows, or on a second press,
    /// just disconnect it.
    fn quit(&mut self) {
        let toplevels: Vec<_> = self.windows.iter().filter_map(|w| w.toplevel()).collect();
        if self.quitting || toplevels.is_empty() {
            self.end_program();
            std::process::exit(0);
        }
        for t in toplevels {
            t.send_close();
        }
        self.quitting = true;
    }

    /// Tells `maypipe-relay` not to keep it. Others end when the connection closes.
    fn end_program(&self) {
        const QUIT: &std::ffi::CStr = c"quit by the user"; // see session.rs there
        let handle = self.dh.backend_handle();
        let Some(client) = &self.client else { return };
        // It has to be about some object.
        let mut object = None;
        let _ = handle.with_all_objects_for(client.id(), |id| object = Some(id));
        if let Some(object) = object {
            handle.post_error(object, 0, QUIT.into());
        }
    }

    // ---- Windows ----

    fn resized(&mut self, id: u64) {
        let Some(i) = self.windows.iter().position(|w| w.id == id) else { return };
        let win = &mut self.windows[i];
        let live = win.native.as_ref().is_some_and(|n| n.view.inLiveResize());
        if live {
            // The user dragged an edge: the window no longer counts as maximized, and any
            // unfinished change is void.
            win.restore_frame = None;
            win.pending_frame = None;
        }
        // While waiting for the program to draw another size, do not replace it with the current
        // one.
        let waiting = win.pending_frame.is_some();
        if let (Some(toplevel), Some(native), false) = (win.toplevel(), &win.native, waiting) {
            let size = native.view.bounds().size;
            let size = (size.width.round() as i32, size.height.round() as i32).into();
            let maximized = !live && (win.restore_frame.is_some() || native.window.isZoomed());
            toplevel.with_pending_state(|s| {
                s.size = Some(size);
                for (state, on) in [(XdgState::Resizing, live), (XdgState::Maximized, maximized)] {
                    if on {
                        s.states.set(state);
                    } else {
                        s.states.unset(state);
                    }
                }
            });
            toplevel.send_pending_configure();
        }
        // Redraw the old picture at the new size right away so that the border fits the content,
        // and swap when the new picture arrives.
        self.draw(i, true);
    }

    fn focus(&mut self, id: u64, focused: bool) {
        if let Some(t) = self.win(id).and_then(|w| w.toplevel()) {
            t.with_pending_state(|s| {
                if focused {
                    s.states.set(XdgState::Activated);
                } else {
                    s.states.unset(XdgState::Activated);
                }
            });
            t.send_pending_configure();
        }
        if focused {
            if self.key_window != Some(id) {
                // menus left open by another window must not keep the keyboard
                self.dismiss_popups(None);
            }
            self.key_window = Some(id);
            self.sync_caps_lock(NSEvent::modifierFlags_class());
            self.update_dock();
            self.offer_pasteboard();
            self.user_is_back();
        } else {
            self.release_all_keys();
            if self.key_window == Some(id) {
                self.key_window = None;
            }
        }
        self.refresh_focus();
        self.update_progress();
    }

    // ---- Mouse ----

    fn motion(&mut self, id: u64, x: f64, y: f64) {
        // Outside of any window the drag is over nothing, but positions still count from the window
        // it started in, as the icon has to follow.
        let hit = if self.drag.is_some() { self.window_under_drag(id, x, y) } else { Some((id, x, y)) };
        if hit.is_none() {
            self.dragged_out(id);
        }
        let (id, x, y) = hit.unwrap_or((id, x, y));
        let Some(win) = self.win(id) else { return };
        let location: Point<f64, Logical> = Point::from((x, y)) + win.geo.loc.to_f64();
        let under = under_from_surface_tree(win.surface(), location, (0, 0), WindowSurfaceType::ALL)
            .filter(|_| hit.is_some())
            .map(|(s, loc)| (s, loc.to_f64()));
        let event = MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time: self.now_ms() };
        self.pointer_window = Some(id);
        let pointer = self.pointer();
        pointer.motion(self, under, &event);
        pointer.frame(self);
        self.move_drag_icon();
    }

    fn leave(&mut self, id: u64) {
        // When moving into a menu, its enter event may arrive before the original window's leave
        // event.
        if self.pointer_window != Some(id) {
            return;
        }
        let pointer = self.pointer();
        // While dragging, leaving the window still belongs to the original surface; Smithay's grab
        // handles this.
        if !pointer.is_grabbed() {
            let location = pointer.current_location();
            let event = MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time: self.now_ms() };
            pointer.motion(self, None, &event);
            pointer.frame(self);
        }
    }

    fn button(&mut self, button: u32, pressed: bool) {
        let was_pressed = self.pressed_buttons.contains(&button);
        if pressed {
            // If the window closes while a button is down, no release event arrives. Send one here,
            // or the remote side would think it is still held.
            if was_pressed {
                self.button(button, false);
            }
            self.pressed_buttons.push(button);
            self.offer_pasteboard(); // maybe to paste from a menu
        } else if was_pressed {
            self.pressed_buttons.retain(|b| *b != button);
        } else {
            return;
        }
        let pointer = self.pointer();
        let event = ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: self.now_ms(),
            button,
            state: if pressed { ButtonState::Pressed } else { ButtonState::Released },
        };
        pointer.button(self, &event);
        pointer.frame(self);
    }

    /// The system took over the mouse and will not report its release, so finish up for it here.
    pub fn cancel_pointer(&mut self) {
        let pointer = self.pointer();
        let (serial, time) = (SERIAL_COUNTER.next_serial(), self.now_ms());
        let location = pointer.current_location();
        pointer.unset_grab(self, serial, time);
        pointer.motion(self, None, &MotionEvent { location, serial, time });
        pointer.frame(self);
        for button in self.pressed_buttons.clone() {
            self.button(button, false);
        }
    }

    fn scroll(&mut self, dx: f64, dy: f64, precise: bool, ended: bool) {
        let pointer = self.pointer();
        let source = if precise { AxisSource::Finger } else { AxisSource::Wheel };
        let speed = self.trackpad_speed();
        let mut frame = AxisFrame::new(self.now_ms()).source(source);
        for (axis, delta) in [(Axis::Horizontal, -dx), (Axis::Vertical, -dy)] {
            if delta != 0.0 {
                if precise {
                    frame = frame.value(axis, delta * speed);
                } else {
                    // A regular wheel: one notch is about 15 logical pixels, or 120 high-resolution
                    // units.
                    frame = frame.value(axis, delta * 15.0).v120(axis, (delta * 120.0).round() as i32);
                }
            } else if precise && ended {
                frame = frame.stop(axis);
            }
        }
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// How many units to send to the remote side per point of trackpad movement.
    fn trackpad_speed(&self) -> f64 {
        // Terminals mostly scroll as told. Most other programs treat 10 units as a wheel notch and
        // move 50 to 120 points, so scale down.
        let base = if self.in_terminal(self.pointer_window) { 1.0 } else { 0.2 };
        base * self.config.scroll.trackpad_speed
    }

    // ---- Keyboard ----

    fn key(&mut self, evdev: u32, pressed: bool) {
        let keyboard = self.keyboard();
        // XKB key code = evdev + 8
        let code = (evdev + 8).into();
        // Do not send repeated presses, or releases of keys that were not pressed.
        if keyboard.pressed_keys().contains(&code) == pressed {
            return;
        }
        let state = if pressed { KeyState::Pressed } else { KeyState::Released };
        let time = self.now_ms();
        keyboard.input::<(), _>(self, code, state, SERIAL_COUNTER.next_serial(), time, |_, _, _| {
            FilterResult::Forward
        });
    }

    /// Makes the remote side use the Mac's keyboard layout, unless the user chose one with an
    /// environment variable.
    pub fn follow_mac_layout(&mut self) {
        let Some(layout) = Layout::current() else {
            tracing::warn!("failed to read the Mac keyboard layout; the remote side keeps the previous one");
            return;
        };
        // Switching input methods ends up here too, but the layout underneath usually stays the
        // same.
        if self.layout.as_ref().is_some_and(|old| old.keymap == layout.keymap) {
            return;
        }
        let keymap = layout.keymap.clone();
        self.layout = Some(layout);
        if std::env::var_os("XKB_DEFAULT_LAYOUT").is_some() {
            return;
        }
        self.release_all_keys();
        if let Err(err) = self.keyboard().set_keymap_from_string(self, keymap) {
            tracing::warn!("failed to apply the keyboard layout: {err}");
        }
        self.sync_caps_lock(NSEvent::modifierFlags_class());
    }

    /// `cmd` is the character this key stands for while Cmd is held.
    fn mac_key(&mut self, code: u16, pressed: bool, cmd: Option<char>) {
        let Some(evdev) = to_evdev(code) else { return };
        if pressed && cmd.is_some_and(|c| self.cmd_shortcut(c)) {
            return;
        }
        // Ctrl+V works too, as is usual on Linux; in terminals it does not paste.
        let ctrl_v = pressed && self.keyboard().modifier_state().ctrl && Some(evdev) == self.evdev_for('v');
        if ctrl_v && !self.in_terminal(self.key_window) && self.paste_files_first() {
            return;
        }
        self.key(evdev, pressed);
    }

    fn evdev_for(&self, c: char) -> Option<u32> {
        self.layout.as_ref()?.key_for(c).and_then(to_evdev)
    }

    /// Cmd+C, Cmd+V and so on become Ctrl, as Mac users expect. In terminals Ctrl+C interrupts, so
    /// use Ctrl+Shift.
    fn cmd_shortcut(&mut self, c: char) -> bool {
        let terminal = self.in_terminal(self.key_window);
        let allowed = if terminal { "cv" } else { "acvxz" };
        if !allowed.contains(c) {
            return false;
        }
        if c == 'v' && self.paste_files_first() {
            return true;
        }
        self.send_shortcut(c)
    }

    /// Presses Ctrl plus `c` for the user, or Ctrl+Shift in terminals.
    fn send_shortcut(&mut self, c: char) -> bool {
        let Some(key) = self.evdev_for(c) else { return false };
        let terminal = self.in_terminal(self.key_window);
        self.key(LEFTMETA, false);
        self.key(RIGHTMETA, false);
        self.key(LEFTCTRL, true);
        if terminal {
            self.key(LEFTSHIFT, true);
        }
        self.key(key, true);
        self.key(key, false);
        if terminal {
            self.key(LEFTSHIFT, false);
        }
        self.key(LEFTCTRL, false);
        true
    }

    fn flags(&mut self, code: u16, flags: NSEventModifierFlags) {
        let Some(evdev) = to_evdev(code) else { return };
        if evdev == CAPSLOCK {
            self.sync_caps_lock(flags);
            return;
        }
        let Some(mask) = modifier_device_mask(code) else { return };
        let pressed = flags.0 & mask != 0;
        if pressed {
            // maybe to paste; screenshots and the like change the clipboard without switching
            // windows
            self.offer_pasteboard();
        }
        if !pressed && (evdev == LEFTMETA || evdev == RIGHTMETA) {
            // The system does not report other keys being released while Cmd is held. Release them
            // here, or they would repeat forever on the remote side.
            self.release_non_modifiers();
        }
        self.key(evdev, pressed);
    }

    /// Go by the Mac's Caps Lock state instead of forwarding the key: many people use Caps Lock to
    /// switch input methods, and it does not lock capitals then.
    fn sync_caps_lock(&mut self, flags: NSEventModifierFlags) {
        let on = flags.contains(NSEventModifierFlags::CapsLock);
        if self.keyboard().modifier_state().caps_lock != on {
            self.key(CAPSLOCK, true);
            self.key(CAPSLOCK, false);
        }
    }

    fn release_non_modifiers(&mut self) {
        let keyboard = self.keyboard();
        for code in keyboard.pressed_keys() {
            let evdev = code.raw() - 8;
            if !is_modifier(evdev) {
                self.key(evdev, false);
            }
        }
    }

    fn in_terminal(&self, window: Option<u64>) -> bool {
        window.and_then(|id| self.win(id)).is_some_and(|w| is_terminal(&app_id_of(w.surface())))
    }

    fn release_all_keys(&mut self) {
        let keyboard = self.keyboard();
        for code in keyboard.pressed_keys() {
            self.key(code.raw() - 8, false);
        }
    }
}

fn is_terminal(app_id: &str) -> bool {
    let id = app_id.to_lowercase();
    ["term", "foot", "kitty", "alacritty", "ghostty", "konsole", "kgx", "console", "ptyxis", "tilix"]
        .iter()
        .any(|t| id.contains(t))
}
