//! compositor 状态：接 Smithay 的协议回调，维护 surface 与 Mac 窗口的对应关系。

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;
use objc2_app_kit::NSEvent;
use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID};
use objc2_foundation::{NSPoint, NSRect, NSString};
use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    delegate_compositor, delegate_cursor_shape, delegate_output, delegate_seat, delegate_shm,
    delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
    desktop::utils::send_frames_surface_tree,
    input::{
        keyboard::{KeyboardHandle, XkbConfig},
        pointer::{CursorImageStatus, PointerHandle},
        Seat, SeatHandler, SeatState,
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        wayland_protocols::{
            wp::text_input::zv3::server::zwp_text_input_manager_v3::ZwpTextInputManagerV3,
            xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
        },
        wayland_server::{
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::{
                wl_buffer::WlBuffer, wl_output::WlOutput, wl_seat::WlSeat, wl_shm, wl_surface::WlSurface,
            },
            Client, DisplayHandle, Resource,
        },
    },
    utils::{Logical, Point, Serial, Transform, SERIAL_COUNTER},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            get_parent, is_sync_subsurface, CompositorClientState, CompositorHandler, CompositorState,
        },
        cursor_shape::CursorShapeManagerState,
        output::{OutputHandler, OutputManagerState},
        selection::data_device::{set_data_device_focus, DataDeviceState},
        shell::xdg::{
            decoration::{XdgDecorationHandler, XdgDecorationState},
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
        },
        shm::{ShmHandler, ShmState},
        tablet_manager::TabletSeatHandler,
        viewporter::ViewporterState,
    },
};

use crate::{
    config::Config,
    input::files::Files,
    input::{layout::Layout, text_input::TextInputs},
    mac::{
        dock::Dock,
        drag::DragIcon,
        metal::{Frame, Renderer},
        ui::{self, Event},
        window::{popup_frame, title_of, Role, Win},
    },
};

#[derive(Default)]
pub struct ClientState {
    compositor: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _id: ClientId) {}
    fn disconnected(&self, _id: ClientId, reason: DisconnectReason) {
        match reason {
            DisconnectReason::ConnectionClosed => tracing::debug!("客户端断开"),
            // 窗口会突然消失，得让用户知道原因。
            DisconnectReason::ProtocolError(err) => tracing::error!("程序违反协议，已断开: {err}"),
        }
        std::process::exit(0);
    }
}

pub struct App {
    pub dh: DisplayHandle,
    pub mtm: MainThreadMarker,
    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    shm_state: ShmState,
    seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    pub seat: Seat<Self>,
    pub output: Output,
    pub renderer: Renderer,
    pub windows: Vec<Win>,
    /// 各个标题的窗口关闭时的位置，见 [`App::close_window`]
    pub closed_frames: HashMap<String, NSRect>,
    pub next_id: u64,
    /// 当前拿着键盘焦点的 Mac 窗口。
    pub key_window: Option<u64>,
    pub pointer_window: Option<u64>,
    /// 远端以为还按着的鼠标键。
    pub pressed_buttons: Vec<u32>,
    pub cursor: CursorImageStatus,
    /// 远端程序正在拖东西，不一定有图标
    pub dragging: bool,
    pub drag_icon: Option<DragIcon>,
    pub pasteboard_seen: isize,
    /// 最后一次由我们写入时的版本
    pub pasteboard_written: isize,
    /// 远端程序第几次复制
    pub remote_copies: u32,
    pub files: Files,
    pub layout: Option<Layout>,
    pub dock: Dock,
    pub config: Config,
    /// 远端主机名，问到之后才有。
    pub host_name: Option<String>,
    /// 和远端断开了，正在重连
    pub disconnected: bool,
    pub text_inputs: TextInputs,
    pub quitting: bool,
    start: Instant,
    last_tick: Instant,
    frame_interval: Duration,
    needs_tick: bool,
    timer_pending: bool,
}

