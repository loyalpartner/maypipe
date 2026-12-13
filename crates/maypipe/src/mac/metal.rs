//! Uploads the shared-memory pictures of Wayland surfaces to GPU textures and composites them into
//! the window's CAMetalLayer.

use std::{
    collections::HashMap,
    ptr::NonNull,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchTime, GlobalQueueIdentifier};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_core_foundation::CGSize;
use objc2_foundation::NSString;
use objc2_metal::*;
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use smithay::{
    backend::renderer::utils::{CommitCounter, RendererSurfaceState, RendererSurfaceStateUserData},
    reexports::wayland_server::{
        backend::ObjectId,
        protocol::{wl_shm, wl_surface::WlSurface},
        Resource,
    },
    utils::{Logical, Point},
    wayland::compositor::{with_surface_tree_upward, SurfaceData, TraversalAction},
};

use crate::{
    i18n::pick,
    wayland::shm::{with_pixels, Pixels, Rect},
};

const SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct Quad { float4 dst; float4 src; float opaque; };
struct V { float4 pos [[position]]; float2 uv; float opaque [[flat]]; };
vertex V vs(uint i [[vertex_id]], constant Quad &q [[buffer(0)]]) {
    float2 c = float2(i & 1, i >> 1);
    V v;
    v.pos = float4(q.dst.xy + c * q.dst.zw, 0, 1);
    v.uv = q.src.xy + c * q.src.zw;
    v.opaque = q.opaque;
    return v;
}
fragment float4 fs(V v [[stage_in]], texture2d<float> t [[texture(0)]]) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float4 c = t.sample(s, v.uv);
    return v.opaque > 0.5 ? float4(c.rgb, 1) : c;
}
"#;

#[repr(C, align(16))]
struct Quad {
    dst: [f32; 4],
    src: [f32; 4],
    opaque: f32,
}

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// How long an unused staging buffer is kept.
const STAGING_IDLE: Duration = Duration::from_secs(1);

/// Keeps a staging buffer for the next upload, because the system takes longer to provide the memory
/// for a new one than we take to fill it. The GPU puts it here when it is done, so whatever is here
/// can be overwritten.
#[derive(Clone, Default)]
struct Staging(Arc<Mutex<Option<Kept>>>);

struct Kept {
    buffer: Buffer,
    since: Instant,
}

// Metal objects can be used and released on any thread; the bindings just do not say so.
unsafe impl Send for Kept {}

impl Staging {
    fn take(&self, device: &ProtocolObject<dyn MTLDevice>, len: usize) -> Option<Buffer> {
        // Small uploads do not use a large buffer, so that it is released once only they are left.
        let fits = |kept: &mut Kept| (len..=len * 8).contains(&kept.buffer.length());
        let kept = self.0.lock().unwrap().take_if(fits);
        kept.map(|kept| kept.buffer)
            .or_else(|| device.newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared))
    }

    fn put_back_after(&self, cmd: &ProtocolObject<dyn MTLCommandBuffer>, buffer: Buffer) {
        let staging = self.clone();
        let done = RcBlock::new(move |_| {
            let mut kept = staging.0.lock().unwrap();
            if kept.as_ref().is_some_and(|kept| kept.buffer.length() >= buffer.length()) {
                return;
            }
            *kept = Some(Kept { buffer: buffer.clone(), since: Instant::now() });
            let staging = staging.clone();
            let queue =
                DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::Utility));
            let _ = queue.after(DispatchTime::NOW.time(STAGING_IDLE.as_nanos() as i64), move || {
                staging.0.lock().unwrap().take_if(|kept| kept.since.elapsed() >= STAGING_IDLE);
            });
        });
        unsafe { cmd.addCompletedHandler(RcBlock::as_ptr(&done)) };
    }
}

struct Cached {
    texture: Texture,
    size: (usize, usize),
    format: MTLPixelFormat,
    commit: CommitCounter,
}

pub struct Renderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    textures: HashMap<ObjectId, Cached>,
    staging: Staging,
}

