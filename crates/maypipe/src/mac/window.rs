//! Maps surfaces to Mac windows: creating them, syncing sizes and placing popups.

use objc2::{rc::Retained, runtime::ProtocolObject, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::{NSIntersectsRect, NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::CAMetalLayer;
use smithay::{
    desktop::utils::{bbox_from_surface_tree, with_surfaces_surface_tree},
    output::Scale,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, Rectangle, Size, Transform},
    wayland::{
        compositor::{send_surface_state, with_states},
        shell::xdg::{
            PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgToplevelSurfaceData,
            XdgToplevelSurfaceRoleAttributes,
        },
    },
};

use crate::{
    mac::{
        decoration::{Decoration, DisconnectedNotice},
        ui::{self, WaylandView, WindowDelegate},
    },
    wayland::state::App,
};

pub enum Role {
    Toplevel(ToplevelSurface),
    Popup(PopupSurface),
}

/// The Mac objects, created when the first picture arrives.
pub struct Native {
    pub window: Retained<NSWindow>,
    pub view: Retained<WaylandView>,
    pub layer: Retained<CAMetalLayer>,
    pub decoration: Option<Decoration>,
    pub notice: Option<DisconnectedNotice>,
    _delegate: Retained<WindowDelegate>,
}

pub struct Win {
    pub id: u64,
    pub role: Role,
    pub native: Option<Native>,
    /// xdg window geometry: the part of the surface that is really the window, without shadows
    /// drawn by the client.
    pub geo: Rectangle<i32, Logical>,
    /// Uses the Mac title bar; false means the program draws its own (GTK and the like).
    pub ssd: bool,
    pub grabbed: bool,
    pub dirty: bool,
    /// The window position to switch to once the program has drawn the new size, see
    /// [`App::maximize`].
    pub pending_frame: Option<NSRect>,
    /// The position before maximizing; set while the window is maximized at the program's request.
    pub restore_frame: Option<NSRect>,
}

impl Win {
    pub fn surface(&self) -> &WlSurface {
        match &self.role {
            Role::Toplevel(t) => t.wl_surface(),
            Role::Popup(p) => p.wl_surface(),
        }
    }

    pub fn toplevel(&self) -> Option<&ToplevelSurface> {
        match &self.role {
            Role::Toplevel(t) => Some(t),
            Role::Popup(_) => None,
        }
    }

    /// The window style of a toplevel. If the program draws its own title bar, the content fills
    /// the whole window.
    fn style(&self) -> NSWindowStyleMask {
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        if self.ssd {
            style
        } else {
            style | NSWindowStyleMask::FullSizeContentView
        }
    }

    pub fn visible(&self) -> bool {
        self.native
            .as_ref()
            .is_some_and(|n| n.window.occlusionState().contains(NSWindowOcclusionState::Visible))
    }
}

impl App {
    pub fn win(&self, id: u64) -> Option<&Win> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub fn index_of(&self, surface: &WlSurface) -> Option<usize> {
        self.windows.iter().position(|w| w.surface() == surface)
    }

    pub fn add(&mut self, role: Role) {
        let id = self.next_id;
        self.next_id += 1;
        self.windows.push(Win {
            id,
            role,
            native: None,
            geo: Rectangle::default(),
            ssd: false,
            grabbed: false,
            dirty: false,
            pending_frame: None,
            restore_frame: None,
        });
    }

    pub fn remove(&mut self, surface: &WlSurface) {
        let Some(i) = self.index_of(surface) else { return };
        self.close_window(i);
        let win = self.windows.remove(i);
        if self.key_window == Some(win.id) {
            self.key_window = None;
        }
        self.refresh_focus();
    }

    /// Closes the Mac window and remembers where it was: a program coming back from the tray
    /// creates a new window, which should go to the same place.
    pub fn close_window(&mut self, i: usize) {
        let Some(native) = self.windows[i].native.take() else { return };
        let window = &native.window;
        if self.windows[i].toplevel().is_some() {
            self.closed_frames.insert(window.title().to_string(), window.frame());
        }
        window.setDelegate(None);
        if let Some(parent) = window.parentWindow() {
            parent.removeChildWindow(window);
        }
        window.orderOut(None);
        window.close();
    }

    /// Where a window with the same title and size was when it last closed. Used only once, so that
    /// several windows do not stack up.
    fn closed_origin(&mut self, window: &NSWindow) -> Option<NSPoint> {
        let frame = self.closed_frames.remove(&window.title().to_string())?;
        // That display may have been unplugged
        let on_screen = NSScreen::screens(self.mtm).iter().any(|s| NSIntersectsRect(s.visibleFrame(), frame));
        (on_screen && frame.size == window.frame().size).then_some(frame.origin)
    }

    pub fn native_of(&self, surface: &WlSurface) -> Option<&Native> {
        self.windows[self.index_of(surface)?].native.as_ref()
    }

    fn popup_parent(&self, popup: &PopupSurface) -> Option<&Native> {
        self.native_of(&popup.get_parent_surface()?)
    }

    /// Updates the Mac window after a commit: creates it with the first picture, then keeps its
    /// size in sync.
    pub fn sync_window(&mut self, i: usize) {
        let surface = self.windows[i].surface().clone();
        let geo = with_states(&surface, |states| {
            states.cached_state.get::<SurfaceCachedState>().current().geometry
        });
        let geo = geo
            .filter(|g| g.size.w > 0 && g.size.h > 0)
            .unwrap_or_else(|| bbox_from_surface_tree(&surface, (0, 0)));
        if geo.size.w <= 0 || geo.size.h <= 0 {
            return;
        }
        self.windows[i].geo = geo;
        self.windows[i].dirty = true;

        let is_toplevel = self.windows[i].toplevel().is_some();
        if self.windows[i].native.is_none() {
            if is_toplevel {
                self.map_toplevel(i);
            } else {
                self.map_popup(i);
            }
        }

        self.send_scale(&surface);

        if is_toplevel {
            self.fit_toplevel(i);
        } else {
            self.fit_popup(i);
        }
    }

    fn fit_toplevel(&mut self, i: usize) {
        let win = &self.windows[i];
        let (Role::Toplevel(toplevel), Some(native)) = (&win.role, &win.native) else { return };
        let size = win.geo.size;

        let (min, max) = with_states(win.surface(), |states| {
            let mut guard = states.cached_state.get::<SurfaceCachedState>();
            (guard.current().min_size, guard.current().max_size)
        });
        // In the protocol, 0 means unlimited.
        let bound = |v: i32, none: f64| if v > 0 { v as f64 } else { none };
        native.window.setContentMinSize(NSSize::new(bound(min.w, 1.0), bound(min.h, 1.0)));
        native.window.setContentMaxSize(NSSize::new(bound(max.w, 1e5), bound(max.h, 1e5)));

        // Wait until the program has caught up with the last configure before touching the window,
        // or it would jump back and forth to old sizes.
        let fullscreen = native.window.styleMask().contains(NSWindowStyleMask::FullScreen);
        if fullscreen || native.view.inLiveResize() || configure_in_flight(win.surface()) {
            return;
        }
        let content = native.view.bounds().size;
        let differs = content.width as i32 != size.w || content.height as i32 != size.h;
        // Without a given position the program chose the size itself (terminals, for example, round
        // to whole characters), and the window follows.
        let frame =
            win.pending_frame.or_else(|| differs.then(|| frame_keeping_top_left(&native.window, size)));
        if let Some(frame) = frame {
            toplevel.with_pending_state(|s| s.size = Some(size));
            native.window.setFrame_display(frame, true);
            self.windows[i].pending_frame = None;
            self.draw(i, true); // the new picture and border appear together
        }
    }

    fn fit_popup(&self, i: usize) {
        let win = &self.windows[i];
        let (Role::Popup(popup), Some(native)) = (&win.role, &win.native) else { return };
        let Some(parent) = self.popup_parent(popup) else { return };
        let frame = popup_frame(parent, popup.with_pending_state(|s| s.geometry.loc), win.geo.size);
        if native.window.frame() != frame {
            native.window.setFrame_display(frame, true);
        }
    }

    /// Before the window appears: tell the program how much fits on the screen. If it asks to start
    /// maximized, give it that size directly.
    pub fn set_initial_size(&mut self, i: usize) {
        if !ui::app_kit_started() {
            self.start_app_kit(i);
        }
        let Some(visible) = NSScreen::mainScreen(self.mtm).map(|s| s.visibleFrame()) else { return };
        let win = &mut self.windows[i];
        let content = NSWindow::contentRectForFrameRect_styleMask(visible, win.style(), self.mtm).size;
        let content = (content.width as i32, content.height as i32).into();
        let Role::Toplevel(toplevel) = &win.role else { return };
        let maximized = toplevel.with_pending_state(|s| {
            s.bounds = Some(content);
            let maximized = s.states.contains(xdg_toplevel::State::Maximized);
            s.size = maximized.then_some(content);
            maximized
        });
        win.pending_frame = maximized.then_some(visible);
    }

    fn map_toplevel(&mut self, i: usize) {
        let win = &self.windows[i];
        let Role::Toplevel(toplevel) = &win.role else { return };
        let mut native = self.create_native(win.id, win.geo.size, win.style());
        let window = &native.window;
        window.setTabbingMode(NSWindowTabbingMode::Disallowed);
        window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);
        window.setTitle(&NSString::from_str(&title_of(win.surface())));
        if win.ssd {
            fill_titlebar(window);
        } else {
            hide_titlebar(window);
        }
        let decoration = Decoration::new(&native, &self.config, self.host_name.as_deref());

        let parent = toplevel.parent().and_then(|p| self.native_of(&p));
        match parent {
            Some(parent) => {
                let (p, s) = (parent.window.frame(), window.frame().size);
                window.setFrameOrigin(NSPoint::new(
                    p.origin.x + (p.size.width - s.width) / 2.0,
                    p.origin.y + (p.size.height - s.height) / 2.0,
                ));
            }
            None => match self.closed_origin(window) {
                Some(origin) => window.setFrameOrigin(origin),
                None => window.center(),
            },
        }
        window.makeFirstResponder(Some(&native.view));
        let window = window.clone();
        native.decoration = decoration;
        native.notice = self.disconnected.then(|| DisconnectedNotice::new(&native));
        self.windows[i].native = Some(native);
        self.update_dock();
        window.makeKeyAndOrderFront(None);
    }

    fn map_popup(&mut self, i: usize) {
        let win = &self.windows[i];
        let Role::Popup(popup) = &win.role else { return };
        let Some(parent) = self.popup_parent(popup) else { return };
        let native = self.create_native(win.id, win.geo.size, NSWindowStyleMask::Borderless);
        let loc = popup.with_pending_state(|s| s.geometry.loc);
        native.window.setFrame_display(popup_frame(parent, loc, win.geo.size), false);
        native.window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        unsafe { parent.window.addChildWindow_ordered(&native.window, NSWindowOrderingMode::Above) };
        self.windows[i].native = Some(native);
    }

    fn create_native(&self, id: u64, size: Size<i32, Logical>, style: NSWindowStyleMask) -> Native {
        let rect = NSRect::new(NSPoint::ZERO, NSSize::new(size.w as f64, size.h as f64));
        let window = transparent_window(self.mtm, rect, style);
        window.setHasShadow(true);

        let view = WaylandView::new(self.mtm, id, rect);
        let layer = self.renderer.new_layer();
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        window.setContentView(Some(&view));

        let delegate = WindowDelegate::new(self.mtm, id);
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Native { window, view, layer, decoration: None, notice: None, _delegate: delegate }
    }

    /// Popups near a screen edge are flipped or moved as the client allows, so that they stay on
    /// screen.
    pub fn place_popup(&self, popup: &PopupSurface, positioner: PositionerState) {
        let mut geometry = positioner.get_geometry();
        if let Some((native, screen)) = self.popup_parent(popup).and_then(|n| Some((n, n.window.screen()?))) {
            let r = native.window.convertRectFromScreen(screen.visibleFrame());
            let r = native.view.convertRect_fromView(r, None);
            geometry = positioner.get_unconstrained_geometry(Rectangle::new(
                (r.origin.x as i32, r.origin.y as i32).into(),
                (r.size.width as i32, r.size.height as i32).into(),
            ));
        }
        popup.with_pending_state(|s| {
            s.geometry = geometry;
            s.positioner = positioner;
        });
    }

    /// Tells the program which screen it is on and at what scale to draw.
    pub fn send_scale(&self, surface: &WlSurface) {
        let scale = self.output.current_scale().integer_scale();
        with_surfaces_surface_tree(surface, |surface, states| {
            self.output.enter(surface);
            send_surface_state(surface, states, scale, Transform::Normal);
        });
    }

    pub fn scale_changed(&mut self, id: u64) {
        let Some(native) = self.win(id).and_then(|w| w.native.as_ref()) else { return };
        let scale = native.window.backingScaleFactor();
        if let Some(decoration) = &native.decoration {
            decoration.set_scale(scale);
        }
        if let Some(notice) = &native.notice {
            notice.set_scale(scale);
        }
        let scale = self.config.display.remote_scale(scale);
        if self.output.current_scale().integer_scale() != scale {
            self.output.change_current_state(None, None, Some(Scale::Integer(scale)), None);
            for win in &self.windows {
                self.send_scale(win.surface());
            }
        }
        self.mark_dirty(id);
    }

    /// Maximizes or restores. First only tell the program the new size; once it commits a new
    /// picture, [`App::sync_window`] switches in one go. Moving the window first would expose a
    /// large blank area until the remote side has drawn.
    pub fn maximize(&mut self, surface: &ToplevelSurface, on: bool) {
        let Some(i) = self.index_of(surface.wl_surface()) else { return };
        let win = &mut self.windows[i];
        if let Some(native) = &win.native {
            win.pending_frame = if on {
                // If the user already enlarged it with the green button, the current position is
                // not the one to restore.
                if win.restore_frame.is_none() && !native.window.isZoomed() {
                    win.restore_frame = Some(native.window.frame());
                }
                native.window.screen().map(|s| s.visibleFrame())
            } else {
                win.restore_frame.take()
            };
            // If there is no known position to restore, leave the size empty and let the program
            // decide.
            let size = win.pending_frame.map(|f| native.window.contentRectForFrameRect(f).size);
            surface.with_pending_state(|s| {
                s.size = size.map(|size| (size.width as i32, size.height as i32).into());
            });
        }
        surface.with_pending_state(|s| {
            if on {
                s.states.set(xdg_toplevel::State::Maximized);
            } else {
                s.states.unset(xdg_toplevel::State::Maximized);
            }
        });
        // The protocol requires a configure for every request, even if nothing changed. The first
        // configure has to wait for the first commit.
        if surface.is_initial_configure_sent() {
            if self.windows[i].native.is_none() {
                self.set_initial_size(i);
            }
            surface.send_configure();
        }
    }

    pub fn toggle_maximize(&mut self, id: u64) {
        let Some(win) = self.win(id) else { return };
        let (Some(toplevel), Some(native)) = (win.toplevel().cloned(), &win.native) else { return };
        if win.restore_frame.is_none() && native.window.isZoomed() {
            // enlarged by the user with the green button; only the system knows the original
            // position
            native.window.zoom(None);
        } else {
            let on = win.restore_frame.is_none();
            self.maximize(&toplevel, on);
        }
    }

    pub fn fullscreen(&mut self, surface: &ToplevelSurface, on: bool) {
        let native = self.native_of(surface.wl_surface());
        if let Some(native) = native {
            if native.window.styleMask().contains(NSWindowStyleMask::FullScreen) != on {
                native.window.toggleFullScreen(None);
            }
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    pub fn set_decoration(&mut self, toplevel: &ToplevelSurface, mode: DecorationMode) {
        if let Some(i) = self.index_of(toplevel.wl_surface()) {
            self.windows[i].ssd = mode == DecorationMode::ServerSide;
        }
        toplevel.with_pending_state(|s| s.decoration_mode = Some(mode));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
}

/// Reads a toplevel's attributes; popups have none and get the defaults.
fn toplevel_attr<T: Default>(
    surface: &WlSurface,
    read: impl FnOnce(&XdgToplevelSurfaceRoleAttributes) -> T,
) -> T {
    with_states(surface, |states| {
        states.data_map.get::<XdgToplevelSurfaceData>().map(|d| read(&d.lock().unwrap()))
    })
    .unwrap_or_default()
}

pub fn app_id_of(surface: &WlSurface) -> String {
    toplevel_attr(surface, |a| a.app_id.clone()).unwrap_or_default()
}

pub fn title_of(surface: &WlSurface) -> String {
    toplevel_attr(surface, |a| a.title.clone()).unwrap_or_default()
}

fn configure_in_flight(surface: &WlSurface) -> bool {
    toplevel_attr(surface, |a| !a.pending_configures().is_empty())
}

/// A transparent background; the program's own pixels decide corners and translucency.
pub fn transparent_window(
    mtm: MainThreadMarker,
    rect: NSRect,
    style: NSWindowStyleMask,
) -> Retained<NSWindow> {
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window
}

/// A Mac window's origin is at the bottom left, so changing just the height would make the title
/// bar jump.
fn frame_keeping_top_left(window: &NSWindow, size: Size<i32, Logical>) -> NSRect {
    let old = window.frame();
    let content = NSRect::new(NSPoint::ZERO, NSSize::new(size.w as f64, size.h as f64));
    let new = window.frameRectForContentRect(content).size;
    let top = old.origin.y + old.size.height;
    NSRect::new(NSPoint::new(old.origin.x, top - new.height), new)
}

/// The title bar's view, which contains the title and buttons.
pub fn titlebar(window: &NSWindow) -> Option<Retained<NSView>> {
    unsafe { window.standardWindowButton(NSWindowButton::CloseButton)?.superview() }
}

/// The window's background is transparent and the title bar would be too, so give it the system's
/// standard background.
fn fill_titlebar(window: &NSWindow) {
    let Some(titlebar) = titlebar(window) else { return };
    let background =
        NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(window.mtm()), titlebar.bounds());
    background.setMaterial(NSVisualEffectMaterial::Titlebar);
    background.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    titlebar.addSubview_positioned_relativeTo(&background, NSWindowOrderingMode::Below, None);
}

/// If the program draws its own title bar, only borrow the system window's border, corners and
/// resizing.
fn hide_titlebar(window: &NSWindow) {
    window.setTitlebarAppearsTransparent(true);
    window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    // The program starts moves (xdg_toplevel.move); otherwise they would compete with the buttons
    // in its title bar for clicks.
    window.setMovable(false);
    if let Some(container) = titlebar(window).and_then(|v| unsafe { v.superview() }) {
        container.setHidden(true);
    }
}

pub fn popup_frame(parent: &Native, loc: Point<i32, Logical>, size: Size<i32, Logical>) -> NSRect {
    let r = NSRect::new(NSPoint::new(loc.x as f64, loc.y as f64), NSSize::new(size.w as f64, size.h as f64));
    parent.window.convertRectToScreen(parent.view.convertRect_toView(r, None))
}
