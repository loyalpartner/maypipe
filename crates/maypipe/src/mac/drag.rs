//! 在远端程序里拖东西：跟着鼠标走的图标，以及拖到同一程序的其他窗口。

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
    /// 图标左上角相对鼠标的位置，程序每次提交都可以再挪一点
    offset: Point<i32, Logical>,
    window: Retained<NSWindow>,
    layer: Retained<CAMetalLayer>,
    dirty: bool,
}

impl DragIcon {
    /// 有画面后才显示，见 [`App::draw_drag_icon`]。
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
        icon.committed(); // 画面可能在开始拖之前就提交了
        icon
    }

    /// 程序提交了新画面。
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
    /// 拖动时 Mac 把鼠标事件都交给起点的窗口 `id`，这里换成鼠标下面的窗口和其中的位置。
    /// 鼠标不在这个程序的窗口上时返回 `None`。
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

    /// 放到鼠标现在的位置。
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
            return icon.window.orderOut(None); // 还没有画面，或者程序不要图标了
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
