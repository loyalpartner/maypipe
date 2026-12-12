//! 把 Wayland surface 的共享内存画面传到 GPU 纹理，再合成进窗口的 CAMetalLayer。

use std::{collections::HashMap, ptr::NonNull};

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

use crate::wayland::shm::{with_pixels, Pixels, Rect};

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
}

pub struct Frame {
    /// 窗口左上角对应的 surface 坐标（xdg window geometry 的原点）。
    pub origin: Point<i32, Logical>,
    /// 窗口内容区大小，单位是点。
    pub size: (f64, f64),
    pub scale: f64,
    /// 和 CoreAnimation 事务一起上屏，窗口缩放时边框与内容才不会错位。
    pub with_transaction: bool,
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let device = MTLCreateSystemDefaultDevice().ok_or("这台机器没有可用的 Metal 设备")?;
        let queue = device.newCommandQueue().ok_or("创建 Metal 命令队列失败")?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADER), None)
            .map_err(|e| format!("编译着色器失败: {e}"))?;

        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(library.newFunctionWithName(&NSString::from_str("vs")).as_deref());
        desc.setFragmentFunction(library.newFunctionWithName(&NSString::from_str("fs")).as_deref());
        let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        color.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        // Wayland 的像素是预乘 alpha。
        color.setBlendingEnabled(true);
        color.setSourceRGBBlendFactor(MTLBlendFactor::One);
        color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
        color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&desc)
            .map_err(|e| format!("创建渲染管线失败: {e}"))?;

        Ok(Self { device, queue, pipeline, textures: HashMap::new() })
    }

    pub fn new_layer(&self) -> Retained<CAMetalLayer> {
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&self.device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setOpaque(false);
        // 缩放途中旧画面保持左上角对齐，不拉伸。视图是翻转的，所以图层的 bottom 才是视觉上的顶部。
        layer.setContentsGravity(unsafe { objc2_quartz_core::kCAGravityBottomLeft });
        layer
    }

    pub fn forget(&mut self, surface: &ObjectId) {
        self.textures.remove(surface);
    }

    /// 合成一棵 surface 树。返回 false 表示这次没拿到 drawable，需要重画。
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
            cmd.commit(); // 纹理上传不能丢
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

    /// 让 surface 的纹理跟上最新提交。返回纹理，以及是否应忽略 alpha。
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
                // since 为 None 或太旧时，damage_since 返回整个 buffer。
                let rects: Vec<Rect> = state
                    .damage_since(since)
                    .iter()
                    .filter_map(|r| Rect::clipped(r.loc.x, r.loc.y, r.size.w, r.size.h, size.0, size.1))
                    .collect();
                copy_to_texture(&device, cmd, pixels, &rects, &texture)?;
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

/// 把变化的区域拷进暂存缓冲，再由 GPU 写入纹理；
/// 走命令队列而不是直接改纹理，避免改到上一帧还在读的内容。
fn copy_to_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    cmd: &ProtocolObject<dyn MTLCommandBuffer>,
    pixels: &Pixels,
    rects: &[Rect],
    texture: &ProtocolObject<dyn MTLTexture>,
) -> Option<()> {
    let total: usize = rects.iter().map(Rect::byte_len).sum();
    if total == 0 {
        return Some(());
    }
    let staging = device.newBufferWithLength_options(total, MTLResourceOptions::StorageModeShared)?;
    // 缓冲刚建好，GPU 要到命令提交后才会读它。
    let memory = unsafe { std::slice::from_raw_parts_mut(staging.contents().as_ptr().cast::<u8>(), total) };
    let blit = cmd.blitCommandEncoder()?;
    let mut offset = 0;
    for rect in rects {
        let written = pixels.copy_rect(*rect, &mut memory[offset..]);
        unsafe {
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &staging,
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
    Some(())
}

/// 返回 Metal 像素格式，以及是否应忽略 alpha。
fn pixel_format(format: wl_shm::Format) -> Option<(MTLPixelFormat, bool)> {
    Some(match format {
        wl_shm::Format::Argb8888 => (MTLPixelFormat::BGRA8Unorm, false),
        wl_shm::Format::Xrgb8888 => (MTLPixelFormat::BGRA8Unorm, true),
        wl_shm::Format::Abgr8888 => (MTLPixelFormat::RGBA8Unorm, false),
        wl_shm::Format::Xbgr8888 => (MTLPixelFormat::RGBA8Unorm, true),
        _ => return None,
    })
}
