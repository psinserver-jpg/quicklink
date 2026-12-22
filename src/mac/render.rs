//! Metal로 바로 표시(수직동기 끔)
use super::Picture;
use anyhow::{Result, anyhow, bail};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSView;
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_video::*;
use objc2_foundation::NSString;
use objc2_metal::*;
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::collections::VecDeque;
use std::ptr::{self, NonNull};

const SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V { float4 p [[position]]; float2 t; };
vertex V vs(uint i [[vertex_id]]) { float2 t = float2(i & 1, i >> 1); return { float4(t.x * 2 - 1, 1 - t.y * 2, 0, 1), t }; }
fragment float4 fs(V v [[stage_in]], texture2d<float> y [[texture(0)]], texture2d<float> c [[texture(1)]]) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float l = (y.sample(s, v.t).r - 16.0 / 255) * (255.0 / 219);
    float2 u = (c.sample(s, v.t).rg - 128.0 / 255) * (255.0 / 224);
    return float4(l + 1.5748 * u.y, l - 0.1873 * u.x - 0.4681 * u.y, l + 1.8556 * u.x, 1);
}"#;

pub struct Renderer {
    layer: Retained<CAMetalLayer>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipe: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    cache: CFRetained<CVMetalTextureCache>,
    /// GPU가 읽는 동안 화면 버퍼가 재사용되지 않게 잡아 둔다
    hold: VecDeque<[CFRetained<CVMetalTexture>; 2]>,
}
unsafe impl Send for Renderer {}

impl Renderer {
    /// 창을 만든 스레드(메인)에서 부른다. 그 뒤에는 다른 스레드로 옮겨 쓸 수 있다.
    pub fn new(win: &winit::window::Window) -> Result<Self> {
        let RawWindowHandle::AppKit(h) = win.window_handle()?.as_raw() else { bail!("창 형식 오류") };
        let view = unsafe { h.ns_view.cast::<NSView>().as_ref() };
        let dev = MTLCreateSystemDefaultDevice().ok_or_else(|| anyhow!("Metal을 쓸 수 없습니다"))?;
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&dev));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        let srgb = unsafe { objc2_core_graphics::CGColorSpace::with_name(Some(objc2_core_graphics::kCGColorSpaceSRGB)) };
        layer.setColorspace(srgb.as_deref());
        layer.setDisplaySyncEnabled(false);
        layer.setMaximumDrawableCount(3);
        layer.setAllowsNextDrawableTimeout(true);
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        let err = |e: Retained<objc2_foundation::NSError>| anyhow!("{}", e.localizedDescription());
        let lib = dev.newLibraryWithSource_options_error(&NSString::from_str(SHADER), None).map_err(err)?;
        let d = MTLRenderPipelineDescriptor::new();
        d.setVertexFunction(lib.newFunctionWithName(&NSString::from_str("vs")).as_deref());
        d.setFragmentFunction(lib.newFunctionWithName(&NSString::from_str("fs")).as_deref());
        unsafe { d.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        let pipe = dev.newRenderPipelineStateWithDescriptor_error(&d).map_err(err)?;
        let mut c: *mut CVMetalTextureCache = ptr::null_mut();
        unsafe { CVMetalTextureCache::create(None, None, &dev, None, NonNull::from(&mut c)) };
        let cache = unsafe { CFRetained::from_raw(NonNull::new(c).ok_or_else(|| anyhow!("텍스처 캐시 오류"))?) };
        Ok(Self { queue: dev.newCommandQueue().ok_or_else(|| anyhow!("Metal 오류"))?, layer, pipe, cache, hold: VecDeque::new() })
    }

    /// `pic`이 없으면 검은 화면을 그린다. (w, h)는 창의 실제 픽셀 크기.
    pub fn draw(&mut self, pic: Option<&Picture>, w: u32, h: u32) -> Result<()> {
        objc2::rc::autoreleasepool(|_| {
            let size = CGSize { width: w.max(1) as f64, height: h.max(1) as f64 };
            if self.layer.drawableSize() != size { self.layer.setDrawableSize(size) }
            let tex = |plane, fmt| -> Option<_> {
                let b = &pic?.buf.0;
                let mut t: *mut CVMetalTexture = ptr::null_mut();
                unsafe {
                    CVMetalTextureCache::create_texture_from_image(None, &self.cache, b, None, fmt, CVPixelBufferGetWidthOfPlane(b, plane),
                                                                   CVPixelBufferGetHeightOfPlane(b, plane), plane, NonNull::from(&mut t));
                    let t = CFRetained::from_raw(NonNull::new(t)?);
                    Some((CVMetalTextureGetTexture(&t)?, t))
                }
            };
            let (y, c) = (tex(0, MTLPixelFormat::R8Unorm), tex(1, MTLPixelFormat::RG8Unorm));
            let Some(target) = self.layer.nextDrawable() else { return Ok(()) };
            let pass = MTLRenderPassDescriptor::new();
            let a = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            a.setTexture(Some(&target.texture()));
            a.setLoadAction(MTLLoadAction::Clear);
            a.setStoreAction(MTLStoreAction::Store);
            a.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 1.0 });
            let cb = self.queue.commandBuffer().ok_or_else(|| anyhow!("Metal 오류"))?;
            let e = cb.renderCommandEncoderWithDescriptor(&pass).ok_or_else(|| anyhow!("Metal 오류"))?;
            if let (Some(p), Some(y), Some(c)) = (pic, &y, &c) {
                let r = crate::viewer::fit(p.width as f64, p.height as f64, w as f64, h as f64);
                e.setViewport(MTLViewport { originX: r.0, originY: r.1, width: r.2, height: r.3, znear: 0.0, zfar: 1.0 });
                e.setRenderPipelineState(&self.pipe);
                unsafe {
                    e.setFragmentTexture_atIndex(Some(&y.0), 0);
                    e.setFragmentTexture_atIndex(Some(&c.0), 1);
                    e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
                }
            }
            e.endEncoding();
            cb.presentDrawable(ProtocolObject::from_ref(&*target));
            cb.commit();
            if let (Some(y), Some(c)) = (y, c) { self.hold.push_back([y.1, c.1]) }
            if self.hold.len() > 3 { self.hold.pop_front(); }
            Ok(())
        })
    }
}