impl App {
    pub fn new(
        dh: &DisplayHandle,
        mtm: MainThreadMarker,
        dock: Dock,
        config: Config,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // 这里不能用 NSScreen 和键盘布局接口：它们会提前以旧文件名登记本进程，见 `start_app_kit`。
        let screen = CGDisplayCopyDisplayMode(CGMainDisplayID()).ok_or("没有可用的显示器")?;
        let screen = Some(&*screen);
        let points = (CGDisplayMode::width(screen) as i32, CGDisplayMode::height(screen) as i32);
        let scale = config.display.remote_scale(CGDisplayMode::pixel_width(screen) as f64 / points.0 as f64);
        // 有的显示器报告 0，表示没有固定刷新率。
        let hz = Some(CGDisplayMode::refresh_rate(screen)).filter(|&hz| hz >= 30.0).unwrap_or(60.0);

        let output = Output::new(
            "macOS".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::None,
                make: "Apple".into(),
                model: "maypipe".into(),
            },
        );
        let mode = Mode { size: (points.0 * scale, points.1 * scale).into(), refresh: (hz * 1000.0) as i32 };
        output.set_preferred(mode);
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(scale)),
            Some((0, 0).into()),
        );
        output.create_global::<Self>(dh);
        OutputManagerState::new_with_xdg_output::<Self>(dh);
        XdgDecorationState::new::<Self>(dh);
        ViewporterState::new::<Self>(dh);
        CursorShapeManagerState::new::<Self>(dh);
        dh.create_global::<Self, ZwpTextInputManagerV3, _>(1, ());

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(dh, "seat0");
        let delay = (NSEvent::keyRepeatDelay() * 1000.0).round() as i32;
        let rate = (1.0 / NSEvent::keyRepeatInterval().max(0.01)).round() as i32;
        seat.add_keyboard(XkbConfig::default(), delay, rate).map_err(|e| format!("加载键盘布局失败: {e}"))?;
        seat.add_pointer();

        let now = Instant::now();
        Ok(Self {
            dh: dh.clone(),
            mtm,
            compositor_state: CompositorState::new_v6::<Self>(dh),
            xdg_shell_state: XdgShellState::new::<Self>(dh),
            shm_state: ShmState::new::<Self>(dh, [wl_shm::Format::Abgr8888, wl_shm::Format::Xbgr8888]),
            seat_state,
            data_device_state: DataDeviceState::new::<Self>(dh),
            seat,
            output,
            renderer: Renderer::new()?,
            windows: Vec::new(),
            closed_frames: HashMap::new(),
            next_id: 1,
            key_window: None,
            pointer_window: None,
            pressed_buttons: Vec::new(),
            cursor: CursorImageStatus::default_named(),
            dragging: false,
            drag_icon: None,
            pasteboard_seen: -1,
            pasteboard_written: -1,
            remote_copies: 0,
            layout: None,
            dock,
            config,
            host_name: None,
            disconnected: false,
            files: Files::default(),
            text_inputs: TextInputs::default(),
            quitting: false,
            start: now,
            last_tick: now,
            frame_interval: Duration::from_secs_f64(1.0 / hz),
            needs_tick: false,
            timer_pending: false,
        })
    }

    pub fn keyboard(&self) -> KeyboardHandle<Self> {
        self.seat.get_keyboard().expect("启动时已添加键盘")
    }

    pub fn pointer(&self) -> PointerHandle<Self> {
        self.seat.get_pointer().expect("启动时已添加鼠标")
    }

    pub fn now_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    // ---- 画面节奏 ----

    pub fn request_tick(&mut self) {
        self.needs_tick = true;
    }

    pub fn mark_dirty(&mut self, id: u64) {
        if let Some(win) = self.windows.iter_mut().find(|w| w.id == id) {
            win.dirty = true;
        }
        self.needs_tick = true;
    }

    /// 离上一帧够久就立刻画（打字延迟最低），否则等到下一个刷新周期。
    pub fn maybe_tick(&mut self) {
        if !self.needs_tick {
            return;
        }
        if self.last_tick.elapsed() >= self.frame_interval {
            self.tick();
        }
        // 刚画完又需要画，说明有窗口没画成，同样等下一个周期重试。
        if self.needs_tick && !self.timer_pending {
            self.timer_pending = true;
            let wait = self.frame_interval.saturating_sub(self.last_tick.elapsed()).as_nanos() as i64;
            let _ = DispatchQueue::main().after(DispatchTime::NOW.time(wait), || ui::post(Event::Tick));
        }
    }

    pub fn timer_fired(&mut self) {
        self.timer_pending = false;
    }

    fn tick(&mut self) {
        self.needs_tick = false;
        self.last_tick = Instant::now();
        let time = self.start.elapsed();
        let output = self.output.clone();
        // 先催下一帧再画：画一帧要好几毫秒，让远端在这段时间里就开始准备，滚动更快。
        // 看不见的窗口不画也不催，远端会自己停下来，省流量。
        let shown: Vec<usize> = (0..self.windows.len())
            .filter(|&i| self.windows[i].native.is_none() || self.windows[i].visible())
            .collect();
        for &i in &shown {
            send_frames_surface_tree(self.windows[i].surface(), &output, time, None, |_, _| {
                Some(output.clone())
            });
        }
        if let CursorImageStatus::Surface(s) = &self.cursor {
            send_frames_surface_tree(s, &output, time, None, |_, _| Some(output.clone()));
        }
        if let Some(icon) = &self.drag_icon {
            send_frames_surface_tree(&icon.surface, &output, time, None, |_, _| Some(output.clone()));
        }
        if let Err(err) = self.dh.flush_clients() {
            tracing::warn!("发送画面回执失败: {err}");
        }
        for i in shown {
            if self.windows[i].dirty {
                self.draw(i, false);
            }
        }
        self.draw_drag_icon();
    }

    /// `with_resize`：窗口尺寸刚变，画面要和新边框在同一帧上屏。
    pub fn draw(&mut self, i: usize, with_resize: bool) {
        let win = &mut self.windows[i];
        let Some(native) = &win.native else { return };
        let size = native.view.bounds().size;
        let frame = Frame {
            origin: win.geo.loc,
            size: (size.width, size.height),
            scale: native.window.backingScaleFactor(),
            with_transaction: with_resize,
        };
        let surface = win.surface().clone();
        let done = self.renderer.render(&native.layer, &surface, &frame);
        self.windows[i].dirty = !done;
        if !done {
            self.needs_tick = true;
        }
    }

    // ---- 焦点 ----

    /// 键盘焦点：最上层的抓取式弹窗优先，否则是当前 Mac 窗口。断线期间没有焦点。
    pub fn refresh_focus(&mut self) {
        let focus = self.key_window.filter(|_| !self.disconnected).and_then(|key| {
            self.windows
                .iter()
                .rev()
                .find(|w| w.grabbed && w.native.is_some())
                .or_else(|| self.win(key))
                .map(|w| w.surface().clone())
        });
        let keyboard = self.keyboard();
        if keyboard.current_focus() != focus {
            // 输入法焦点要先到：Chrome 一得到键盘焦点就上报光标位置，那时没有输入法焦点就丢掉，也不再补报。
            self.focus_text_input(focus.as_ref());
            keyboard.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
    }

    /// 关掉所有抓取式弹窗，后开的先关（协议要求）。`except` 是刚被点击的客户端。
    pub fn dismiss_popups(&mut self, except: Option<ClientId>) {
        for win in self.windows.iter().rev().filter(|w| w.grabbed) {
            let client = win.surface().client().map(|c| c.id());
            if except.is_none() || client != except {
                if let Role::Popup(popup) = &win.role {
                    popup.send_popup_done();
                }
            }
        }
    }
}

