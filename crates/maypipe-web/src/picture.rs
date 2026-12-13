//! 一个窗口的画面，分成小块记录网页上显示的是不是最新的。

use std::{
    ops::{Range, RangeInclusive},
    time::Duration,
};

use tokio::time::Instant;

use crate::video::Encoder;

const TILE: usize = 64;
/// 最近变化的块数超过它就改用视频，相当于屏幕上约 450×450 的一片。
const VIDEO_TILES: f32 = 48.0;
/// 变化频繁程度每过这么久减半。
const HEAT_HALF_LIFE: f32 = 0.3;
/// 画面停下这么久后，把视频显示过的地方补成无损的。
const SETTLE: Duration = Duration::from_millis(150);
/// 一次最多补这么多块，免得挡住新的变化。
const REFINE_TILES: usize = 128;
/// 编码失败后先用无损，过这么久再试。
const VIDEO_RETRY: Duration = Duration::from_secs(10);
/// 太小的窗口不值得用视频，显卡也可能不支持；太大的超出 H.264 的 5.1 级，单位是 16×16 的块。
const VIDEO_SIDES: RangeInclusive<usize> = 256..=4096;
const MAX_VIDEO_BLOCKS: usize = 36864;

#[derive(Clone, Copy, PartialEq)]
enum Shown {
    /// 和最新的完全一样
    Exact,
    /// 最新的，但是有损
    Lossy,
    Outdated,
}

#[derive(Clone, Copy)]
struct Tile {
    shown: Shown,
    /// 没有透明的像素，可以用视频
    solid: bool,
    changed: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// 接下来该发什么。
#[derive(Debug, PartialEq)]
pub enum Update {
    Lossless(Vec<Rect>),
    Video(Vec<Rect>),
    /// 到这个时间再看
    Later(Instant),
    Nothing,
}

pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub opaque: bool,
    /// 逐行的 BGRA，行间没有空隙
    pub pixels: Vec<u8>,
    pub encoder: Option<Encoder>,
    tiles: Vec<Tile>,
    heat: f32,
    heated: Instant,
    /// 上次发的是新变化，下次轮到补无损
    refine_next: bool,
    video_from: Instant,
}

impl Picture {
    /// 全部内容都要由调用者先发给网页。`source` 的长度由调用者检查过。
    pub fn new(
        width: usize,
        height: usize,
        opaque: bool,
        source: &[u8],
        stride: usize,
        now: Instant,
    ) -> Self {
        let columns = width.div_ceil(TILE);
        let tile = Tile { shown: Shown::Exact, solid: opaque, changed: now };
        let mut picture = Self {
            width,
            height,
            opaque,
            pixels: vec![0; width * height * 4],
            encoder: None,
            tiles: vec![tile; columns * height.div_ceil(TILE)],
            heat: 0.0,
            heated: now,
            refine_next: false,
            video_from: now,
        };
        for (to, from) in picture.pixels.chunks_exact_mut(width * 4).zip(source.chunks(stride)) {
            to.copy_from_slice(&from[..width * 4]);
        }
        for index in 0..picture.tiles.len() {
            picture.tiles[index].solid = picture.is_solid(index);
        }
        picture
    }

    pub fn whole(&self) -> Rect {
        Rect { x: 0, y: 0, width: self.width, height: self.height }
    }

    /// 换成新的内容，记下哪些块变了。
    pub fn update(&mut self, source: &[u8], stride: usize, now: Instant) {
        let columns = self.width.div_ceil(TILE);
        let mut changed = vec![false; columns];
        let rows = self.pixels.chunks_exact_mut(self.width * 4).zip(source.chunks(stride));
        for (y, (old, new)) in rows.enumerate() {
            let new = &new[..old.len()];
            if old != new {
                for (column, (old, new)) in old.chunks_mut(TILE * 4).zip(new.chunks(TILE * 4)).enumerate() {
                    if old != new {
                        old.copy_from_slice(new);
                        changed[column] = true;
                    }
                }
            }
            if (y + 1) % TILE == 0 || y + 1 == self.height {
                for (column, changed) in changed.iter_mut().enumerate() {
                    if std::mem::take(changed) {
                        let index = y / TILE * columns + column;
                        self.tiles[index] = Tile { shown: Shown::Outdated, solid: false, changed: now };
                    }
                }
            }
        }
        for index in 0..self.tiles.len() {
            if self.tiles[index].shown == Shown::Outdated && self.tiles[index].changed == now {
                self.tiles[index].solid = self.is_solid(index);
            }
        }
    }