pub struct Frame {
    /// The surface coordinates at the window's top-left corner (the origin of xdg window geometry).
    pub origin: Point<i32, Logical>,
    /// The size of the window's content area, in points.
    pub size: (f64, f64),
    pub scale: f64,
    /// Present together with the CoreAnimation transaction, so that border and content stay aligned
    /// while resizing.
    pub with_transaction: bool,
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let device = MTLCreateSystemDefaultDevice()
            .ok_or(pick("this Mac has no usable Metal device", "这台机器没有可用的 Metal 设备"))?;
        let queue = device.newCommandQueue().ok_or("failed to create a Metal command queue")?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADER), None)
            .map_err(|e| format!("failed to compile the shaders: {e}"))?;

        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(library.newFunctionWithName(&NSString::from_str("vs")).as_deref());
        desc.setFragmentFunction(library.newFunctionWithName(&NSString::from_str("fs")).as_deref());
        let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        color.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        // Wayland pixels have premultiplied alpha.
        color.setBlendingEnabled(true);
        color.setSourceRGBBlendFactor(MTLBlendFactor::One);
        color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
        color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&desc)
            .map_err(|e| format!("failed to create the render pipeline: {e}"))?;

        Ok(Self { device, queue, pipeline, textures: HashMap::new(), staging: Staging::default() })
    }

    pub fn new_layer(&self) -> Retained<CAMetalLayer> {
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&self.device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setOpaque(false);
        // While resizing, the old picture stays aligned to the top left without stretching. The
        // view is flipped, so the layer's bottom is the visual top.
        layer.setContentsGravity(unsafe { objc2_quartz_core::kCAGravityBottomLeft });
        layer
    }

    pub fn forget(&mut self, surface: &ObjectId) {
        self.textures.remove(surface);
    }

    /// Composites a tree of surfaces. Returns false if no drawable was available and it has to be
    /// drawn again.
    pub fn render(&mut self, layer: &CAMetalLayer, root: &WlSurface, frame: &Frame) -> bool {
        let Some(cmd) = self.queue.commandBuffer() else { return false };
        let (w, h) = (frame.size.0 * frame.scale, frame.size.1 * frame.scale);
        if w < 1.0 || h < 1.0 {
            return true;
        }

        let mut quads: Vec<(Quad, Texture)> = Vec::new();
        let start = Point::<i32, Logical>::from((0, 0)) - frame.origin;
        let offset_of = |states: &SurfaceData| {
            let data = states.data_map.get::<RendererSurfaceStateUserData>()?;
            let view = data.lock().unwrap().view()?;
            Some(view.offset)
        };
        with_surface_tree_upward(
            root,
            start,
            |_, states, loc| match offset_of(states) {
                Some(offset) => TraversalAction::DoChildren(*loc + offset),
                None => TraversalAction::SkipChildren,
            },
            |surface, states, loc| {
                let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else { return };
                let state = data.lock().unwrap();
                let (Some(view), Some(buf)) = (state.view(), state.buffer_size()) else { return };
                let Some((texture, opaque)) = self.upload(&cmd, surface, &state) else { return };
                let loc = *loc + view.offset;
                let s = frame.scale;
                let (bw, bh) = (buf.w.max(1) as f64, buf.h.max(1) as f64);
                let quad = Quad {
                    dst: [
                        (loc.x as f64 * s / w * 2.0 - 1.0) as f32,
                        (1.0 - loc.y as f64 * s / h * 2.0) as f32,
                        (view.dst.w as f64 * s / w * 2.0) as f32,
                        (-view.dst.h as f64 * s / h * 2.0) as f32,
                    ],
                    src: [
                        (view.src.loc.x / bw) as f32,
                        (view.src.loc.y / bh) as f32,
                        (view.src.size.w / bw) as f32,
                        (view.src.size.h / bh) as f32,
                    ],
                    opaque: opaque as u8 as f32,
                };
                quads.push((quad, texture));
            },
            |_, _, _| true,
        );

        let size = CGSize { width: w.round(), height: h.round() };
        if layer.drawableSize() != size {
            layer.setDrawableSize(size);
        }
        layer.setContentsScale(frame.scale);
        layer.setPresentsWithTransaction(frame.with_transaction);

        let Some(drawable) = layer.nextDrawable() else {
            cmd.commit(); // texture uploads must not be lost
            return false;
        };
        let pass = MTLRenderPassDescriptor::new();
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(&drawable.texture()));
        color.setLoadAction(MTLLoadAction::Clear);
        color.setStoreAction(MTLStoreAction::Store);
        color.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0 });
        let Some(enc) = cmd.renderCommandEncoderWithDescriptor(&pass) else {
            cmd.commit();
            return false;
        };
        enc.setRenderPipelineState(&self.pipeline);
        for (quad, texture) in &quads {
            unsafe {
                enc.setVertexBytes_length_atIndex(NonNull::from(quad).cast(), std::mem::size_of::<Quad>(), 0);
                enc.setFragmentTexture_atIndex(Some(texture), 0);
                enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
            }
        }
        enc.endEncoding();

        if frame.with_transaction {
            cmd.commit();
            cmd.waitUntilScheduled();
            drawable.present();
        } else {
            cmd.presentDrawable(ProtocolObject::from_ref(&*drawable));
            cmd.commit();
        }
        true
    }

    /// Brings a surface's texture up to date with its latest commit. Returns the texture and
    /// whether to ignore alpha.
    fn upload(
        &mut self,
        cmd: &ProtocolObject<dyn MTLCommandBuffer>,
        surface: &WlSurface,
        state: &RendererSurfaceState,
    ) -> Option<(Texture, bool)> {
        let buffer = state.buffer()?;
        let id = surface.id();
        let device = self.device.clone();

        with_pixels(buffer, |pixels| {
            let (format, opaque) = pixel_format(pixels.format)?;
            let size = (pixels.width, pixels.height);
            let cached = self.textures.get(&id).filter(|c| c.size == size && c.format == format);
            let (texture, since) = match cached {
                Some(c) => (c.texture.clone(), Some(c.commit)),
                None => (new_texture(&device, format, size)?, None),
            };

            let commit = state.current_commit();
            if since != Some(commit) {
                // If since is None or too old, damage_since returns the whole buffer.
                let rects: Vec<Rect> = state
                    .damage_since(since)
                    .iter()
                    .filter_map(|r| Rect::clipped(r.loc.x, r.loc.y, r.size.w, r.size.h, size.0, size.1))
                    .collect();
                copy_to_texture(&device, &self.staging, cmd, pixels, &rects, &texture)?;
            }
            self.textures.insert(id, Cached { texture: texture.clone(), size, format, commit });
            Some((texture, opaque))
        })
    }
}