// ---- 协议回调 ----

impl CompositorHandler for App {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().expect("每个客户端都带 ClientState").compositor
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        if is_sync_subsurface(surface) {
            return; // 等父 surface 提交时一起生效
        }
        self.request_tick();
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        if matches!(&self.cursor, CursorImageStatus::Surface(s) if *s == root) {
            self.apply_cursor();
            return;
        }
        if let Some(icon) = self.drag_icon.as_mut().filter(|icon| icon.surface == root) {
            icon.committed();
            return;
        }
        let Some(i) = self.index_of(&root) else { return };

        match &self.windows[i].role {
            Role::Toplevel(t) if !t.is_initial_configure_sent() => {
                let toplevel = t.clone();
                self.set_initial_size(i);
                toplevel.send_configure();
                return;
            }
            Role::Popup(p) if !p.is_initial_configure_sent() => {
                if let Err(err) = p.send_configure() {
                    tracing::warn!("弹窗 configure 失败: {err}");
                }
                return;
            }
            _ => {}
        }

        let has_buffer = with_renderer_surface_state(&root, |s| s.buffer().is_some()).unwrap_or(false);
        if has_buffer {
            self.sync_window(i);
            if self.windows[i].grabbed {
                self.refresh_focus();
            }
        } else {
            self.close_window(i);
        }
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.renderer.forget(&surface.id());
        self.drag_icon.take_if(|icon| icon.surface == *surface);
        if matches!(&self.cursor, CursorImageStatus::Surface(s) if s == surface) {
            self.cursor = CursorImageStatus::default_named();
            self.apply_cursor();
        }
    }
}

