//! D3D11로 바로 표시(수직동기 끔, 화면 찢어짐 허용)
use super::codec::{Picture, Pixels, view_gpu};
use super::gpu::Gpu;
use anyhow::{Context, Result, anyhow, bail};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s};

const SHADER: &str = "
struct V { float4 p : SV_Position; float2 t : T; };
V vs(uint i : SV_VertexID) { V o; o.t = float2(i & 1, i >> 1); o.p = float4(o.t.x * 2 - 1, 1 - o.t.y * 2, 0, 1); return o; }
Texture2D<float> y : register(t0); Texture2D<float2> c : register(t1); SamplerState sm : register(s0);
float4 ps(V v) : SV_Target {
    float l = (y.Sample(sm, v.t) - 16.0 / 255) * (255.0 / 219);
    float2 u = (c.Sample(sm, v.t) - 128.0 / 255) * (255.0 / 224);
    return float4(l + 1.5748 * u.y, l - 0.1873 * u.x - 0.4681 * u.y, l + 1.8556 * u.x, 1);
}";

pub struct Renderer {
    gpu: Gpu,
    chain: IDXGISwapChain1,
    tearing: bool,
    size: (u32, u32),
    target: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    /// CPU로 해독했을 때 올려 둘 (밝기, 색) 텍스처
    upload: Option<(ID3D11Texture2D, ID3D11Texture2D, usize, usize)>,
}
unsafe impl Send for Renderer {}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    unsafe {
        let (mut b, mut e) = (None, None);
        let r = D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), None, None, None, entry, target, 0, 0, &mut b, Some(&mut e));
        let bytes = |b: &ID3DBlob| std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec();
        r.map_err(|x| anyhow!("셰이더 오류: {x} {}", e.map_or(String::new(), |e| String::from_utf8_lossy(&bytes(&e)).into_owned())))?;
        Ok(bytes(&b.context("셰이더 없음")?))
    }
}

impl Renderer {
    pub fn new(win: &winit::window::Window) -> Result<Self> {
        let RawWindowHandle::Win32(h) = win.window_handle()?.as_raw() else { bail!("창 형식 오류") };
        let hwnd = HWND(h.hwnd.get() as *mut _);
        let gpu = view_gpu()?;
        unsafe {
            let f: IDXGIFactory2 = gpu.dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let mut t = windows::core::BOOL(0);
            if let Ok(f5) = f.cast::<IDXGIFactory5>() { let _ = f5.CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING, &mut t as *mut _ as *mut _, 4); }
            let tearing = t.as_bool();
            let d = DXGI_SWAP_CHAIN_DESC1 { Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2, Scaling: DXGI_SCALING_NONE, SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, Flags: Self::flags(tearing).0 as u32, ..Default::default() };
            let chain = f.CreateSwapChainForHwnd(&gpu.dev, hwnd, &d, None, None).context("표시 화면을 만들 수 없습니다")?;
            let _ = f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let (v, p) = (compile(s!("vs"), s!("vs_5_0"))?, compile(s!("ps"), s!("ps_5_0"))?);
            let (mut vs, mut ps, mut sampler) = (None, None, None);
            gpu.dev.CreateVertexShader(&v, None, Some(&mut vs))?;
            gpu.dev.CreatePixelShader(&p, None, Some(&mut ps))?;
            let a = D3D11_TEXTURE_ADDRESS_CLAMP;
            gpu.dev.CreateSamplerState(&D3D11_SAMPLER_DESC { Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR, AddressU: a, AddressV: a, AddressW: a, MaxLOD: f32::MAX, ..Default::default() }, Some(&mut sampler))?;
            Ok(Self { gpu, chain, tearing, size: (0, 0), target: None, vs: vs.unwrap(), ps: ps.unwrap(), sampler: sampler.unwrap(), upload: None })
        }
    }
    fn flags(tearing: bool) -> DXGI_SWAP_CHAIN_FLAG { if tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) } }

    fn view(&self, t: &ID3D11Texture2D, f: DXGI_FORMAT) -> Result<Option<ID3D11ShaderResourceView>> {
        let d = D3D11_SHADER_RESOURCE_VIEW_DESC { Format: f, ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } } };
        let mut v = None;
        unsafe { self.gpu.dev.CreateShaderResourceView(t, Some(&d), Some(&mut v))? }
        Ok(v)
    }

    fn views(&mut self, p: &Picture) -> Result<[Option<ID3D11ShaderResourceView>; 2]> {
        let (r, rg) = (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM);
        match &p.px {
            Pixels::Gpu(t) => Ok([self.view(t, r)?, self.view(t, rg)?]),
            Pixels::Cpu(b, stride, rows) => {
                if self.upload.as_ref().is_none_or(|u| (u.2, u.3) != (p.width, p.height)) {
                    let (w, h, bind) = (p.width as u32, p.height as u32, D3D11_BIND_SHADER_RESOURCE.0 as u32);
                    self.upload = Some((self.gpu.texture(w, h, r, bind, D3D11_USAGE_DEFAULT, 0, 0)?, self.gpu.texture(w / 2, h / 2, rg, bind, D3D11_USAGE_DEFAULT, 0, 0)?, p.width, p.height));
                }
                let u = self.upload.as_ref().unwrap();
                if b.len() < stride * rows + stride * p.height / 2 { bail!("해독 결과가 짧습니다") }
                unsafe {
                    self.gpu.ctx.UpdateSubresource(&u.0, 0, None, b.as_ptr().cast(), *stride as u32, 0);
                    self.gpu.ctx.UpdateSubresource(&u.1, 0, None, b[stride * rows..].as_ptr().cast(), *stride as u32, 0);
                }
                Ok([self.view(&u.0, r)?, self.view(&u.1, rg)?])
            }
        }
    }

    /// `pic`이 없으면 검은 화면을 그린다. (w, h)는 창의 실제 픽셀 크기.
    pub fn draw(&mut self, pic: Option<&Picture>, w: u32, h: u32) -> Result<()> {
        if w == 0 || h == 0 { return Ok(()) } // 최소화됨
        unsafe {
            let ctx = self.gpu.ctx.clone();
            if self.size != (w, h) || self.target.is_none() {
                self.target = None;
                ctx.OMSetRenderTargets(None, None);
                self.chain.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, Self::flags(self.tearing))?;
                let b: ID3D11Texture2D = self.chain.GetBuffer(0)?;
                let mut t = None;
                self.gpu.dev.CreateRenderTargetView(&b, None, Some(&mut t))?;
                (self.target, self.size) = (t, (w, h));
            }
            ctx.ClearRenderTargetView(self.target.as_ref().unwrap(), &[0.0, 0.0, 0.0, 1.0]);
            if let Some(p) = pic {
                let v = self.views(p)?;
                let r = crate::viewer::fit(p.width as f64, p.height as f64, w as f64, h as f64);
                ctx.OMSetRenderTargets(Some(&[self.target.clone()]), None);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: r.0 as f32, TopLeftY: r.1 as f32, Width: r.2 as f32, Height: r.3 as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
                ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                ctx.VSSetShader(&self.vs, None);
                ctx.PSSetShader(&self.ps, None);
                ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                ctx.PSSetShaderResources(0, Some(&v));
                ctx.Draw(4, 0);
                ctx.PSSetShaderResources(0, Some(&[None, None]));
            }
            self.chain.Present(0, if self.tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) }).ok()?;
        }
        Ok(())
    }
}
