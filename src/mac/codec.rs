//! VideoToolbox 하드웨어 H.264 인코더와 디코더
use super::Shared;
use crate::host::Sink;
use crate::proto::{Encoded, nals, now_us};
use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::*;
use objc2_core_video::*;
use objc2_foundation::{NSMutableDictionary, NSNumber};
use objc2_video_toolbox::*;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// CFString 키와 객체로 만든 사전(CFDictionary와 그대로 호환)
pub(super) fn dict(items: &[(&CFString, &AnyObject)]) -> Retained<NSMutableDictionary> {
    let d = NSMutableDictionary::new();
    for (k, v) in items {
        let k: &AnyObject = unsafe { &*(*k as *const CFString).cast() };
        unsafe { let _: () = objc2::msg_send![&*d, setObject: *v, forKey: k]; }
    }
    d
}
pub(super) fn cf(d: &NSMutableDictionary) -> &CFDictionary { unsafe { &*(d as *const NSMutableDictionary).cast() } }
fn obj<T: ?Sized>(v: &T) -> &AnyObject { unsafe { &*(v as *const T).cast() } }

pub struct Encoder {
    s: Shared<CFRetained<VTCompressionSession>>,
    sink: Arc<dyn Sink>,
    w: usize,
    h: usize,
    force: AtomicBool,
    inflight: Arc<AtomicU32>,
    pts: AtomicU64,
    last: Mutex<Option<Shared<CFRetained<CVPixelBuffer>>>>,
}

