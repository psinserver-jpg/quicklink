//! ScreenCaptureKit 화면·소리 캡처
use super::Shared;
use super::codec::Encoder;
use crate::host::{CaptureOpts, Sink};
use crate::proto::now_us;
use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_audio_types::*;
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGMainDisplayID, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2};
use objc2_core_media::*;
use objc2_core_video::{CVPixelBuffer, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::*;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::Duration;

struct Ivars { enc: Arc<Encoder>, sink: Arc<dyn Sink>, last_us: Arc<AtomicU64> }

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "QuickLinkCapture"]
    #[ivars = Ivars]
    struct Output;
    unsafe impl NSObjectProtocol for Output {}
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _s: &SCStream, sb: &CMSampleBuffer, kind: SCStreamOutputType) {
            unsafe {
                if kind == SCStreamOutputType::Audio {
                    if let Some(p) = pcm16(sb) { self.ivars().sink.audio(&p) }
                } else if kind == SCStreamOutputType::Screen && complete(sb) && let Some(img) = sb.image_buffer() {
                    // pts는 화면이 표시된 시각(시스템 시계)
                    let clock = CMClock::host_time_clock().time();
                    let age = ((clock.seconds() - sb.presentation_time_stamp().seconds()) * 1e6).clamp(0.0, 1e6) as u64;
                    let now = now_us();
                    self.ivars().last_us.store(now, Relaxed);
                    let img: CFRetained<CVPixelBuffer> = img;
                    self.ivars().enc.encode(&img, now - age.min(now - 1));
                }
            }
        }
    }
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _s: &SCStream, e: &NSError) { self.ivars().sink.stopped(e.localizedDescription().to_string()) }
    }
);

unsafe fn complete(sb: &CMSampleBuffer) -> bool {
    unsafe {
        let Some(a) = sb.sample_attachments_array(false) else { return false };
        let a: &NSArray<NSDictionary<NSString, NSNumber>> = &*(&*a as *const _ as *const _);
        a.firstObject().and_then(|d| d.objectForKey(SCStreamFrameInfoStatus)).is_some_and(|s| s.integerValue() == SCFrameStatus::Complete.0)
    }
}

/// float32(보통 채널별로 나뉨) → 48kHz 스테레오 s16 인터리브
unsafe fn pcm16(sb: &CMSampleBuffer) -> Option<Vec<i16>> {
    unsafe {
        let fd = sb.format_description()?;
        let d = CMAudioFormatDescriptionGetStreamBasicDescription(&fd).as_ref()?;
        if d.mFormatFlags & kAudioFormatFlagIsFloat == 0 || d.mBitsPerChannel != 32 { return None }
        let n = sb.num_samples() as usize;
        let mut need = 0usize;
        sb.audio_buffer_list_with_retained_block_buffer(&mut need, ptr::null_mut(), 0, None, None, 0, ptr::null_mut());
        if need == 0 || n == 0 { return None }
        let mut mem = vec![0u64; need.div_ceil(8)];
        let abl = mem.as_mut_ptr().cast::<AudioBufferList>();
        let mut bb: *mut CMBlockBuffer = ptr::null_mut();
        if sb.audio_buffer_list_with_retained_block_buffer(ptr::null_mut(), abl, need, None, None, 0, &mut bb) != 0 { return None }
        let _bb = CFRetained::from_raw(NonNull::new(bb)?);
        let bufs = std::slice::from_raw_parts(ptr::addr_of!((*abl).mBuffers).cast::<AudioBuffer>(), (*abl).mNumberBuffers as usize);
        let split = d.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
        let ch = d.mChannelsPerFrame as usize;
        let mut out = vec![0i16; n * 2];
        for c in 0..2 {
            let src = c.min(ch - 1);
            let (b, off, step) = if split { (bufs.get(src)?, 0, 1) } else { (bufs.first()?, src, ch) };
            let s = std::slice::from_raw_parts(b.mData.cast::<f32>(), b.mDataByteSize as usize / 4);
            for f in 0..n { out[f * 2 + c] = (s.get(off + f * step)?.clamp(-1.0, 1.0) * 32767.0) as i16 }
        }
        Some(out)
    }
}

pub struct Capture { stream: Shared<Retained<SCStream>>, _out: Shared<Retained<Output>>, enc: Arc<Encoder>, stop: Arc<AtomicBool> }