impl XdgShellHandler for App {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.add(Role::Toplevel(surface));
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.remove(surface.wl_surface());
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        self.place_popup(&surface, positioner);
        self.add(Role::Popup(surface));
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        self.remove(surface.wl_surface());
    }

    fn grab(&mut self, surface: PopupSurface, _seat: WlSeat, _serial: Serial) {
        if let Some(i) = self.index_of(surface.wl_surface()) {
            self.windows[i].grabbed = true;
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        self.place_popup(&surface, positioner);
        surface.send_repositioned(token);
        let (loc, size) = surface.with_pending_state(|s| (s.geometry.loc, s.geometry.size));
        let parent = surface.get_parent_surface().and_then(|p| self.index_of(&p));
        if let (Some(i), Some(p)) = (self.index_of(surface.wl_surface()), parent) {
            if let (Some(native), Some(parent)) = (&self.windows[i].native, &self.windows[p].native) {
                native.window.setFrame_display(popup_frame(parent, loc, size), true);
            }
            self.windows[i].dirty = true;
        }
    }

    fn app_id_changed(&mut self, _surface: ToplevelSurface) {
        self.update_dock();
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.index_of(surface.wl_surface()) {
            if let Some(native) = &self.windows[i].native {
                native.window.setTitle(&NSString::from_str(&title_of(surface.wl_surface())));
            }
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, _seat: WlSeat, _serial: Serial) {
        let Some(i) = self.index_of(surface.wl_surface()) else { return };
        self.cancel_pointer();
        if let (Some(native), Some(event)) = (&self.windows[i].native, ui::last_mouse_down()) {
            native.window.performWindowDragWithEvent(&event);
        }
    }

    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        _seat: WlSeat,
        _serial: Serial,
        at: Point<i32, Logical>,
    ) {
        self.cancel_pointer();
        let Some(win) = self.index_of(surface.wl_surface()).map(|i| &self.windows[i]) else { return };
        if let Some(native) = &win.native {
            let at = at - win.geo.loc; // 协议给的是 surface 坐标，视图从 geometry 的左上角开始
            ui::pop_up_window_menu(&native.view, NSPoint::new(at.x as f64, at.y as f64));
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.maximize(&surface, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.maximize(&surface, false);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        self.fullscreen(&surface, true);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.fullscreen(&surface, false);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(i) = self.index_of(surface.wl_surface()) {
            if let Some(native) = &self.windows[i].native {
                native.window.miniaturize(None);
            }
        }
    }
}

impl XdgDecorationHandler for App {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.set_decoration(&toplevel, DecorationMode::ServerSide);
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        self.set_decoration(&toplevel, mode);
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.set_decoration(&toplevel, DecorationMode::ServerSide);
    }
}

impl SeatHandler for App {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let client = focused.and_then(|s| s.client());
        set_data_device_focus(&self.dh, seat, client);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor = image;
        self.apply_cursor();
    }
}

impl ShmHandler for App {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl BufferHandler for App {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl OutputHandler for App {}
impl TabletSeatHandler for App {}

delegate_compositor!(App);
delegate_shm!(App);
delegate_xdg_shell!(App);
delegate_xdg_decoration!(App);
delegate_seat!(App);
delegate_output!(App);
delegate_viewporter!(App);
delegate_cursor_shape!(App);