impl Encoder {
    pub fn new(w: usize, h: usize, fps: u32, kbps: u32, sink: Arc<dyn Sink>) -> Result<Self> {
        let yes = CFBoolean::new(true);
        let make = |spec: Option<&CFDictionary>| unsafe {
            let mut s: *mut VTCompressionSession = ptr::null_mut();
            let r = VTCompressionSession::create(None, w as i32, h as i32, kCMVideoCodecType_H264, spec, None, None, None,
                                                 ptr::null_mut(), NonNull::from(&mut s));
            NonNull::new(s).filter(|_| r == 0).map(|s| CFRetained::from_raw(s)).ok_or(r)
        };
        let fast = unsafe { dict(&[(kVTVideoEncoderSpecification_EnableLowLatencyRateControl, obj(yes)),
                                   (kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, obj(yes))]) };
        let s = make(Some(cf(&fast))).or_else(|_| {
            crate::host::log("하드웨어 저지연 인코더가 없어 일반 인코더를 씁니다");
            make(None)
        }).map_err(|r| anyhow!("H.264 인코더를 만들 수 없습니다 ({r})"))?;
        let e = Self { s: Shared(s), sink, w, h, force: true.into(), inflight: Default::default(), pts: 0.into(), last: Mutex::new(None) };
        unsafe {
            e.set(kVTCompressionPropertyKey_RealTime, obj(yes));
            e.set(kVTCompressionPropertyKey_AllowFrameReordering, obj(CFBoolean::new(false)));
            e.set(kVTCompressionPropertyKey_ProfileLevel, obj(kVTProfileLevel_H264_ConstrainedHigh_AutoLevel));
            e.set(kVTCompressionPropertyKey_ExpectedFrameRate, &NSNumber::new_u32(fps));
            // 키프레임은 요청할 때만 만든다. 주기적으로 만들면 그때마다 지연이 튄다.
            e.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &NSNumber::new_i32(i32::MAX));
            e.set(kVTCompressionPropertyKey_ColorPrimaries, obj(kCVImageBufferColorPrimaries_ITU_R_709_2));
            e.set(kVTCompressionPropertyKey_TransferFunction, obj(kCVImageBufferTransferFunction_ITU_R_709_2));
            e.set(kVTCompressionPropertyKey_YCbCrMatrix, obj(kCVImageBufferYCbCrMatrix_ITU_R_709_2));
            e.set_bitrate(kbps);
            e.s.0.prepare_to_encode_frames();
        }
        Ok(e)
    }

    fn set(&self, k: &CFString, v: &AnyObject) {
        let r = unsafe { VTSessionSetProperty(&*(&*self.s.0 as *const VTCompressionSession).cast::<CFType>(), k, Some(&*(v as *const AnyObject).cast::<CFType>())) };
        if r != 0 { crate::host::log(&format!("인코더 설정 {k}을(를) 바꾸지 못했습니다 ({r})")) }
    }
    pub fn set_bitrate(&self, kbps: u32) { self.set(unsafe { kVTCompressionPropertyKey_AverageBitRate }, &NSNumber::new_i32((kbps * 1000) as i32)) }

    /// 화면이 멈춰 있어도 바로 키프레임이 나가도록 마지막 화면을 다시 인코딩한다.
    pub fn request_key(&self) { self.force.store(true, Relaxed); self.again() }
    pub fn again(&self) {
        let l = self.last.lock().unwrap().as_ref().map(|p| p.0.clone());
        if let Some(p) = l { self.encode(&p, 0) }
    }

    pub fn encode_nv12(&self, b: &[u8], capture_us: u64) {
        let Some(pb) = pixel_buffer(self.w, self.h) else { return };
        unsafe {
            CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0));
            let (w, h) = (self.w, self.h);
            for (plane, rows, src) in [(0, h, &b[..w * h]), (1, h / 2, &b[w * h..])] {
                let (p, stride) = (CVPixelBufferGetBaseAddressOfPlane(&pb, plane) as *mut u8, CVPixelBufferGetBytesPerRowOfPlane(&pb, plane));
                for r in 0..rows { ptr::copy_nonoverlapping(src[r * w..].as_ptr(), p.add(r * stride), w) }
            }
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
        }
        self.encode(&pb, capture_us);
    }

    pub fn encode(&self, pb: &CFRetained<CVPixelBuffer>, capture_us: u64) {
        *self.last.lock().unwrap() = Some(Shared(pb.clone()));
        // 인코더가 밀리면 쌓지 않고 건너뛴다. 다음 화면이 더 새것이다.
        if self.inflight.load(Relaxed) >= 3 { return }
        let key = self.force.swap(false, Relaxed);
        let now = now_us();
        let pts = self.pts.fetch_update(Relaxed, Relaxed, |p| Some(now.max(p + 1))).unwrap().max(now - 1) + 1;
        let props = key.then(|| dict(&[(unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }, obj(CFBoolean::new(true)))]));
        self.inflight.fetch_add(1, Relaxed);
        let (sink, inflight, w, h) = (self.sink.clone(), self.inflight.clone(), self.w as u16, self.h as u16);
        let done = RcBlock::new(move |st: i32, _: VTEncodeInfoFlags, sb: *mut CMSampleBuffer| {
            inflight.fetch_sub(1, Relaxed);
            if st != 0 || sb.is_null() { return }
            if let Some((data, key)) = unsafe { annexb(&*sb) } { sink.video(Encoded { data, key, width: w, height: h, capture_us }) }
        });
        let r = unsafe {
            self.s.0.encode_frame_with_output_handler(pb, CMTime::new(pts as i64, 1_000_000), kCMTimeInvalid,
                                                      props.as_deref().map(cf), ptr::null_mut(), RcBlock::as_ptr(&done))
        };
        if r != 0 { self.inflight.fetch_sub(1, Relaxed); if key { self.force.store(true, Relaxed) } }
    }
}
impl Drop for Encoder {
    fn drop(&mut self) { unsafe { self.s.0.complete_frames(kCMTimeInvalid); self.s.0.invalidate() } }
}

