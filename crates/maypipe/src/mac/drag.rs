//! Dragging inside remote programs: the icon that follows the mouse, and dropping on the same
//! program's other windows.

use objc2::{rc::Retained, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSPopUpMenuWindowLevel, NSView, NSWindow, NSWindowStyleMask};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::CAMetalLayer;
use smithay::{
    desktop::utils::bbox_from_surface_tree,
    input::Seat,
    reexports::wayland_server::protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::{with_states, SurfaceAttributes},
        selection::data_device::ClientDndGrabHandler,
    },
};

use crate::{
    mac::{
        drag_out::Drag,
        metal::Frame,
        window::{popup_frame, transparent_window},
    },
    wayland::state::App,
};

pub struct DragIcon {
    pub surface: WlSurface,
    /// The icon's top-left corner relative to the mouse; the program may shift it with every commit
    offset: Point<i32, Logical>,
    window: Retained<NSWindow>,
    layer: Retained<CAMetalLayer>,
    dirty: bool,
}

impl DragIcon {
    /// Only shown once it has a picture, see [`App::draw_drag_icon`].
    fn new(mtm: MainThreadMarker, surface: WlSurface, layer: Retained<CAMetalLayer>) -> Self {
        let rect = NSRect::new(NSPoint::ZERO, NSSize::new(1.0, 1.0));
        let window = transparent_window(mtm, rect, NSWindowStyleMask::Borderless);
        window.setLevel(NSPopUpMenuWindowLevel);
        window.setIgnoresMouseEvents(true);
        let view = NSView::initWithFrame(NSView::alloc(mtm), rect);
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        window.setContentView(Some(&view));

        let mut icon = Self { surface, offset: Point::default(), window, layer, dirty: true };
        icon.committed(); // the picture may have been committed before the drag started
        icon
    }

    /// The program committed a new picture.
    pub fn committed(&mut self) {
        let moved = with_states(&self.surface, |states| {
            states.cached_state.get::<SurfaceAttributes>().current().buffer_delta.take()
        });
        self.offset += moved.unwrap_or_default();
        self.dirty = true;
    }
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        self.window.close();
    }
}

impl App {
    /// During a drag the Mac sends all mouse events to the window `id` where it started. This
    /// converts them to the window under the mouse and the position in it. Returns `None` if the
    /// mouse is not over one of this program's windows.
    pub fn window_under_drag(&self, id: u64, x: f64, y: f64) -> Option<(u64, f64, f64)> {
        let from = self.win(id)?.native.as_ref()?;
        let at = from.window.convertPointToScreen(from.view.convertPoint_toView(NSPoint::new(x, y), None));
        let number = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(at, 0, self.mtm);
        self.windows.iter().find_map(|win| {
            let native = win.native.as_ref().filter(|native| native.window.windowNumber() == number)?;
            let at = native.view.convertPoint_fromView(native.window.convertPointFromScreen(at), None);
            Some((win.id, at.x, at.y))
        })
    }

    /// Moves it to where the mouse is now.
    pub fn move_drag_icon(&self) {
        let Some(icon) = &self.drag_icon else { return };
        if let Some(frame) = self.drag_icon_frame(icon, bbox_from_surface_tree(&icon.surface, (0, 0))) {
            icon.window.setFrameOrigin(frame.origin);
        }
    }

    fn drag_icon_frame(&self, icon: &DragIcon, bounds: Rectangle<i32, Logical>) -> Option<NSRect> {
        let win = self.win(self.pointer_window?)?;
        let mouse = self.pointer().current_location().to_i32_round() - win.geo.loc;
        Some(popup_frame(win.native.as_ref()?, mouse + icon.offset + bounds.loc, bounds.size))
    }

    pub fn draw_drag_icon(&mut self) {
        let Some(icon) = self.drag_icon.as_ref().filter(|icon| icon.dirty) else { return };
        let bounds = bbox_from_surface_tree(&icon.surface, (0, 0));
        if bounds.is_empty() {
            // no picture yet, or the program no longer wants an icon
            return icon.window.orderOut(None);
        }
        let Some(rect) = self.drag_icon_frame(icon, bounds) else { return };
        icon.window.setFrame_display(rect, false);
        let frame = Frame {
            origin: bounds.loc,
            size: (rect.size.width, rect.size.height),
            scale: icon.window.backingScaleFactor(),
            with_transaction: false,
        };
        let done = self.renderer.render(&icon.layer, &icon.surface, &frame);
        icon.window.orderFrontRegardless();
        if let Some(icon) = &mut self.drag_icon {
            icon.dirty = !done;
        }
        if !done {
            self.request_tick();
        }
    }
}

impl ClientDndGrabHandler for App {
    fn started(&mut self, source: Option<WlDataSource>, icon: Option<WlSurface>, _seat: Seat<Self>) {
        self.drag_icon = icon.map(|surface| {
            self.send_scale(&surface);
            DragIcon::new(self.mtm, surface, self.renderer.new_layer())
        });
        self.drag = Some(Drag::new(source));
        self.request_tick();
    }

    fn dropped(&mut self, _target: Option<WlSurface>, _validated: bool, _seat: Seat<Self>) {
        self.drag_icon = None;
        self.drag = None;
    }
}