impl Capture {
    pub fn start(o: CaptureOpts, sink: Arc<dyn Sink>) -> Result<Self> {
        if !objc2_core_graphics::CGPreflightScreenCaptureAccess() { bail!("화면 녹화 권한이 없습니다") }
        unsafe {
            let (tx, rx) = mpsc::channel();
            let got = RcBlock::new(move |c: *mut SCShareableContent, e: *mut NSError| {
                let _ = tx.send(Shared(Retained::retain(c).ok_or_else(|| e.as_ref().map_or("화면 없음".into(), |e| e.localizedDescription().to_string()))));
            });
            SCShareableContent::getShareableContentWithCompletionHandler(&got);
            let content = rx.recv_timeout(Duration::from_secs(10)).map_err(|_| anyhow!("화면 목록을 가져오지 못했습니다"))?.0.map_err(|e| anyhow!(e))?;
            let list = content.displays();
            let main = CGMainDisplayID();
            let d = list.iter().find(|d| d.displayID() == main).or_else(|| list.firstObject()).ok_or_else(|| anyhow!("연결된 화면이 없습니다"))?;
            // 논리 해상도로 보낸다. 하드웨어 H.264의 한계인 4096을 넘으면 줄인다.
            let (dw, dh) = (d.width() as f64, d.height() as f64);
            let k = (4096.0 / dw).min(2304.0 / dh).min(1.0);
            let (w, h) = ((dw * k) as usize & !1, (dh * k) as usize & !1);

            let enc = Arc::new(Encoder::new(w, h, o.fps, o.kbps, sink.clone())?);
            let cfg = SCStreamConfiguration::new();
            cfg.setWidth(w);
            cfg.setHeight(h);
            cfg.setMinimumFrameInterval(CMTime::new(1, o.fps as i32));
            cfg.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange); // 인코더가 바로 받는 형식
            cfg.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
            cfg.setQueueDepth(4);
            cfg.setShowsCursor(true);
            cfg.setCapturesAudio(o.audio);
            cfg.setSampleRate(48000);
            cfg.setChannelCount(2);
            cfg.setExcludesCurrentProcessAudio(true);

            let last_us = Arc::new(AtomicU64::new(0));
            let out = Output::alloc().set_ivars(Ivars { enc: enc.clone(), sink, last_us: last_us.clone() });
            let out: Retained<Output> = msg_send![super(out), init];
            let filter = SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &d, &NSArray::new());
            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &cfg, Some(ProtocolObject::from_ref(&*out)));
            let add = |kind, name| {
                let q: DispatchRetained<DispatchQueue> = DispatchQueue::new(name,
                    Some(&DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, dispatch2::DispatchQoS::UserInteractive, 0)));
                stream.addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*out), kind, Some(&q))
                    .map_err(|e| anyhow!("{}", e.localizedDescription()))
            };
            add(SCStreamOutputType::Screen, "quicklink.screen")?;
            if o.audio { add(SCStreamOutputType::Audio, "quicklink.audio")? }

            let (tx, rx) = mpsc::channel();
            let started = RcBlock::new(move |e: *mut NSError| { let _ = tx.send(e.as_ref().map(|e| e.localizedDescription().to_string())); });
            stream.startCaptureWithCompletionHandler(Some(&started));
            if let Some(e) = rx.recv_timeout(Duration::from_secs(10)).map_err(|_| anyhow!("화면 캡처가 시작되지 않습니다"))? { bail!("화면 캡처 실패: {e}") }

            // 화면이 멈추면 몇 번 더 인코딩해 흐릿하게 남은 화면을 선명하게 하고, 놓친 마지막 프레임도 메운다
            let stop = Arc::new(AtomicBool::new(false));
            let (e, s) = (enc.clone(), stop.clone());
            std::thread::spawn(move || {
                let (mut seen, mut extra) = (0, 0);
                while !s.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    let l = last_us.load(Relaxed);
                    if l != seen { (seen, extra) = (l, 0) }
                    else if extra < 6 { extra += 1; e.again() }
                }
            });
            Ok(Self { stream: Shared(stream), _out: Shared(out), enc, stop })
        }
    }
    pub fn request_key(&self) { self.enc.request_key() }
    pub fn set_bitrate(&self, kbps: u32) { self.enc.set_bitrate(kbps) }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |_: *mut NSError| { let _ = tx.send(()); });
        unsafe { self.stream.0.stopCaptureWithCompletionHandler(Some(&done)) }
        let _ = rx.recv_timeout(Duration::from_secs(2));
    }
}