    /// 网页丢了全部内容，要重新发。
    pub fn forget_shown(&mut self) {
        self.tiles.iter_mut().for_each(|tile| tile.shown = Shown::Outdated);
        self.encoder = None;
    }

    /// 决定接下来发哪些地方，并当作已经发出。视频没有编码成功时用 `video_failed` 撤回。
    pub fn next(&mut self, now: Instant, video: bool) -> Update {
        let outdated = self.indices(|tile| tile.shown == Shown::Outdated);
        let mut settled = self.indices(|tile| tile.shown == Shown::Lossy && tile.changed + SETTLE <= now);
        // 轮流发，不然有个角落一直在变，别处就总是补不上。
        if !settled.is_empty() && (outdated.is_empty() || self.refine_next) {
            self.refine_next = false;
            settled.truncate(REFINE_TILES);
            return Update::Lossless(self.mark(&settled, Shown::Exact));
        }
        if !outdated.is_empty() {
            self.refine_next = true;
            let elapsed = (now - self.heated).as_secs_f32();
            self.heat = self.heat * 0.5f32.powf(elapsed / HEAT_HALF_LIFE) + outdated.len() as f32;
            self.heated = now;
            let solid = self.indices(|tile| tile.shown == Shown::Outdated && tile.solid);
            let video = video && self.fits_video() && now >= self.video_from;
            if video && self.heat >= VIDEO_TILES && !solid.is_empty() {
                return Update::Video(self.mark(&solid, Shown::Lossy));
            }
            return Update::Lossless(self.mark(&outdated, Shown::Exact));
        }
        let lossy = self.tiles.iter().filter(|tile| tile.shown == Shown::Lossy);
        lossy.map(|tile| tile.changed + SETTLE).min().map_or(Update::Nothing, Update::Later)
    }

    fn fits_video(&self) -> bool {
        [self.width, self.height].iter().all(|side| VIDEO_SIDES.contains(side))
            && self.width.div_ceil(16) * self.height.div_ceil(16) <= MAX_VIDEO_BLOCKS
    }

    pub fn video_failed(&mut self, now: Instant) {
        self.encoder = None;
        self.video_from = now + VIDEO_RETRY;
        for tile in self.tiles.iter_mut().filter(|tile| tile.shown == Shown::Lossy) {
            tile.shown = Shown::Outdated;
        }
    }