fn pixel_buffer(w: usize, h: usize) -> Option<CFRetained<CVPixelBuffer>> {
    let empty = NSMutableDictionary::<AnyObject, AnyObject>::new();
    let attrs = unsafe { dict(&[(kCVPixelBufferIOSurfacePropertiesKey, obj(&*empty))]) };
    let mut p: *mut CVPixelBuffer = ptr::null_mut();
    unsafe {
        CVPixelBufferCreate(None, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, Some(cf(&attrs)), NonNull::from(&mut p));
        NonNull::new(p).map(|p| CFRetained::from_raw(p))
    }
}

/// CMSampleBuffer(길이 접두 방식) → Annex-B. 키프레임에는 SPS/PPS를 붙인다.
unsafe fn annexb(sb: &CMSampleBuffer) -> Option<(Vec<u8>, bool)> {
    unsafe {
        let bb = sb.data_buffer()?;
        let n = bb.data_length();
        let mut avcc = vec![0u8; n];
        if bb.copy_data_bytes(0, n, NonNull::new(avcc.as_mut_ptr().cast())?) != 0 { return None }
        let (mut out, mut key, mut off) = (Vec::with_capacity(n + 128), false, 0);
        let mut body = Vec::with_capacity(n + 32);
        while off + 4 <= n {
            let len = u32::from_be_bytes(avcc[off..off + 4].try_into().unwrap()) as usize;
            off += 4;
            if len == 0 || off + len > n { break }
            key |= avcc[off] & 0x1f == 5;
            body.extend([0, 0, 0, 1]);
            body.extend(&avcc[off..off + len]);
            off += len;
        }
        if key {
            let fd = sb.format_description()?;
            for i in 0..2 {
                let (mut p, mut size) = (ptr::null::<u8>(), 0usize);
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(&fd, i, &mut p, &mut size, ptr::null_mut(), ptr::null_mut()) != 0 { return None }
                out.extend([0, 0, 0, 1]);
                out.extend(std::slice::from_raw_parts(p, size));
            }
        }
        out.extend(body);
        Some((out, key))
    }
}

// ---- 디코더 ----
pub struct Picture { pub(super) buf: Shared<CFRetained<CVPixelBuffer>>, pub width: usize, pub height: usize }
impl Picture {
    /// 시험용: 해독한 화면이 테스트 패턴과 맞는지 본다.
    pub fn check_pattern(&self) -> Result<u32, String> {
        let b = &self.buf.0;
        unsafe {
            CVPixelBufferLockBaseAddress(b, CVPixelBufferLockFlags::ReadOnly);
            let plane = |i| {
                let (p, s) = (CVPixelBufferGetBaseAddressOfPlane(b, i) as *const u8, CVPixelBufferGetBytesPerRowOfPlane(b, i));
                (std::slice::from_raw_parts(p, s * CVPixelBufferGetHeightOfPlane(b, i)), s)
            };
            let ((y, ys), (uv, uvs)) = (plane(0), plane(1));
            let r = crate::pattern::check(y, ys, uv, uvs);
            CVPixelBufferUnlockBaseAddress(b, CVPixelBufferLockFlags::ReadOnly);
            r
        }
    }
}

