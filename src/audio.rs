//! 소리 재생(두 OS 공통)과 Windows 시스템 소리 캡처
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const START: usize = 960; // 20ms가 모이면 재생 시작
const MAX: usize = 3840; // 80ms를 넘게 밀리면 최신 소리로 따라잡는다

#[derive(Default)]
struct Ring { q: VecDeque<[f32; 2]>, playing: bool, pos: f64 }

pub struct Player { ring: Arc<Mutex<Ring>>, stop: Arc<AtomicBool> }

impl Player {
    pub fn start() -> Self {
        let p = Self { ring: Default::default(), stop: Default::default() };
        let (ring, stop) = (p.ring.clone(), p.stop.clone());
        // 장치가 바뀌거나 빠지면 새 기본 장치로 다시 연다
        std::thread::spawn(move || while !stop.load(Relaxed) {
            let broken = Arc::new(AtomicBool::new(false));
            match open(ring.clone(), broken.clone()) {
                Ok(_s) => while !stop.load(Relaxed) && !broken.load(Relaxed) { std::thread::sleep(Duration::from_millis(200)) },
                Err(e) => { crate::host::log(&format!("소리 장치를 열 수 없습니다: {e}")); std::thread::sleep(Duration::from_secs(3)) }
            }
        });
        p
    }
    pub fn push(&self, pcm: &[u8]) {
        let mut r = self.ring.lock().unwrap();
        for f in pcm.chunks_exact(4) {
            let s = |i| i16::from_le_bytes([f[i], f[i + 1]]) as f32 / 32768.0;
            r.q.push_back([s(0), s(2)]);
        }
        if r.q.len() > MAX { let n = r.q.len() - START; r.q.drain(..n); }
    }
    pub fn queued_ms(&self) -> u32 { (self.ring.lock().unwrap().q.len() / 48) as u32 }
}
impl Drop for Player { fn drop(&mut self) { self.stop.store(true, Relaxed) } }

impl Ring {
    /// 장치 샘플레이트에 맞춰(선형 보간) 한 프레임을 꺼낸다.
    fn next(&mut self, step: f64) -> [f32; 2] {
        if !self.playing {
            if self.q.len() < START { return [0.0; 2] }
            self.playing = true;
        }
        if self.q.len() < 2 { self.playing = false; return [0.0; 2] }
        let (a, b, t) = (self.q[0], self.q[1], self.pos as f32);
        self.pos += step;
        while self.pos >= 1.0 { self.pos -= 1.0; self.q.pop_front(); }
        [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
    }
}

fn open(ring: Arc<Mutex<Ring>>, broken: Arc<AtomicBool>) -> anyhow::Result<cpal::Stream> {
    let dev = cpal::default_host().default_output_device().ok_or_else(|| anyhow::anyhow!("출력 장치 없음"))?;
    let def = dev.default_output_config()?;
    let mut cfg: cpal::StreamConfig = def.config();
    // 장치 버퍼를 약 5ms로 줄인다. 지원하지 않으면 기본값을 쓴다.
    let want = def.sample_rate() / 200;
    if let cpal::SupportedBufferSize::Range { min, max } = def.buffer_size() && *max > 0 {
        cfg.buffer_size = cpal::BufferSize::Fixed(want.clamp(*min, *max));
    }
    let (ch, step) = (cfg.channels as usize, 48000.0 / def.sample_rate() as f64);
    let make = |cfg: &cpal::StreamConfig| {
        let (ring, broken) = (ring.clone(), broken.clone());
        dev.build_output_stream(cfg, move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
            let mut r = ring.lock().unwrap();
            for f in out.chunks_mut(ch) {
                let s = r.next(step);
                for (i, o) in f.iter_mut().enumerate() { *o = if ch == 1 { (s[0] + s[1]) / 2.0 } else if i < 2 { s[i] } else { 0.0 } }
            }
        }, move |_| broken.store(true, Relaxed), None)
    };
    let s = match make(&cfg) {
        Ok(s) => s,
        Err(_) => { cfg.buffer_size = cpal::BufferSize::Default; make(&cfg)? }
    };
    s.play()?;
    Ok(s)
}

/// Windows: 스피커로 나가는 소리를 그대로 받는다(WASAPI loopback). 놓으면 멈춘다.
#[cfg(windows)]
pub struct Loopback(Arc<AtomicBool>);
#[cfg(windows)]
impl Drop for Loopback { fn drop(&mut self) { self.0.store(true, Relaxed) } }
#[cfg(windows)]
impl Loopback {
    pub fn start(sink: Arc<dyn crate::host::Sink>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || while !s.load(Relaxed) {
            let broken = Arc::new(AtomicBool::new(false));
            match open_loopback(sink.clone(), broken.clone()) {
                Ok(_s) => while !s.load(Relaxed) && !broken.load(Relaxed) { std::thread::sleep(Duration::from_millis(100)) },
                Err(e) => { crate::host::log(&format!("시스템 소리를 받을 수 없습니다: {e}")); std::thread::sleep(Duration::from_secs(3)) }
            }
        });
        Self(stop)
    }
}
#[cfg(windows)]
fn open_loopback(sink: Arc<dyn crate::host::Sink>, broken: Arc<AtomicBool>) -> anyhow::Result<cpal::Stream> {
    let dev = cpal::default_host().default_output_device().ok_or_else(|| anyhow::anyhow!("출력 장치 없음"))?;
    let def = dev.default_output_config()?;
    let (ch, step) = (def.channels() as usize, def.sample_rate() as f64 / 48000.0);
    let (mut last, mut pos) = ([0f32; 2], 0f64);
    let s = dev.build_input_stream(&def.config(), move |b: &[f32], _: &cpal::InputCallbackInfo| {
        let mut out = Vec::with_capacity(b.len() * 2);
        for f in b.chunks_exact(ch) {
            let cur = [f[0], f[if ch > 1 { 1 } else { 0 }]];
            while pos < 1.0 {
                for i in 0..2 {
                    let v = last[i] + (cur[i] - last[i]) * pos as f32;
                    out.push((v.clamp(-1.0, 1.0) * 32767.0) as i16);
                }
                pos += step;
            }
            pos -= 1.0;
            last = cur;
        }
        if !out.is_empty() { sink.audio(&out) }
    }, move |_| broken.store(true, Relaxed), None)?;
    s.play()?;
    Ok(s)
}

#[test]
fn 버퍼가_비면_다시_모은다() {
    let mut r = Ring::default();
    r.q.extend([[0.5; 2]; START - 1]);
    assert_eq!(r.next(1.0), [0.0; 2]);
    r.q.push_back([0.5; 2]);
    assert_eq!(r.next(1.0), [0.5; 2]);
    while r.playing { r.next(1.0); }
    r.q.extend([[0.5; 2]; 10]);
    assert_eq!(r.next(1.0), [0.0; 2]);
}
