//! 把 Mac 的输入和窗口事件转成 Wayland 事件。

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

/// evdev 的编号
pub const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

fn is_mouse(event: &Event) -> bool {
    matches!(event, Event::Motion { .. } | Event::Leave { .. } | Event::Button { .. } | Event::Scroll { .. })
}

/// 不含窗口操作和退出，断线时它们仍然有效。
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

    /// 断线期间不接受输入，否则重连后会一下子全发出去。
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

    /// 第一次 Cmd+Q 请程序自行关闭；没有窗口或再按一次，就直接断开这个程序。
    fn quit(&mut self) {
        let toplevels: Vec<_> = self.windows.iter().filter_map(|w| w.toplevel()).collect();
        if self.quitting || toplevels.is_empty() {
            std::process::exit(0);
        }
        for t in toplevels {
            t.send_close();
        }
        self.quitting = true;
    }

    // ---- 窗口 ----

    fn resized(&mut self, id: u64) {
        let Some(i) = self.windows.iter().position(|w| w.id == id) else { return };
        let win = &mut self.windows[i];
        let live = win.native.as_ref().is_some_and(|n| n.view.inLiveResize());
        if live {
            // 用户手动拖了边框：不再算最大化，还没完成的切换也作废。
            win.restore_frame = None;
            win.pending_frame = None;
        }
        // 正在等程序画好另一个尺寸时，不能用当前尺寸盖掉它。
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
        // 立刻按新尺寸重画旧画面，边框和内容才贴合；新画面到了再换。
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
                self.dismiss_popups(None); // 别的窗口留下的菜单，不能继续占着键盘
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

    // ---- 鼠标 ----

    fn motion(&mut self, id: u64, x: f64, y: f64) {
        // 拖到窗口外面时不算在任何窗口上，但仍按起点窗口记位置，图标要跟着走。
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
        // 移进菜单时，菜单的进入可能先于原窗口的离开到达。
        if self.pointer_window != Some(id) {
            return;
        }
        let pointer = self.pointer();
        // 拖拽中移出窗口仍归原 surface，Smithay 的抓取会处理。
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
            // 按下之后窗口就关掉的话，收不到松开事件，这里补上，否则远端会以为一直按着。
            if was_pressed {
                self.button(button, false);
            }
            self.pressed_buttons.push(button);
            self.offer_pasteboard(); // 可能是要用菜单粘贴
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

    /// 系统接管了鼠标，之后收不到松开事件，这里替它收尾。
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
                    // 普通滚轮：一格约等于 15 个逻辑像素、120 个高精度单位。
                    frame = frame.value(axis, delta * 15.0).v120(axis, (delta * 120.0).round() as i32);
                }
            } else if precise && ended {
                frame = frame.stop(axis);
            }
        }
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// 触控板滑一个点，发给远端多少单位。
    fn trackpad_speed(&self) -> f64 {
        // 终端大多按原样滚动；其他程序大多把 10 个单位当成滚轮一格，会走 50 到 120 个点，要缩小。
        let base = if self.in_terminal(self.pointer_window) { 1.0 } else { 0.2 };
        base * self.config.scroll.trackpad_speed
    }

    // ---- 键盘 ----

    fn key(&mut self, evdev: u32, pressed: bool) {
        let keyboard = self.keyboard();
        // XKB 键码 = evdev + 8
        let code = (evdev + 8).into();
        // 重复按下或没按过就松开的，都不发。
        if keyboard.pressed_keys().contains(&code) == pressed {
            return;
        }
        let state = if pressed { KeyState::Pressed } else { KeyState::Released };
        let time = self.now_ms();
        keyboard.input::<(), _>(self, code, state, SERIAL_COUNTER.next_serial(), time, |_, _, _| {
            FilterResult::Forward
        });
    }

    /// 让远端使用和 Mac 一样的键盘布局；用户用环境变量指定了布局时不干预。
    pub fn follow_mac_layout(&mut self) {
        let Some(layout) = Layout::current() else {
            tracing::warn!("读取 Mac 键盘布局失败，远端沿用之前的布局");
            return;
        };
        // 切换输入法也会走到这里，但底下的键盘布局通常没变。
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
            tracing::warn!("应用键盘布局失败: {err}");
        }
        self.sync_caps_lock(NSEvent::modifierFlags_class());
    }

    /// `cmd` 是按住 Cmd 时这个键对应的字符。
    fn mac_key(&mut self, code: u16, pressed: bool, cmd: Option<char>) {
        let Some(evdev) = to_evdev(code) else { return };
        if pressed && cmd.is_some_and(|c| self.cmd_shortcut(c)) {
            return;
        }
        // 照 Linux 的习惯按 Ctrl+V 也行；终端里它不是粘贴。
        let ctrl_v = pressed && self.keyboard().modifier_state().ctrl && Some(evdev) == self.evdev_for('v');
        if ctrl_v && !self.in_terminal(self.key_window) && self.paste_files_first() {
            return;
        }
        self.key(evdev, pressed);
    }

    fn evdev_for(&self, c: char) -> Option<u32> {
        self.layout.as_ref()?.key_for(c).and_then(to_evdev)
    }

    /// Cmd+C/V 等按 Mac 习惯转成 Ctrl；终端里 Ctrl+C 是中断，改用 Ctrl+Shift。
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

    /// 替用户按下 Ctrl 加 `c`，终端里是 Ctrl+Shift。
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
            self.offer_pasteboard(); // 可能是要粘贴；截图之类不切换窗口也会改变剪贴板
        }
        if !pressed && (evdev == LEFTMETA || evdev == RIGHTMETA) {
            // 按住 Cmd 时系统不发其他键的松开事件，这里补上，否则远端会一直重复。
            self.release_non_modifiers();
        }
        self.key(evdev, pressed);
    }

    /// 以 Mac 的大写锁定状态为准，而不是转发按键：很多人用 Caps Lock 切输入法，那时它并不锁定大写。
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