#[derive(Default)]
pub struct Decoder {
    s: Option<Shared<(CFRetained<VTDecompressionSession>, CFRetained<CMFormatDescription>)>>,
    params: (Vec<u8>, Vec<u8>),
}
impl Decoder {
    pub fn new() -> Result<Self> { Ok(Self::default()) }

    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
        let (mut sps, mut pps, mut avcc) = (None, None, Vec::with_capacity(data.len() + 16));
        for n in nals(data) {
            match n[0] & 0x1f {
                7 => sps = Some(n),
                8 => pps = Some(n),
                1..=5 => { avcc.extend((n.len() as u32).to_be_bytes()); avcc.extend(n) }
                _ => {}
            }
        }
        if let (Some(s), Some(p)) = (sps, pps) && (self.s.is_none() || self.params.0 != s || self.params.1 != p) {
            self.open(s, p)?;
        }
        let Some(Shared((ses, fd))) = &self.s else { bail!("아직 키프레임을 받지 못했습니다") };
        if avcc.is_empty() { return Ok(None) }
        unsafe {
            let mut bb: *mut CMBlockBuffer = ptr::null_mut();
            let n = avcc.len();
            if CMBlockBuffer::create_with_memory_block(None, ptr::null_mut(), n, None, ptr::null(), 0, n, kCMBlockBufferAssureMemoryNowFlag, NonNull::from(&mut bb)) != 0 { bail!("메모리 부족") }
            let bb = CFRetained::from_raw(NonNull::new(bb).unwrap());
            CMBlockBuffer::replace_data_bytes(NonNull::new(avcc.as_mut_ptr().cast()).unwrap(), &bb, 0, n);
            let mut sb: *mut CMSampleBuffer = ptr::null_mut();
            let r = CMSampleBuffer::create_ready(None, Some(&bb), Some(fd), 1, 0, ptr::null(), 1, &n, NonNull::from(&mut sb));
            if r != 0 { bail!("영상 묶음을 만들 수 없습니다 ({r})") }
            let sb = CFRetained::from_raw(NonNull::new(sb).unwrap());
            // 비동기 표시를 주지 않으면 결과가 나온 뒤에 돌아온다
            let out = Arc::new(Mutex::new((0i32, None)));
            let o = out.clone();
            let done = RcBlock::new(move |st: i32, _: VTDecodeInfoFlags, img: *mut CVImageBuffer, _: CMTime, _: CMTime| {
                *o.lock().unwrap() = (st, NonNull::new(img).map(|p| Shared(CFRetained::retain(p))));
            });
            let r = ses.decode_frame_with_output_handler(&sb, VTDecodeFrameFlags(0), ptr::null_mut(), RcBlock::as_ptr(&done));
            let (st, img) = std::mem::replace(&mut *out.lock().unwrap(), (0, None));
            if r != 0 || st != 0 { self.s = None; bail!("해독 실패 ({r}, {st})") }
            Ok(img.map(|b| Picture { width: CVPixelBufferGetWidth(&b.0), height: CVPixelBufferGetHeight(&b.0), buf: b }))
        }
    }

    fn open(&mut self, sps: &[u8], pps: &[u8]) -> Result<()> {
        unsafe {
            let ptrs = [NonNull::from(&sps[0]), NonNull::from(&pps[0])];
            let sizes = [sps.len(), pps.len()];
            let mut fd: *const CMFormatDescription = ptr::null();
            let r = CMVideoFormatDescriptionCreateFromH264ParameterSets(None, 2, NonNull::from(&ptrs[0]), NonNull::from(&sizes[0]), 4, NonNull::from(&mut fd));
            if r != 0 { bail!("영상 형식을 읽을 수 없습니다 ({r})") }
            let fd = CFRetained::from_raw(NonNull::new(fd.cast_mut()).unwrap());
            let empty = NSMutableDictionary::<AnyObject, AnyObject>::new();
            let attrs = dict(&[
                (kCVPixelBufferPixelFormatTypeKey, &NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)),
                (kCVPixelBufferMetalCompatibilityKey, obj(CFBoolean::new(true))),
                (kCVPixelBufferIOSurfacePropertiesKey, obj(&*empty)),
            ]);
            let mut s: *mut VTDecompressionSession = ptr::null_mut();
            let r = VTDecompressionSession::create(None, &fd, None, Some(cf(&attrs)), ptr::null(), NonNull::from(&mut s));
            if r != 0 { bail!("H.264 디코더를 만들 수 없습니다 ({r})") }
            let s = CFRetained::from_raw(NonNull::new(s).unwrap());
            VTSessionSetProperty(&*(&*s as *const VTDecompressionSession).cast::<CFType>(), kVTDecompressionPropertyKey_RealTime, Some(CFBoolean::new(true)));
            self.s = Some(Shared((s, fd)));
            self.params = (sps.to_vec(), pps.to_vec());
        }
        Ok(())
    }
}
