//! DXGI Desktop Duplication 화면 캡처 + 시스템 소리
use super::codec::{Encoder, Input, Shared};
use super::gpu::{Converter, Gpu, bgra_to_nv12};
use crate::audio::Loopback;
use crate::host::{CaptureOpts, Sink, log};
use crate::proto::now_us;
use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::DeleteObject;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Interface;

pub struct Capture { enc: Arc<Encoder>, kick: Arc<AtomicBool>, stop: Arc<AtomicBool>, thread: Option<std::thread::JoinHandle<()>>, _audio: Option<Loopback> }

impl Capture {
    pub fn start(o: CaptureOpts, sink: Arc<dyn Sink>) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (stop, kick) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (st, k, sk, fps, kbps) = (stop.clone(), kick.clone(), sink.clone(), o.fps, o.kbps);
        let thread = std::thread::Builder::new().name("capture".into()).spawn(move || {
            super::boost_thread();
            match Grabber::new(fps, kbps, sk.clone()) {
                Ok(mut g) => {
                    let _ = tx.send(Ok(Shared(g.enc.clone())));
                    if let Err(e) = g.run(&st, &k) && !st.load(Relaxed) { sk.stopped(format!("{e:#}")) }
                }
                Err(e) => { let _ = tx.send(Err(e)); }
            }
        })?;
        let enc = rx.recv()??.0;
        Ok(Self { enc, kick, stop, thread: Some(thread), _audio: o.audio.then(|| Loopback::start(sink)) })
    }
    pub fn request_key(&self) { self.enc.request_key(); self.kick.store(true, Relaxed) }
    pub fn set_bitrate(&self, kbps: u32) { self.enc.set_bitrate(kbps) }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() { let _ = t.join(); }
    }
}

struct Grabber {
    gpu: Gpu,
    out: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    origin: (i32, i32),
    size: (u32, u32),
    desk: ID3D11Texture2D,
    comp: ID3D11Texture2D,
    staging: Option<ID3D11Texture2D>,
    conv: Option<Converter>,
    enc: Arc<Encoder>,
    fps: u32,
    buf: Vec<u8>,
    hot: (isize, i32, i32), // (커서 핸들, 기준점 x, y)
}

/// UAC나 잠금 화면으로 바뀌면 그 데스크톱에 다시 붙어야 캡처할 수 있다.
fn follow_desktop() {
    unsafe {
        if let Ok(d) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x1000_0000)) {
            let _ = SetThreadDesktop(d);
            let _ = CloseDesktop(d);
        }
    }
}

impl Grabber {
    fn new(fps: u32, kbps: u32, sink: Arc<dyn Sink>) -> Result<Self> {
        super::init_mf()?;
        follow_desktop();
        unsafe {
            let f: IDXGIFactory1 = CreateDXGIFactory1()?;
            // 주 모니터(좌표 0,0)와 그 모니터가 연결된 GPU를 찾는다
            let mut found: Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> = None;
            for a in (0..).map_while(|i| f.EnumAdapters1(i).ok()) {
                for o in (0..).map_while(|i| a.EnumOutputs(i).ok()) {
                    let d = o.GetDesc()?;
                    if !d.AttachedToDesktop.as_bool() { continue }
                    let main = d.DesktopCoordinates.left == 0 && d.DesktopCoordinates.top == 0;
                    if found.is_none() || main { found = Some((a.clone(), o.cast()?, d)) }
                }
            }
            let (a, out, d) = found.context("연결된 모니터가 없습니다")?;
            let gpu = Gpu::new(Some(&a.cast::<IDXGIAdapter>()?))?;
            let dup = out.DuplicateOutput(&gpu.dev).context("화면을 캡처할 수 없습니다")?;
            let m = dup.GetDesc().ModeDesc;
            let size = (m.Width, m.Height);
            // 하드웨어 H.264의 한계인 4096을 넘으면 줄여 보낸다
            let k = (4096.0 / size.0 as f64).min(2304.0 / size.1 as f64).min(1.0);
            let to = ((size.0 as f64 * k) as u32 & !1, (size.1 as f64 * k) as u32 & !1);
            let conv = Converter::new(&gpu, size, to).map_err(|e| log(&format!("GPU 색 변환을 쓸 수 없습니다: {e:#}"))).ok();
            let to = if conv.is_some() { to } else { (size.0 & !1, size.1 & !1) };
            let enc = Arc::new(Encoder::open(conv.as_ref().map(|_| &gpu), to, fps, kbps, sink)?);
            let rt = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
            let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
            let desk = gpu.texture(size.0, size.1, bgra, rt, D3D11_USAGE_DEFAULT, 0, 0)?;
            let comp = gpu.texture(size.0, size.1, bgra, rt, D3D11_USAGE_DEFAULT, 0, D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32)?;
            let staging = if conv.is_none() { Some(gpu.texture(size.0, size.1, bgra, 0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32, 0)?) } else { None };
            log(&format!("화면 {}x{} → {}x{}", size.0, size.1, to.0, to.1));
            Ok(Self { gpu, out, dup: Some(dup), origin: (d.DesktopCoordinates.left, d.DesktopCoordinates.top), size, desk, comp, staging, conv, enc, fps, buf: vec![], hot: (0, 0, 0) })
        }
    }

