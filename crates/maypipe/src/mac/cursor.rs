//! The cursor requested by the remote program → NSCursor.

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
                None => return, // no picture committed yet, leave it as it is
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

/// A cursor drawn by the program itself: wrap its pixels in an NSImage.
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
        // Cursor themes always use ARGB8888, which is BGRA byte order on little-endian machines.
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
