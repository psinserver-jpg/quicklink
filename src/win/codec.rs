//! Media Foundation H.264 인코더와 디코더
use super::gpu::Gpu;
use crate::host::Sink;
use crate::proto::{Encoded, nals};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

/// 스레드에 묶이지 않는(또는 잠금으로 보호하는) COM 객체를 옮기기 위한 껍데기
pub(super) struct Shared<T>(pub T);
unsafe impl<T> Send for Shared<T> {}
unsafe impl<T> Sync for Shared<T> {}

/// 해독과 표시가 함께 쓰는 장치
pub(super) fn view_gpu() -> Result<Gpu> {
    static G: OnceLock<Option<Shared<Gpu>>> = OnceLock::new();
    G.get_or_init(|| Gpu::new(None).map_err(|e| crate::host::log(&format!("{e:#}"))).ok().map(Shared))
        .as_ref().map(|g| g.0.clone()).context("D3D11을 쓸 수 없습니다")
}

fn pair(a: u32, b: u32) -> u64 { (a as u64) << 32 | b as u64 }

fn video_type(sub: &GUID, w: u32, h: u32, fps: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, sub)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        Ok(t)
    }
}

fn manager(gpu: &Gpu) -> windows::core::Result<IMFDXGIDeviceManager> {
    unsafe {
        let (mut token, mut m) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut m)?;
        let m = m.unwrap();
        m.ResetDevice(&gpu.dev, token)?;
        Ok(m)
    }
}

fn memory_sample(b: &[u8]) -> windows::core::Result<IMFSample> {
    unsafe {
        let (s, m) = (MFCreateSample()?, MFCreateMemoryBuffer(b.len() as u32)?);
        let mut p = std::ptr::null_mut();
        m.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(b.as_ptr(), p, b.len());
        m.Unlock()?;
        m.SetCurrentLength(b.len() as u32)?;
        s.AddBuffer(&m)?;
        Ok(s)
    }
}

fn sample_bytes(s: &IMFSample) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let m = s.ConvertToContiguousBuffer()?;
        let (mut p, mut n) = (std::ptr::null_mut(), 0);
        m.Lock(&mut p, None, Some(&mut n))?;
        let v = std::slice::from_raw_parts(p, n as usize).to_vec();
        m.Unlock()?;
        Ok(v)
    }
}