    fn run(&mut self, stop: &AtomicBool, kick: &AtomicBool) -> Result<()> {
        let mut freq = 0i64;
        unsafe { QueryPerformanceFrequency(&mut freq)? }
        // 모니터 주사율과 거의 같은 fps에서 프레임을 건너뛰지 않도록 여유를 둔다
        let gap = 1_000_000 / self.fps as u64 * 8 / 10;
        let (mut last, mut extra, mut have, mut lost_at) = (0u64, 6, false, 0u64);
        let mut dirty: Option<u64> = None; // 아직 보내지 않은 변화가 화면에 나타난 시각
        while !stop.load(Relaxed) {
            let Some(dup) = self.dup.clone() else {
                // 해상도 변경, 전체 화면 전환, 보안 화면 등으로 끊긴 경우
                follow_desktop();
                match unsafe { self.out.DuplicateOutput(&self.gpu.dev) } {
                    Ok(d) => {
                        let m = unsafe { d.GetDesc().ModeDesc };
                        if (m.Width, m.Height) != self.size { bail!("화면 해상도가 바뀌어 다시 시작합니다") }
                        self.dup = Some(d);
                    }
                    Err(_) => {
                        if lost_at == 0 { lost_at = now_us() }
                        if now_us() - lost_at > 5_000_000 { bail!("화면을 다시 캡처할 수 없습니다") }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
                continue;
            };
            lost_at = 0;
            let wait = if dirty.is_some() { (last + gap).saturating_sub(now_us()).div_ceil(1000).min(20) as u32 } else { 15 };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            match unsafe { dup.AcquireNextFrame(wait, &mut info, &mut res) } {
                Ok(()) => unsafe {
                    if info.LastPresentTime != 0 && let Some(r) = &res {
                        self.gpu.ctx.CopyResource(&self.desk, &r.cast::<ID3D11Texture2D>()?);
                        have = true;
                    }
                    drop(res);
                    let _ = dup.ReleaseFrame();
                    let at = info.LastPresentTime.max(info.LastMouseUpdateTime);
                    if at != 0 {
                        let mut q = 0;
                        QueryPerformanceCounter(&mut q)?;
                        let (now, age) = (now_us(), ((q - at).max(0) as i128 * 1_000_000 / freq as i128) as u64);
                        dirty.get_or_insert(now - age.min(now - 1));
                        extra = 0;
                    }
                },
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL => { self.dup = None; continue }
                Err(e) => return Err(e.into()),
            }
            if !have { continue }
            let now = now_us();
            if let Some(at) = dirty && now >= last + gap {
                self.send(at)?;
                (last, dirty) = (now, None);
            } else if dirty.is_none() && (kick.swap(false, Relaxed) || extra < 6 && now - last > 50_000) {
                // 키프레임 요청에 바로 답하고, 멈춘 화면은 몇 번 더 보내 선명하게 한다
                self.send(0)?;
                (last, extra) = (now, extra + 1);
            }
        }
        Ok(())
    }

    fn send(&mut self, at: u64) -> Result<()> {
        unsafe { self.gpu.ctx.CopyResource(&self.comp, &self.desk) }
        self.cursor();
        if let Some(c) = &mut self.conv {
            let t = c.convert(&self.comp)?;
            if self.enc.gpu_input { self.enc.encode(Input::Tex(&t), at) }
            else { c.download(&t, &mut self.buf)?; self.enc.encode(Input::Nv12(&self.buf), at) }
        } else if let Some(st) = &self.staging {
            let (w, h) = (self.size.0 as usize & !1, self.size.1 as usize & !1);
            unsafe { self.gpu.ctx.CopyResource(st, &self.comp) }
            let buf = &mut self.buf;
            self.gpu.read(st, self.size.1 as usize, |b, s| bgra_to_nv12(b, s, w, h, buf))?;
            self.enc.encode(Input::Nv12(&self.buf), at);
        }
        Ok(())
    }

    /// 화면 복제에는 마우스 커서가 없으므로 직접 그린다.
    fn cursor(&mut self) {
        unsafe {
            let mut i = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
            if GetCursorInfo(&mut i).is_err() || i.flags != CURSOR_SHOWING { return }
            if self.hot.0 != i.hCursor.0 as isize {
                let mut n = ICONINFO::default();
                if GetIconInfo(i.hCursor.into(), &mut n).is_err() { return }
                let _ = DeleteObject(n.hbmMask.into());
                if !n.hbmColor.is_invalid() { let _ = DeleteObject(n.hbmColor.into()); }
                self.hot = (i.hCursor.0 as isize, n.xHotspot as i32, n.yHotspot as i32);
            }
            let Ok(s) = self.comp.cast::<IDXGISurface1>() else { return };
            if let Ok(dc) = s.GetDC(false) {
                let (x, y) = (i.ptScreenPos.x - self.origin.0 - self.hot.1, i.ptScreenPos.y - self.origin.1 - self.hot.2);
                let _ = DrawIconEx(dc, x, y, i.hCursor.into(), 0, 0, 0, None, DI_NORMAL);
                let _ = s.ReleaseDC(None);
            }
        }
    }
}