fn new_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    format: MTLPixelFormat,
    (width, height): (usize, usize),
) -> Option<Texture> {
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            format, width, height, false,
        )
    };
    desc.setStorageMode(MTLStorageMode::Private);
    desc.setUsage(MTLTextureUsage::ShaderRead);
    device.newTextureWithDescriptor(&desc)
}

/// Copies the changed area into a staging buffer and has the GPU write it to the texture. Going
/// through the command queue instead of changing the texture directly avoids touching what the
/// previous frame is still reading.
fn copy_to_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    staging: &Staging,
    cmd: &ProtocolObject<dyn MTLCommandBuffer>,
    pixels: &Pixels,
    rects: &[Rect],
    texture: &ProtocolObject<dyn MTLTexture>,
) -> Option<()> {
    let total: usize = rects.iter().map(Rect::byte_len).sum();
    if total == 0 {
        return Some(());
    }
    let buffer = staging.take(device, total)?;
    // Nobody else uses the buffer, and the GPU only reads it once the commands are committed.
    let memory = unsafe { std::slice::from_raw_parts_mut(buffer.contents().as_ptr().cast::<u8>(), total) };
    let blit = cmd.blitCommandEncoder()?;
    let mut offset = 0;
    for rect in rects {
        let written = pixels.copy_rect(*rect, &mut memory[offset..]);
        unsafe {
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &buffer,
                offset,
                rect.width * 4,
                written,
                MTLSize { width: rect.width, height: rect.height, depth: 1 },
                texture,
                0,
                0,
                MTLOrigin { x: rect.x, y: rect.y, z: 0 },
            );
        }
        offset += written;
    }
    blit.endEncoding();
    staging.put_back_after(cmd, buffer);
    Some(())
}

/// Returns the Metal pixel format and whether to ignore alpha.
fn pixel_format(format: wl_shm::Format) -> Option<(MTLPixelFormat, bool)> {
    Some(match format {
        wl_shm::Format::Argb8888 => (MTLPixelFormat::BGRA8Unorm, false),
        wl_shm::Format::Xrgb8888 => (MTLPixelFormat::BGRA8Unorm, true),
        wl_shm::Format::Abgr8888 => (MTLPixelFormat::RGBA8Unorm, false),
        wl_shm::Format::Xbgr8888 => (MTLPixelFormat::RGBA8Unorm, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_is_reused_only_after_the_gpu_is_done() {
        let Some(device) = MTLCreateSystemDefaultDevice() else { return };
        let queue = device.newCommandQueue().unwrap();
        let staging = Staging::default();
        let cmd = queue.commandBuffer().unwrap();
        let first = staging.take(&device, 100).unwrap();
        let address = first.contents();
        staging.put_back_after(&cmd, first);
        assert!(staging.0.lock().unwrap().is_none());

        cmd.commit();
        cmd.waitUntilCompleted();
        assert!(staging.take(&device, 101).unwrap().contents() != address);
        assert!(staging.take(&device, 1).unwrap().contents() != address);
        assert_eq!(staging.take(&device, 50).unwrap().contents(), address);
    }

    #[test]
    fn unused_staging_is_released() {
        let Some(device) = MTLCreateSystemDefaultDevice() else { return };
        let staging = Staging::default();
        let cmd = device.newCommandQueue().unwrap().commandBuffer().unwrap();
        staging.put_back_after(&cmd, staging.take(&device, 100).unwrap());
        cmd.commit();
        cmd.waitUntilCompleted();
        assert!(staging.0.lock().unwrap().is_some());
        std::thread::sleep(STAGING_IDLE * 3 / 2);
        assert!(staging.0.lock().unwrap().is_none());
    }
}
