//! 把 Linux 程序的图标调整成 Mac 图标的大小，并加上 maypipe 角标，和本地程序区分开。
//!
//! Mac 图标四周按规范留白，Linux 图标有的顶满、有的自带留白，直接用会大小不一。

use objc2::{rc::Retained, AnyThread};
use objc2_app_kit::{NSBitmapImageRep, NSDeviceRGBColorSpace, NSGraphicsContext, NSImage};
use objc2_foundation::{NSData, NSPoint, NSRect, NSSize};

const CANVAS: usize = 512;
/// Apple 图标网格：1024 的画布里图案占 824。
const CONTENT: f64 = CANVAS as f64 * 824.0 / 1024.0;

/// 长成「m」的小怪兽。
const BADGE: &[u8] = include_bytes!("badge.svg");
/// 角标放右下角；右上角留给系统的未读数。
const BADGE_SIZE: f64 = CANVAS as f64 * 0.44;

/// 程序图标加角标。图标无法解析时返回 `None`。
pub fn with_badge(data: &[u8]) -> Option<Retained<NSImage>> {
    let badge = decode(BADGE)?;
    let corner = NSPoint::new(CANVAS as f64 - BADGE_SIZE, 0.0);
    let badge_rect = NSRect::new(corner, NSSize::new(BADGE_SIZE, BADGE_SIZE));
    let icon = draw(&[(&*fit(data)?, whole_canvas()), (&*badge, badge_rect)])?;
    Some(to_image(&icon))
}

/// 程序没有图标时，小怪兽自己当图标。
pub fn mascot() -> Option<Retained<NSImage>> {
    fit(BADGE)
}

fn decode(data: &[u8]) -> Option<Retained<NSImage>> {
    NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(data))
}

fn whole_canvas() -> NSRect {
    NSRect::new(NSPoint::ZERO, NSSize::new(CANVAS as f64, CANVAS as f64))
}

fn to_image(bitmap: &NSBitmapImageRep) -> Retained<NSImage> {
    let image = NSImage::initWithSize(NSImage::alloc(), whole_canvas().size);
    image.addRepresentation(bitmap);
    image
}

/// 解析图标文件（PNG、SVG），图案缩放到标准大小并居中。
fn fit(data: &[u8]) -> Option<Retained<NSImage>> {
    let source = decode(data)?;
    let canvas = CANVAS as f64;
    let natural = source.size();
    if natural.width <= 0.0 || natural.height <= 0.0 {
        return None;
    }
    let ratio = canvas / natural.width.max(natural.height);
    let size = NSSize::new(natural.width * ratio, natural.height * ratio);

    let probe = draw(&[(&source, NSRect::new(NSPoint::ZERO, size))])?;
    let pixels = unsafe { std::slice::from_raw_parts(probe.bitmapData(), CANVAS * CANVAS * 4) };
    let (left, top, right, bottom) = opaque_bounds(pixels, CANVAS)?;

    let scale = CONTENT / (right - left).max(bottom - top) as f64;
    // 位图第一行在顶部，绘图坐标的原点在左下角。
    let center_x = (left + right) as f64 / 2.0;
    let center_y = canvas - (top + bottom) as f64 / 2.0;
    let origin = NSPoint::new(canvas / 2.0 - center_x * scale, canvas / 2.0 - center_y * scale);
    let fitted =
        draw(&[(&source, NSRect::new(origin, NSSize::new(size.width * scale, size.height * scale)))])?;
    Some(to_image(&fitted))
}

/// 把几张图依次画到一张 RGBA 画布的指定位置。
fn draw(layers: &[(&NSImage, NSRect)]) -> Option<Retained<NSBitmapImageRep>> {
    let side = CANVAS as isize;
    let canvas = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), side, side, 8, 4, true, false, NSDeviceRGBColorSpace, side * 4, 32,
        )
    }?;
    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&canvas)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    for (image, rect) in layers {
        image.drawInRect(*rect);
    }
    NSGraphicsContext::restoreGraphicsState_class();
    Some(canvas)
}

/// 图案的范围 `(左, 上, 右, 下)`，右下不含。半透明的阴影不算图案；全透明时没有范围。
fn opaque_bounds(rgba: &[u8], width: usize) -> Option<(usize, usize, usize, usize)> {
    let mut bounds: Option<(usize, usize, usize, usize)> = None;
    for (i, pixel) in rgba.chunks_exact(4).enumerate() {
        if pixel[3] >= 128 {
            let (x, y) = (i % width, i / width);
            let (l, t, r, b) = bounds.unwrap_or((x, y, x + 1, y + 1));
            bounds = Some((l.min(x), t.min(y), r.max(x + 1), b.max(y + 1)));
        }
    }
    bounds
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds_of(data: &[u8]) -> (usize, usize, usize, usize) {
        let icon = fit(data).unwrap();
        let canvas = draw(&[(&icon, whole_canvas())]).unwrap();
        let pixels = unsafe { std::slice::from_raw_parts(canvas.bitmapData(), CANVAS * CANVAS * 4) };
        opaque_bounds(pixels, CANVAS).unwrap()
    }

    #[test]
    fn artwork_is_scaled_to_the_mac_grid_and_centered() {
        let svg = |x, y, w, h| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"><rect x="{x}" y="{y}" width="{w}" height="{h}"/></svg>"#
            )
        };
        // 顶满、偏在左上角、横长：都应居中，长边 412。
        for (svg, (w, h)) in [
            (svg(0, 0, 64, 64), (412, 412)),
            (svg(4, 4, 16, 16), (412, 412)),
            (svg(0, 8, 64, 32), (412, 206)),
        ] {
            let (l, t, r, b) = bounds_of(svg.as_bytes());
            assert!((r - l).abs_diff(w) <= 2 && (b - t).abs_diff(h) <= 2, "{l} {t} {r} {b}");
            assert!((l + r).abs_diff(CANVAS) <= 2 && (t + b).abs_diff(CANVAS) <= 2, "{l} {t} {r} {b}");
        }
    }

    #[test]
    fn unreadable_or_blank_icons_are_rejected() {
        assert!(with_badge(b"not an image").is_none());
        assert!(with_badge(br#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"/>"#).is_none());
        assert!(with_badge(br#"<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0"/>"#).is_none());
        assert!(mascot().is_some());
    }
}
