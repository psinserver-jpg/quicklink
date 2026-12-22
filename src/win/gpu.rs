//! D3D11 장치와 BGRA → NV12 변환
use anyhow::{Context, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

#[derive(Clone)]
pub struct Gpu { pub dev: ID3D11Device, pub ctx: ID3D11DeviceContext }

impl Gpu {
    pub fn new(adapter: Option<&IDXGIAdapter>) -> Result<Self> {
        let make = |ty, flags| unsafe {
            let (mut d, mut c) = (None, None);
            D3D11CreateDevice(adapter, ty, HMODULE::default(), flags, Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                              D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut c)).map(|_| (d.unwrap(), c.unwrap()))
        };
        let bgra = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let hw = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
        let mut r = make(hw, bgra | D3D11_CREATE_DEVICE_VIDEO_SUPPORT).or_else(|_| make(hw, bgra));
        if adapter.is_none() { r = r.or_else(|_| make(D3D_DRIVER_TYPE_WARP, bgra)) }
        let (dev, ctx) = r.context("D3D11 장치를 만들 수 없습니다")?;
        unsafe {
            // 코덱이 다른 스레드에서 같은 장치를 쓴다
            let _ = dev.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let x = dev.cast::<IDXGIDevice1>()?;
            let _ = x.SetMaximumFrameLatency(1);
            let _ = x.SetGPUThreadPriority(7);
        }
        Ok(Self { dev, ctx })
    }

    pub fn texture(&self, w: u32, h: u32, format: DXGI_FORMAT, bind: u32, usage: D3D11_USAGE, cpu: u32, misc: u32) -> Result<ID3D11Texture2D> {
        let d = D3D11_TEXTURE2D_DESC { Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: format, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                                       Usage: usage, BindFlags: bind, CPUAccessFlags: cpu, MiscFlags: misc };
        let mut t = None;
        unsafe { self.dev.CreateTexture2D(&d, None, Some(&mut t)) }.context("텍스처를 만들 수 없습니다")?;
        Ok(t.unwrap())
    }

    /// GPU 텍스처를 CPU에서 읽는다. f(포인터, 줄 간격, 전체 바이트 수)
    pub fn read<R>(&self, staging: &ID3D11Texture2D, height: usize, f: impl FnOnce(&[u8], usize) -> R) -> Result<R> {
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let r = f(std::slice::from_raw_parts(m.pData as *const u8, m.RowPitch as usize * height), m.RowPitch as usize);
            self.ctx.Unmap(staging, 0);
            Ok(r)
        }
    }
}

/// 비디오 프로세서로 하는 크기·색 변환 (BT.709 제한 범위)
pub struct Converter {
    vd: ID3D11VideoDevice,
    vc: ID3D11VideoContext,
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    gpu: Gpu,
    size: (u32, u32),
    pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    input: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
}
impl Converter {
    pub fn new(gpu: &Gpu, from: (u32, u32), to: (u32, u32)) -> Result<Self> {
        unsafe {
            let (vd, vc) = (gpu.dev.cast::<ID3D11VideoDevice>()?, gpu.ctx.cast::<ID3D11VideoContext>()?);
            let r = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let d = D3D11_VIDEO_PROCESSOR_CONTENT_DESC { InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, InputFrameRate: r, InputWidth: from.0, InputHeight: from.1,
                OutputFrameRate: r, OutputWidth: to.0, OutputHeight: to.1, Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED };
            let en = vd.CreateVideoProcessorEnumerator(&d)?;
            let vp = vd.CreateVideoProcessor(&en, 0)?;
            // 비트: 2 = BT.709 행렬, 4 = 16~235 범위
            vc.VideoProcessorSetStreamColorSpace(&vp, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
            vc.VideoProcessorSetOutputColorSpace(&vp, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 | 1 << 4 });
            vc.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            let mut pool = vec![];
            // 인코더가 앞 프레임을 읽는 동안 덮어쓰지 않도록 여러 장을 돌려 쓴다
            for _ in 0..6 {
                let t = gpu.texture(to.0, to.1, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET.0 as u32, D3D11_USAGE_DEFAULT, 0, 0)?;
                let o = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
                let mut v = None;
                vd.CreateVideoProcessorOutputView(&t, &en, &o, Some(&mut v))?;
                pool.push((t, v.unwrap()));
            }
            Ok(Self { vd, vc, en, vp, gpu: gpu.clone(), size: to, pool, next: 0, input: None })
        }
    }
    pub fn convert(&mut self, src: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        unsafe {
            if self.input.as_ref().is_none_or(|i| i.0 != *src) {
                let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { FourCC: 0, ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
                let mut v = None;
                self.vd.CreateVideoProcessorInputView(src, &self.en, &d, Some(&mut v))?;
                self.input = Some((src.clone(), v.unwrap()));
            }
            self.next = (self.next + 1) % self.pool.len();
            let (t, ov) = &self.pool[self.next];
            let view = self.input.as_ref().unwrap().1.clone();
            let mut s = D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: std::mem::ManuallyDrop::new(Some(view)), ..Default::default() };
            let r = self.vc.VideoProcessorBlt(&self.vp, ov, 0, std::slice::from_ref(&s));
            std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
            r?;
            Ok(t.clone())
        }
    }
    /// 변환한 NV12를 CPU로 읽는다(하드웨어 인코더가 없을 때).
    pub fn download(&self, t: &ID3D11Texture2D, out: &mut Vec<u8>) -> Result<()> {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let st = self.gpu.texture(self.size.0, self.size.1, DXGI_FORMAT_NV12, 0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32, 0)?;
        unsafe { self.gpu.ctx.CopyResource(&st, t) }
        self.gpu.read(&st, h * 3 / 2, |b, s| { out.clear(); for r in 0..h * 3 / 2 { out.extend(&b[r * s..r * s + w]) } })
    }
}

/// 비디오 프로세서가 없는 환경(가상 머신 등)용 CPU 변환. 크기는 바꾸지 않는다.
pub fn bgra_to_nv12(b: &[u8], stride: usize, w: usize, h: usize, out: &mut Vec<u8>) {
    out.resize(w * h * 3 / 2, 0);
    let (y, uv) = out.split_at_mut(w * h);
    for r in 0..h {
        let row = &b[r * stride..r * stride + w * 4];
        for (c, p) in row.chunks_exact(4).enumerate() {
            let (bl, g, rd) = (p[0] as i32, p[1] as i32, p[2] as i32);
            y[r * w + c] = (16 + ((47 * rd + 157 * g + 16 * bl + 128) >> 8)) as u8;
            if r & 1 == 0 && c & 1 == 0 {
                uv[r / 2 * w + c] = (128 + ((-26 * rd - 87 * g + 112 * bl + 128) >> 8)) as u8;
                uv[r / 2 * w + c + 1] = (128 + ((112 * rd - 102 * g - 10 * bl + 128) >> 8)) as u8;
            }
        }
    }
}
#[test]
fn 색_변환() {
    let mut o = vec![];
    for (c, want) in [([0u8, 0, 255, 0], (63, 102, 240)), ([255, 255, 255, 0], (235, 128, 128)), ([0, 0, 0, 0], (16, 128, 128))] {
        bgra_to_nv12(&c.repeat(4), 8, 2, 2, &mut o);
        for (a, b) in [(o[0], want.0), (o[4], want.1), (o[5], want.2)] { assert!(a.abs_diff(b) <= 1, "{o:?} {want:?}") }
    }
}