/// 출력 하나를 꺼낸다. 아직 없으면 Ok(None).
fn pull(t: &IMFTransform) -> windows::core::Result<Option<IMFSample>> {
    unsafe {
        let info = t.GetOutputStreamInfo(0)?;
        let own = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
        let sample = if own { None } else {
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
            Some(s)
        };
        let mut o = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
        let mut st = 0;
        let r = t.ProcessOutput(0, &mut o, &mut st);
        let s = ManuallyDrop::take(&mut o[0].pSample);
        ManuallyDrop::drop(&mut o[0].pEvents);
        match r {
            Ok(()) => Ok(s),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---- 인코더 ----
pub enum Input<'a> { Tex(&'a ID3D11Texture2D), Nv12(&'a [u8]) }

#[derive(Default)]
struct Queue {
    /// 비동기 인코더가 지금 받을 수 있는 입력 수
    credit: u32,
    pending: Option<(Shared<IMFSample>, u64)>,
    force: bool,
    pts: i64,
    sent: VecDeque<(i64, u64)>, // (pts, 캡처 시각)
}

struct Core {
    t: Shared<IMFTransform>,
    api: Option<Shared<ICodecAPI>>,
    q: Mutex<Queue>,
    sink: Arc<dyn Sink>,
    size: (u32, u32),
    step: i64,
    stop: AtomicBool,
}

pub struct Encoder { c: Arc<Core>, is_async: bool, pub gpu_input: bool, last: Mutex<Vec<u8>>, _mgr: Option<Shared<IMFDXGIDeviceManager>> }

fn set(api: &Option<Shared<ICodecAPI>>, k: &GUID, v: VARIANT) -> bool { api.as_ref().is_some_and(|a| unsafe { a.0.SetValue(k, &v).is_ok() }) }

impl Encoder {
    /// 메모리에서 NV12를 받는 인코더(테스트 화면용)
    pub fn new(w: usize, h: usize, fps: u32, kbps: u32, sink: Arc<dyn Sink>) -> Result<Self> { Self::open(None, (w as u32, h as u32), fps, kbps, sink) }

    pub fn open(gpu: Option<&Gpu>, size: (u32, u32), fps: u32, kbps: u32, sink: Arc<dyn Sink>) -> Result<Self> {
        super::init_mf()?;
        // GPU마다 인코더가 따로 있으므로, 이 화면의 GPU에서 열리는 것을 찾는다
        if gpu.is_some() {
            for a in enumerate(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)? {
                let name = friendly(&a);
                match unsafe { a.ActivateObject::<IMFTransform>() }.map_err(anyhow::Error::from).and_then(|t| Self::setup(t, gpu, size, fps, kbps, sink.clone())) {
                    Ok(e) => { crate::host::log(&format!("하드웨어 인코더: {name}")); return Ok(e) }
                    Err(e) => crate::host::log(&format!("{name}을(를) 쓸 수 없습니다: {e:#}")),
                }
            }
        }
        for a in enumerate(MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER)? {
            let t = unsafe { a.ActivateObject::<IMFTransform>()? };
            if let Ok(e) = Self::setup(t, None, size, fps, kbps, sink.clone()) {
                crate::host::log("하드웨어 인코더 없이 CPU로 인코딩합니다. 지연과 CPU 사용량이 늘어납니다.");
                return Ok(e);
            }
        }
        bail!("H.264 인코더가 없습니다. Windows N 버전이면 '미디어 기능 팩'을 설치하세요.")
    }

    fn setup(t: IMFTransform, gpu: Option<&Gpu>, (w, h): (u32, u32), fps: u32, kbps: u32, sink: Arc<dyn Sink>) -> Result<Self> {
        unsafe {
            let at = t.GetAttributes().ok();
            let is_async = at.as_ref().is_some_and(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0);
            if let Some(a) = &at {
                if is_async { a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)? }
                let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let mgr = match gpu {
                Some(g) => {
                    let m = manager(g)?;
                    t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize).context("이 GPU용이 아닙니다")?;
                    Some(Shared(m))
                }
                None => None,
            };
            let api = t.cast::<ICodecAPI>().ok().map(Shared);
            let conf = || {
                set(&api, &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
                set(&api, &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(kbps * 1000));
                set(&api, &CODECAPI_AVLowLatencyMode, VARIANT::from(true));
                set(&api, &CODECAPI_AVEncCommonLowLatency, VARIANT::from(true));
                set(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
                // 키프레임은 요청할 때만 만든다
                set(&api, &CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps * 600));
            };
            conf();
            let out = video_type(&MFVideoFormat_H264, w, h, fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, kbps * 1000)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            t.SetOutputType(0, &out, 0).context("출력 형식")?;
            t.SetInputType(0, &video_type(&MFVideoFormat_NV12, w, h, fps)?, 0).context("입력 형식")?;
            conf(); // 형식을 정한 뒤에만 받아들이는 드라이버도 있다
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let c = Arc::new(Core { t: Shared(t), api, q: Mutex::new(Queue { force: true, ..Default::default() }), sink, size: (w, h),
                                    step: 10_000_000 / fps as i64, stop: false.into() });
            if is_async {
                let c = c.clone();
                std::thread::Builder::new().name("encoder".into()).spawn(move || { super::boost_thread(); c.events() })?;
            }
            Ok(Self { c, is_async, gpu_input: gpu.is_some(), last: Mutex::new(vec![]), _mgr: mgr })
        }
    }

    pub fn set_bitrate(&self, kbps: u32) { set(&self.c.api, &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(kbps * 1000)); }
    pub fn request_key(&self) {
        self.c.q.lock().unwrap().force = true;
        // 테스트 화면은 계속 새 프레임이 오고, 화면 캡처는 캡처 스레드가 다시 보낸다
    }
    pub fn encode_nv12(&self, b: &[u8], capture_us: u64) {
        let mut l = self.last.lock().unwrap();
        l.clear();
        l.extend(b);
        self.encode(Input::Nv12(&l), capture_us);
    }

    pub fn encode(&self, i: Input, capture_us: u64) {
        let r = (|| -> Result<()> {
            let s = match i {
                Input::Nv12(b) => memory_sample(b)?,
                Input::Tex(t) => unsafe {
                    let (s, b) = (MFCreateSample()?, MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, t, 0, false)?);
                    b.SetCurrentLength(b.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
                    s.AddBuffer(&b)?;
                    s
                },
            };
            let mut q = self.c.q.lock().unwrap();
            if !self.is_async {
                self.c.submit(&mut q, s, capture_us)?;
                drop(q);
                while let Some(o) = pull(&self.c.t.0)? { self.c.emit(o)? }
            } else if q.credit > 0 { self.c.submit(&mut q, s, capture_us)? }
            // 인코더가 바쁘면 쌓지 않고 가장 새 화면 하나만 기다리게 한다
            else { q.pending = Some((Shared(s), capture_us)) }
            Ok(())
        })();
        if let Err(e) = r { self.c.sink.stopped(format!("인코더 오류: {e:#}")) }
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        self.c.stop.store(true, Relaxed);
        unsafe {
            let _ = self.c.t.0.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.c.t.0.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if self.is_async && let Ok(s) = self.c.t.0.cast::<IMFShutdown>() { let _ = s.Shutdown(); }
        }
    }
}

impl Core {
    fn submit(&self, q: &mut Queue, s: IMFSample, capture_us: u64) -> Result<()> {
        q.pts += self.step;
        unsafe {
            s.SetSampleTime(q.pts)?;
            s.SetSampleDuration(self.step)?;
            if std::mem::take(&mut q.force) { set(&self.api, &CODECAPI_AVEncVideoForceKeyFrame, VARIANT::from(1u32)); }
            self.t.0.ProcessInput(0, &s, 0)?;
        }
        q.credit = q.credit.saturating_sub(1);
        q.sent.push_back((q.pts, capture_us));
        if q.sent.len() > 32 { q.sent.pop_front(); }
        Ok(())
    }

    fn emit(&self, s: IMFSample) -> Result<()> {
        let mut data = sample_bytes(&s)?;
        let pts = unsafe { s.GetSampleTime() }.unwrap_or(0);
        let capture_us = {
            let mut q = self.q.lock().unwrap();
            let i = q.sent.iter().position(|x| x.0 == pts);
            i.map_or(0, |i| { let v = q.sent[i].1; q.sent.drain(..=i); v })
        };
        let kinds: Vec<u8> = nals(&data).iter().map(|n| n[0] & 0x1f).collect();
        let key = kinds.contains(&5);
        if key && !kinds.contains(&7) {
            // SPS/PPS를 따로 주는 인코더
            unsafe {
                let t = self.t.0.GetOutputCurrentType(0)?;
                let mut b = vec![0u8; t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None)?;
                b.extend(&data);
                data = b;
            }
        }
        self.sink.video(Encoded { data, key, width: self.size.0 as u16, height: self.size.1 as u16, capture_us });
        Ok(())
    }

    fn events(&self) {
        let Ok(g) = self.t.0.cast::<IMFMediaEventGenerator>() else { return };
        while !self.stop.load(Relaxed) {
            let r = (|| -> Result<()> {
                let e = unsafe { MF_EVENT_TYPE(g.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?.GetType()? as i32) };
                if e == METransformNeedInput {
                    let mut q = self.q.lock().unwrap();
                    q.credit += 1;
                    if let Some((s, at)) = q.pending.take() { self.submit(&mut q, s.0, at)? }
                } else if e == METransformHaveOutput {
                    match pull(&self.t.0) {
                        Ok(Some(s)) => self.emit(s)?,
                        Ok(None) => {}
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe { self.t.0.SetOutputType(0, &self.t.0.GetOutputAvailableType(0, 0)?, 0)? },
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })();
            if let Err(e) = r {
                if !self.stop.load(Relaxed) { self.sink.stopped(format!("인코더 오류: {e:#}")) }
                return;
            }
        }
    }
}

fn enumerate(flags: MFT_ENUM_FLAG) -> Result<Vec<IMFActivate>> {
    unsafe {
        let ty = |s| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: s };
        let (mut p, mut n) = (std::ptr::null_mut(), 0);
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&ty(MFVideoFormat_NV12)), Some(&ty(MFVideoFormat_H264)), &mut p, &mut n)?;
        if p.is_null() { return Ok(vec![]) }
        let v = (0..n as usize).filter_map(|i| std::ptr::read(p.add(i))).collect();
        CoTaskMemFree(Some(p.cast()));
        Ok(v)
    }
}
fn friendly(a: &IMFActivate) -> String {
    let (mut b, mut n) = ([0u16; 128], 0);
    match unsafe { a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut b, Some(&mut n)) } { Ok(()) => String::from_utf16_lossy(&b[..n as usize]), Err(_) => "인코더".into() }
}

// ---- 디코더 ----
pub(super) enum Pixels { Gpu(ID3D11Texture2D), Cpu(Vec<u8>, usize, usize) } // Cpu(NV12, 줄 간격, 밝기 면의 줄 수)
pub struct Picture { pub(super) px: Pixels, pub width: usize, pub height: usize }
impl Picture {
    /// 시험용: 해독한 화면이 테스트 패턴과 맞는지 본다.
    pub fn check_pattern(&self) -> Result<u32, String> {
        let check = |b: &[u8], s: usize, rows: usize| crate::pattern::check(b, s, &b[s * rows..], s);
        match &self.px {
            Pixels::Cpu(b, s, rows) => check(b, *s, *rows),
            Pixels::Gpu(t) => (|| -> Result<_> {
                let g = view_gpu()?;
                let st = g.texture(self.width as u32, self.height as u32, DXGI_FORMAT_NV12, 0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32, 0)?;
                unsafe { g.ctx.CopyResource(&st, t) }
                g.read(&st, self.height * 3 / 2, |b, s| check(b, s, self.height))
            })().map_err(|e| format!("{e:#}"))?,
        }
    }
}

pub struct Decoder {
    t: IMFTransform,
    gpu: Option<Gpu>,
    _mgr: Option<IMFDXGIDeviceManager>,
    size: (u32, u32),  // 보이는 크기
    coded: (u32, u32), // 16의 배수로 맞춘 크기
    stride: usize,
    n: i64,
    reuse: Vec<ID3D11Texture2D>,
}

impl Decoder {
    pub fn new() -> Result<Self> {
        super::init_mf()?;
        let gpu = view_gpu().ok();
        if let Some(g) = gpu {
            match Self::open(Some(g)) {
                Ok(d) => return Ok(d),
                Err(e) => crate::host::log(&format!("하드웨어 디코더를 쓸 수 없어 CPU로 해독합니다: {e:#}")),
            }
        }
        Self::open(None)
    }

    fn open(gpu: Option<Gpu>) -> Result<Self> {
        unsafe {
            let t: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                .context("H.264 디코더가 없습니다. Windows N 버전이면 '미디어 기능 팩'을 설치하세요.")?;
            let a = t.GetAttributes()?;
            a.SetUINT32(&MF_LOW_LATENCY, 1)?;
            let mut mgr = None;
            if let Some(g) = &gpu {
                if a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 { bail!("D3D11을 지원하지 않는 디코더") }
                g.dev.cast::<ID3D11VideoDevice>().context("영상 해독을 지원하지 않는 GPU")?;
                let m = manager(g)?;
                t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)?;
                mgr = Some(m);
            }
            let i = MFCreateMediaType()?;
            i.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            i.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            i.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            t.SetInputType(0, &i, 0)?;
            let mut d = Self { t, gpu, _mgr: mgr, size: (0, 0), coded: (0, 0), stride: 0, n: 0, reuse: vec![] };
            d.negotiate()?;
            d.t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }

    fn negotiate(&mut self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let ty = self.t.GetOutputAvailableType(0, i).map_err(|_| anyhow!("NV12로 해독할 수 없습니다"))?;
                if ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 { continue }
                self.t.SetOutputType(0, &ty, 0)?;
                let s = ty.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                self.coded = ((s >> 32) as u32, s as u32);
                self.stride = ty.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(self.coded.0) as usize;
                let mut b = [0u8; 16]; // MFVideoArea: 오프셋 4+4바이트, 너비, 높이
                self.size = match ty.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut b, None) {
                    Ok(()) => (u32::from_le_bytes(b[8..12].try_into().unwrap()), u32::from_le_bytes(b[12..].try_into().unwrap())),
                    Err(_) => self.coded,
                };
                self.reuse.clear();
                return Ok(());
            }
            unreachable!()
        }
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
        let s = memory_sample(data)?;
        self.n += 1;
        unsafe { s.SetSampleTime(self.n * 100_000)? }
        let mut out = None;
        match unsafe { self.t.ProcessInput(0, &s, 0) } {
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain(&mut out)?;
                unsafe { self.t.ProcessInput(0, &s, 0)? }
            }
            r => r?,
        }
        self.drain(&mut out)?;
        Ok(out)
    }

    fn drain(&mut self, out: &mut Option<Picture>) -> Result<()> {
        loop {
            match pull(&self.t) {
                Ok(Some(s)) => *out = Some(self.picture(&s)?),
                Ok(None) => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.negotiate()?,
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn picture(&mut self, s: &IMFSample) -> Result<Picture> {
        let (w, h) = self.size;
        let px = unsafe {
            match (&self.gpu, s.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>()) {
                (Some(g), Ok(d)) => {
                    let mut src: Option<ID3D11Texture2D> = None;
                    d.GetResource(&ID3D11Texture2D::IID, &mut src as *mut _ as *mut _)?;
                    if self.reuse.len() < 3 {
                        self.reuse.push(g.texture(w, h, DXGI_FORMAT_NV12, D3D11_BIND_SHADER_RESOURCE.0 as u32, D3D11_USAGE_DEFAULT, 0, 0)?);
                    } else { self.reuse.rotate_left(1) }
                    let dst = self.reuse.last().unwrap().clone();
                    let b = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                    g.ctx.CopySubresourceRegion(&dst, 0, 0, 0, 0, &src.context("텍스처 없음")?, d.GetSubresourceIndex()?, Some(&b));
                    Pixels::Gpu(dst)
                }
                _ => Pixels::Cpu(sample_bytes(s)?, self.stride, self.coded.1 as usize),
            }
        };
        Ok(Picture { px, width: w as usize, height: h as usize })
    }
}