    /// `rects` 里的像素，一块接一块。
    pub fn copy(&self, rects: &[Rect]) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(rects.iter().map(|rect| rect.width * rect.height * 4).sum());
        for rect in rects {
            for y in rect.y..rect.y + rect.height {
                pixels.extend_from_slice(&self.pixels[self.span(y, rect.x, rect.width)]);
            }
        }
        pixels
    }

    fn indices(&self, wanted: impl Fn(&Tile) -> bool) -> Vec<usize> {
        (0..self.tiles.len()).filter(|&index| wanted(&self.tiles[index])).collect()
    }

    /// 改变这些块的状态，返回它们占的范围，相邻的合成一个。
    fn mark(&mut self, indices: &[usize], shown: Shown) -> Vec<Rect> {
        let mut runs: Vec<Rect> = Vec::new();
        for &index in indices {
            self.tiles[index].shown = shown;
            let tile = self.area(index);
            match runs.last_mut() {
                Some(run) if run.y == tile.y && run.x + run.width == tile.x => run.width += tile.width,
                _ => runs.push(tile),
            }
        }
        let mut rects: Vec<Rect> = Vec::new();
        for run in runs {
            let above = |rect: &&mut Rect| {
                rect.x == run.x && rect.width == run.width && rect.y + rect.height == run.y
            };
            match rects.iter_mut().find(above) {
                Some(rect) => rect.height += run.height,
                None => rects.push(run),
            }
        }
        rects
    }

    fn area(&self, index: usize) -> Rect {
        let columns = self.width.div_ceil(TILE);
        let (x, y) = (index % columns * TILE, index / columns * TILE);
        Rect { x, y, width: TILE.min(self.width - x), height: TILE.min(self.height - y) }
    }

    fn span(&self, y: usize, x: usize, width: usize) -> Range<usize> {
        let start = (y * self.width + x) * 4;
        start..start + width * 4
    }

    fn is_solid(&self, index: usize) -> bool {
        let area = self.area(index);
        self.opaque
            || (area.y..area.y + area.height).all(|y| {
                let row = &self.pixels[self.span(y, area.x, area.width)];
                row.chunks_exact(4).fold(255, |alpha, pixel| alpha & pixel[3]) == 255
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: usize = 1000;
    const HEIGHT: usize = 700;

    fn fill(pixels: &mut [u8], rect: Rect, value: u8) {
        for y in rect.y..rect.y + rect.height {
            let start = (y * WIDTH + rect.x) * 4;
            pixels[start..start + rect.width * 4].fill(value);
        }
    }

    fn start(now: Instant) -> (Picture, Vec<u8>) {
        let pixels = vec![255; WIDTH * HEIGHT * 4];
        (Picture::new(WIDTH, HEIGHT, false, &pixels, WIDTH * 4, now), pixels)
    }

    #[test]
    fn small_change_sends_only_its_tiles() {
        let now = Instant::now();
        let (mut picture, mut pixels) = start(now);
        assert_eq!(picture.next(now, true), Update::Nothing);
        // 跨两列、两行，右下角的块不足 64
        fill(&mut pixels, Rect { x: 950, y: 630, width: 20, height: 20 }, 7);
        picture.update(&pixels, WIDTH * 4, now);
        let rect = Rect { x: 896, y: 576, width: 104, height: 124 };
        assert_eq!(picture.next(now, true), Update::Lossless(vec![rect]));
        assert_eq!(picture.copy(&[rect]).len(), 104 * 124 * 4);
        assert_eq!(picture.pixels, pixels);
        assert_eq!(picture.next(now, true), Update::Nothing);
    }

    #[test]
    fn large_change_is_video_then_lossless_after_settling() {
        let now = Instant::now();
        let (mut picture, mut pixels) = start(now);
        pixels.chunks_exact_mut(4).for_each(|pixel| pixel[0] = 1);
        picture.update(&pixels, WIDTH * 4, now);
        assert_eq!(picture.next(now, true), Update::Video(vec![picture.whole()]));
        assert_eq!(picture.next(now, true), Update::Later(now + SETTLE));
        let mut refined = 0;
        while let Update::Lossless(rects) = picture.next(now + SETTLE, true) {
            refined += rects.iter().map(|rect| rect.width * rect.height).sum::<usize>();
        }
        assert_eq!(refined, WIDTH * HEIGHT);
    }

    #[test]
    fn repeated_medium_change_becomes_video() {
        let mut now = Instant::now();
        let (mut picture, mut pixels) = start(now);
        let rect = Rect { x: 0, y: 0, width: 320, height: 320 };
        let mut video = Vec::new();
        for value in 0..4 {
            now += Duration::from_millis(30);
            fill(&mut pixels, rect, value);
            pixels.chunks_exact_mut(4).for_each(|pixel| pixel[3] = 255);
            picture.update(&pixels, WIDTH * 4, now);
            video.push(matches!(picture.next(now, true), Update::Video(_)));
        }
        assert_eq!(video, [false, true, true, true]);
    }

    #[test]
    fn transparent_tiles_and_failed_video_are_lossless() {
        let now = Instant::now();
        let (mut picture, mut pixels) = start(now);
        pixels.fill(9);
        picture.update(&pixels, WIDTH * 4, now);
        assert_eq!(picture.next(now, true), Update::Lossless(vec![picture.whole()]));

        pixels.fill(255);
        picture.update(&pixels, WIDTH * 4, now);
        assert!(matches!(picture.next(now, true), Update::Video(_)));
        picture.video_failed(now);
        assert_eq!(picture.next(now, true), Update::Lossless(vec![picture.whole()]));
        pixels.chunks_exact_mut(4).for_each(|pixel| pixel[0] = 1);
        picture.update(&pixels, WIDTH * 4, now + VIDEO_RETRY);
        assert!(matches!(picture.next(now + VIDEO_RETRY, true), Update::Video(_)));
    }

    #[test]
    fn busy_corner_does_not_delay_refinement() {
        let mut now = Instant::now();
        let (mut picture, mut pixels) = start(now);
        pixels.chunks_exact_mut(4).for_each(|pixel| pixel[0] = 1);
        picture.update(&pixels, WIDTH * 4, now);
        assert!(matches!(picture.next(now, true), Update::Video(_)));
        now += SETTLE;
        let corner = Rect { x: 0, y: 0, width: 64, height: 64 };
        let mut refined = 0;
        // 每次只有一个名额，而角落总是又变了
        for value in 0..5 {
            now += Duration::from_millis(30);
            fill(&mut pixels, corner, value);
            picture.update(&pixels, WIDTH * 4, now);
            if let Update::Lossless(rects) = picture.next(now, true) {
                refined += rects.iter().filter(|rect| **rect != corner).count();
            }
        }
        assert!(refined > 0);
        assert!(picture.tiles.iter().all(|tile| tile.shown != Shown::Lossy));
    }
}
