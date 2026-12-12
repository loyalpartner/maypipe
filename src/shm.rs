//! 共享内存 buffer 的安全访问。尺寸和偏移都来自客户端，统一在这里校验一次。

use smithay::{
    reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm},
    wayland::shm::with_buffer_contents,
};

/// 每像素 4 字节的画面。只在 [`with_pixels`] 的回调里有效。
pub struct Pixels {
    start: *const u8,
    stride: usize,
    pub width: usize,
    pub height: usize,
    pub format: wl_shm::Format,
}

impl Pixels {
    /// 把一块矩形紧密排列地拷到 `dst`，返回写入的字节数。
    pub fn copy_rect(&self, rect: Rect, dst: &mut [u8]) -> usize {
        assert!(rect.x + rect.width <= self.width && rect.y + rect.height <= self.height);
        let row = rect.width * 4;
        for (line, out) in dst[..row * rect.height].chunks_exact_mut(row).enumerate() {
            // 客户端可能同时在写这块内存，所以用裸指针拷贝，不构造引用。
            unsafe {
                let src = self.start.add((rect.y + line) * self.stride + rect.x * 4);
                std::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), row);
            }
        }
        row * rect.height
    }

    pub fn bounds(&self) -> Rect {
        Rect { x: 0, y: 0, width: self.width, height: self.height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Rect {
    /// 客户端给的区域可以超出画面，裁到 `width`×`height` 以内；完全在外面则返回 `None`。
    pub fn clipped(x: i32, y: i32, w: i32, h: i32, width: usize, height: usize) -> Option<Self> {
        let edge = |start: i32, len: i32, max: usize| {
            let end = (start as i64 + len as i64).clamp(0, max as i64) as usize;
            let start = start.max(0) as usize;
            (end > start).then_some((start, end - start))
        };
        let (x, width) = edge(x, w, width)?;
        let (y, height) = edge(y, h, height)?;
        Some(Self { x, y, width, height })
    }

    pub fn byte_len(&self) -> usize {
        self.width * self.height * 4
    }
}

pub fn with_pixels<T>(buffer: &WlBuffer, f: impl FnOnce(&Pixels) -> Option<T>) -> Option<T> {
    with_buffer_contents(buffer, |ptr, len, data| {
        let width = usize::try_from(data.width).ok()?;
        let height = usize::try_from(data.height).ok()?;
        let offset = usize::try_from(data.offset).ok()?;
        let stride = usize::try_from(data.stride).ok()?;
        let row = width * 4;
        if width == 0 || height == 0 || stride < row || offset + stride * (height - 1) + row > len {
            return None;
        }
        let start = unsafe { ptr.add(offset) };
        f(&Pixels { start, stride, width, height, format: data.format })
    })
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_are_clipped_to_the_buffer() {
        let clip = |x, y, w, h| Rect::clipped(x, y, w, h, 10, 8).map(|r| (r.x, r.y, r.width, r.height));
        assert_eq!(clip(-5, -5, 20, 20), Some((0, 0, 10, 8)));
        assert_eq!(clip(0, 0, i32::MAX, i32::MAX), Some((0, 0, 10, 8)));
        assert_eq!(clip(4, 4, 2, 3), Some((4, 4, 2, 3)));
        assert_eq!(clip(10, 0, 5, 5), None);
        assert_eq!(clip(0, 0, 0, 5), None);
        assert_eq!(clip(-9, 0, 5, 5), None);
    }

    #[test]
    fn copy_rect_skips_stride_padding() {
        // 2x2 像素，每行末尾有 4 字节填充
        let memory: Vec<u8> = (0..24).collect();
        let pixels = Pixels {
            start: memory.as_ptr(),
            stride: 12,
            width: 2,
            height: 2,
            format: wl_shm::Format::Argb8888,
        };
        let mut out = [0; 16];
        assert_eq!(pixels.copy_rect(pixels.bounds(), &mut out), 16);
        assert_eq!(out, [0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18, 19]);
        let mut one = [0; 4];
        pixels.copy_rect(Rect { x: 1, y: 1, width: 1, height: 1 }, &mut one);
        assert_eq!(one, [16, 17, 18, 19]);
    }
}
