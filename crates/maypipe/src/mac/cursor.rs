//! 远端程序请求的光标 → NSCursor。

use objc2::{rc::Retained, AnyThread};
use objc2_app_kit::{NSCursor, NSImage};
use objc2_core_foundation::CFData;
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo,
};
use objc2_foundation::{NSPoint, NSSize};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    wayland::compositor::with_states,
};

use crate::{
    mac::ui,
    wayland::{shm::with_pixels, state::App},
};

impl App {
    pub fn apply_cursor(&mut self) {
        let cursor = match &self.cursor {
            CursorImageStatus::Hidden => invisible_cursor(),
            CursorImageStatus::Named(icon) => named_cursor(*icon),
            CursorImageStatus::Surface(surface) => match surface_cursor(surface) {
                Some(cursor) => cursor,
                None => return, // 还没提交画面，保持原样
            },
        };
        ui::set_cursor(cursor);
    }
}

fn invisible_cursor() -> Retained<NSCursor> {
    let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(1.0, 1.0));
    NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, NSPoint::ZERO)
}

#[allow(deprecated)]
fn named_cursor(icon: CursorIcon) -> Retained<NSCursor> {
    use CursorIcon::*;
    match icon {
        Pointer => NSCursor::pointingHandCursor(),
        Text => NSCursor::IBeamCursor(),
        VerticalText => NSCursor::IBeamCursorForVerticalLayout(),
        Crosshair | Cell => NSCursor::crosshairCursor(),
        Grab | Move | AllScroll => NSCursor::openHandCursor(),
        Grabbing => NSCursor::closedHandCursor(),
        NotAllowed | NoDrop => NSCursor::operationNotAllowedCursor(),
        ContextMenu => NSCursor::contextualMenuCursor(),
        Copy => NSCursor::dragCopyCursor(),
        Alias => NSCursor::dragLinkCursor(),
        EResize | WResize | EwResize | ColResize => NSCursor::resizeLeftRightCursor(),
        NResize | SResize | NsResize | RowResize => NSCursor::resizeUpDownCursor(),
        _ => NSCursor::arrowCursor(),
    }
}

/// 程序自己画的光标：把它的像素包成一张 NSImage。
fn surface_cursor(surface: &WlSurface) -> Option<Retained<NSCursor>> {
    let hotspot = with_states(surface, |states| {
        states.data_map.get::<CursorImageSurfaceData>().map(|d| d.lock().unwrap().hotspot)
    })?;
    let (buffer, size) =
        with_renderer_surface_state(surface, |s| Some((s.buffer()?.clone(), s.surface_size()?)))??;
    let image = with_pixels(&buffer, |pixels| {
        let mut bytes = vec![0; pixels.bounds().byte_len()];
        pixels.copy_rect(pixels.bounds(), &mut bytes);
        let data = unsafe { CFData::new(None, bytes.as_ptr(), bytes.len() as isize) }?;
        let provider = CGDataProvider::with_cf_data(Some(&data))?;
        let space = CGColorSpace::new_device_rgb()?;
        // 光标主题一律用 ARGB8888，在小端机器上就是 BGRA 字节序。
        let info = CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0;
        unsafe {
            CGImage::new(
                pixels.width,
                pixels.height,
                8,
                32,
                pixels.width * 4,
                Some(&space),
                CGBitmapInfo(info),
                Some(&provider),
                std::ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
    })?;
    let size = NSSize::new(size.w as f64, size.h as f64);
    let image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, size);
    let hotspot = NSPoint::new(hotspot.x as f64, hotspot.y as f64);
    Some(NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, hotspot))
}
