//! 조종받는 쪽: 검색 응답, PIN 인증, 화면·소리 송출, 입력 주입
use crate::os;
use crate::proto::*;
use anyhow::Result;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

const ALIVE_US: u64 = 3_000_000;
const HISTORY: usize = 90;

#[derive(Clone, Default)]
pub struct HostOpts {
    pub port: u16,
    pub pin: String,
    pub host_id: Vec<u8>,
    pub swap_ctrl_cmd: bool,
    pub audio: bool,
    pub pattern: bool,
    /// 시험용: 이 비율(%)의 영상 패킷을 일부러 버린다
    pub drop_pct: u32,
}

/// 캡처·인코더가 결과를 내보내는 곳
pub trait Sink: Send + Sync {
    fn video(&self, e: Encoded);
    /// 48kHz 스테레오 s16 인터리브
    fn audio(&self, pcm: &[i16]);
    /// 캡처가 스스로 멈췄을 때
    fn stopped(&self, why: String);
}

pub struct CaptureOpts {
    pub fps: u32,
    pub kbps: u32,
    pub audio: bool,
}

enum Session {
    Screen(os::Capture),
    Pattern(Arc<AtomicBool>, Arc<os::Encoder>),
}
impl Session {
    fn request_key(&self) { match self { Self::Screen(c) => c.request_key(), Self::Pattern(_, e) => e.request_key() } }
    fn set_bitrate(&self, kbps: u32) { match self { Self::Screen(c) => c.set_bitrate(kbps), Self::Pattern(_, e) => e.set_bitrate(kbps) } }
}
impl Drop for Session {
    fn drop(&mut self) { if let Self::Pattern(stop, _) = self { stop.store(true, Relaxed) } }
}

struct Challenge { client_nonce: [u8; 16], host_nonce: [u8; 16], at: u64 }

#[derive(Default)]
struct Net {
    pin: String,
    client: Option<SocketAddr>,
    hello_us: u64,
    /// 클라이언트가 원하는 (kbps, fps, 소리)
    want: Option<(u32, u32, bool)>,
    challenges: HashMap<SocketAddr, Challenge>,
    failures: u32,
    locked_until: u64,
    displaced: Option<SocketAddr>,
    history: VecDeque<(u32, Arc<Encoded>)>,
}

pub struct Host {
    sock: UdpSocket,
    opts: HostOpts,
    net: Mutex<Net>,
    session: Mutex<Option<(Session, u32, bool)>>,
    wake: (Mutex<bool>, Condvar),
    frame_id: AtomicU32,
    audio_seq: AtomicU32,
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    swap: AtomicBool,
    /// Mac에서 Mac을 조종하는 중. 키 배열이 같으므로 맞바꾸지 않는다.
    same_keys: AtomicBool,
    quit: AtomicBool,
    capture_broken: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Host {
    pub fn start(opts: HostOpts) -> Result<Arc<Self>> {
        let sock = socket(opts.port)?;
        sock.set_read_timeout(Some(Duration::from_millis(500)))?;
        let h = Arc::new(Self {
            net: Mutex::new(Net { pin: opts.pin.clone(), ..Default::default() }),
            swap: opts.swap_ctrl_cmd.into(),
            same_keys: false.into(),
            sock, opts,
            session: Mutex::new(None),
            wake: Default::default(),
            // 다시 시작해도 번호가 이어지는 것처럼 보이지 않게 임의 값에서 시작
            frame_id: (u32::from_le_bytes(random()) >> 2).into(),
            audio_seq: 0.into(), frames: 0.into(), bytes: 0.into(),
            quit: false.into(), capture_broken: false.into(), error: Mutex::new(None),
        });
        let (tx, rx) = mpsc::channel();
        let a = h.clone();
        std::thread::Builder::new().name("host-recv".into()).spawn(move || { os::boost_thread(); a.recv_loop(tx) })?;
        let b = h.clone();
        std::thread::Builder::new().name("host-input".into()).spawn(move || { os::boost_thread(); b.input_loop(rx) })?;
        let c = h.clone();
        std::thread::Builder::new().name("host-control".into()).spawn(move || c.control_loop())?;
        Ok(h)
    }

    pub fn client(&self) -> Option<SocketAddr> {
        let n = self.net.lock().unwrap();
        n.client.filter(|_| now_us() - n.hello_us < ALIVE_US)
    }
    pub fn error(&self) -> Option<String> { self.error.lock().unwrap().clone() }
    pub fn set_swap(&self, on: bool) { self.swap.store(on, Relaxed) }
    pub fn set_pin(&self, pin: &str) {
        let mut n = self.net.lock().unwrap();
        n.pin = pin.into();
        n.challenges.clear();
        drop(n);
        self.disconnect();
    }
    /// 지금 연결을 끊는다. 다시 연결하려면 인증을 새로 해야 한다.
    pub fn disconnect(&self) {
        let mut n = self.net.lock().unwrap();
        if let Some(c) = n.client.take() {
            n.displaced = Some(c);
            let _ = self.sock.send_to(&[SESSION_END, 2], c);
        }
        drop(n);
        self.poke();
    }
    pub fn stop(&self) {
        self.disconnect();
        self.quit.store(true, Relaxed);
        self.poke();
    }

    fn poke(&self) { *self.wake.0.lock().unwrap() = true; self.wake.1.notify_all() }

    // ---- 수신 ----
    fn recv_loop(self: Arc<Self>, input: mpsc::Sender<Vec<u8>>) {
        let mut b = [0u8; 2048];
        while !self.quit.load(Relaxed) {
            // Windows는 상대 포트가 닫히면 수신에서 오류를 내지만 소켓은 계속 쓸 수 있다
            let Ok((n, from)) = self.sock.recv_from(&mut b) else { continue };
            if n == 0 { continue }
            let p = &b[..n];
            match p[0] {
                DISCOVER if n >= 6 && &p[1..5] == MAGIC => { let _ = self.sock.send_to(&self.here(), from); }
                AUTH_REQ if n >= 17 => self.challenge(p[1..17].try_into().unwrap(), from),
                AUTH if n >= 49 => self.check(p[1..17].try_into().unwrap(), &p[17..49], from),
                DISCOVER | AUTH_REQ | AUTH => {}
                _ => self.session_packet(p, from, &input),
            }
        }
    }

    fn here(&self) -> Vec<u8> {
        let mut r = vec![HERE];
        r.extend(MAGIC);
        r.push(VERSION);
        r.extend(&self.opts.host_id);
        r.push(cfg!(windows) as u8);
        let name = os::computer_name();
        let mut end = name.len().min(64);
        while !name.is_char_boundary(end) { end -= 1 }
        r.extend(&name.as_bytes()[..end]);
        r
    }

    fn challenge(&self, client_nonce: [u8; 16], from: SocketAddr) {
        let now = now_us();
        let mut n = self.net.lock().unwrap();
        n.challenges.retain(|_, c| now - c.at < 10_000_000);
        if n.challenges.len() >= 256 { return }
        let c = n.challenges.entry(from).or_insert_with(|| Challenge { client_nonce, host_nonce: random(), at: now });
        if c.client_nonce != client_nonce { *c = Challenge { client_nonce, host_nonce: random(), at: now } }
        let mut r = vec![CHALLENGE];
        r.extend(client_nonce);
        r.extend(c.host_nonce);
        r.extend(&self.opts.host_id);
        drop(n);
        let _ = self.sock.send_to(&r, from);
    }

    fn check(&self, client_nonce: [u8; 16], p: &[u8], from: SocketAddr) {
        let now = now_us();
        let mut n = self.net.lock().unwrap();
        let Some(c) = n.challenges.remove(&from) else { return };
        if c.client_nonce != client_nonce || now - c.at > 10_000_000 { return }
        let result = if now < n.locked_until { 2 }
            else if check_proof(&n.pin, &c.host_nonce, &client_nonce, &self.opts.host_id, p) {
                n.failures = 0;
                if let Some(old) = n.client.filter(|o| *o != from) {
                    n.displaced = Some(old);
                    let _ = self.sock.send_to(&[SESSION_END, 2], old);
                }
                if n.displaced == Some(from) { n.displaced = None }
                n.client = Some(from);
                self.same_keys.store(false, Relaxed);
                n.hello_us = now;
                n.want = None;
                n.history.clear();
                0
            } else {
                n.failures += 1;
                if n.failures >= 5 { n.failures = 0; n.locked_until = now + 60_000_000 }
                1
            };
        drop(n);
        let mut r = vec![AUTH_RESULT, result];
        r.extend(client_nonce);
        let _ = self.sock.send_to(&r, from);
        log(&if result == 0 { format!("연결됨: {}", from.ip()) } else { format!("PIN 인증 실패: {}", from.ip()) });
    }

    fn session_packet(&self, p: &[u8], from: SocketAddr, input: &mpsc::Sender<Vec<u8>>) {
        let now = now_us();
        let mut n = self.net.lock().unwrap();
        if n.client != Some(from) {
            if p[0] == HELLO {
                let why = if n.displaced == Some(from) { 2 } else { 1 };
                let _ = self.sock.send_to(&[SESSION_END, why], from);
            }
            return;
        }
        match p[0] {
            HELLO if p.len() >= 8 => {
                n.hello_us = now;
                let w = (u32_at(p, 1).clamp(1_000, 300_000), (u16_at(p, 5) as u32).clamp(10, 240), p[7] != 0);
                let changed = n.want != Some(w);
                n.want = Some(w);
                drop(n);
                if changed { self.poke() }
            }
            PING if p.len() >= 9 => {
                let mut r = vec![PONG];
                r.extend(&p[1..9]);
                r.extend(now_us().to_le_bytes());
                let _ = self.sock.send_to(&r, from);
            }
            REQ_IDR => {
                drop(n);
                if let Some(s) = &*self.session.lock().unwrap() { s.0.request_key() }
            }
            NACK if p.len() >= 7 => {
                let id = u32_at(p, 1);
                let Some(f) = n.history.iter().find(|h| h.0 == id).map(|h| h.1.clone()) else { return };
                drop(n);
                let mut out = Vec::with_capacity(1500);
                for c in p[5..].chunks_exact(2) {
                    let i = u16_at(c, 0);
                    let range = if i == ALL_CHUNKS { 0..f.chunks() } else { i as usize..i as usize + 1 };
                    for i in range.filter(|i| *i < f.chunks()) {
                        f.packet(id, i, &mut out);
                        let _ = self.sock.send_to(&out, from);
                    }
                }
            }
            BYE => {
                n.client = None;
                drop(n);
                self.poke();
            }
            MOUSE_ABS..=LANG => {
                drop(n);
                if p[0] == LANG && cfg!(target_os = "macos") { self.same_keys.store(true, Relaxed) }
                let _ = input.send(p.to_vec());
            }
            _ => {}
        }
    }

    // ---- 입력 주입 ----
    fn swapped(&self) -> bool { self.swap.load(Relaxed) && !self.same_keys.load(Relaxed) }
    fn input_loop(&self, rx: mpsc::Receiver<Vec<u8>>) {
        let mut inj = os::Injector::new();
        let mut held: HashSet<Vec<u8>> = HashSet::new();
        while !self.quit.load(Relaxed) {
            let r = rx.recv_timeout(Duration::from_millis(300));
            if self.client().is_none() {
                // 연결이 끊기면 눌린 채로 남은 키와 버튼을 뗀다
                for k in held.drain() { inj.handle(&k, self.swapped()) }
                continue;
            }
            let Ok(p) = r else { continue };
            // 누름 상태를 뗄 때 보낼 패킷 모양으로 기억한다
            let up = match p[0] {
                KEY if p.len() >= 4 => Some((vec![KEY, p[1], p[2], 0], p[3] != 0)),
                MOUSE_BTN if p.len() >= 3 => Some((vec![MOUSE_BTN, p[1], 0], p[2] != 0)),
                _ => None,
            };
            if let Some((k, down)) = up { if down { held.insert(k); } else { held.remove(&k); } }
            let min = match p[0] { KEY => 4, MOUSE_BTN => 3, LANG => 2, _ => 5 };
            if p.len() >= min && !self.opts.pattern { inj.handle(&p, self.swapped()) }
        }
    }

    // ---- 연결돼 있는 동안만 캡처 ----
    fn control_loop(self: Arc<Self>) {
        let mut awake = None;
        let mut retry_at = 0;
        let mut kbps_now = 0;
        while !self.quit.load(Relaxed) {
            {
                let g = self.wake.0.lock().unwrap();
                let mut g = self.wake.1.wait_timeout_while(g, Duration::from_millis(500), |w| !*w).unwrap().0;
                *g = false;
            }
            if self.capture_broken.swap(false, Relaxed) { drop(self.session.lock().unwrap().take()) }
            let want = if self.client().is_some() { self.net.lock().unwrap().want } else { None };
            let cur = self.session.lock().unwrap().as_ref().map(|s| (s.1, s.2));
            match want {
                None => if cur.is_some() {
                    let s = self.session.lock().unwrap().take();
                    drop(s);
                    awake = None;
                    log("송출 중지");
                },
                Some((kbps, fps, audio)) => {
                    let audio = audio && self.opts.audio;
                    if cur == Some((fps, audio)) {
                        if kbps != kbps_now {
                            kbps_now = kbps;
                            if let Some(s) = &*self.session.lock().unwrap() { s.0.set_bitrate(kbps) }
                        }
                        continue;
                    }
                    if now_us() < retry_at { continue }
                    let old = self.session.lock().unwrap().take();
                    drop(old);
                    match self.begin(CaptureOpts { fps, kbps, audio }) {
                        Ok(s) => {
                            *self.session.lock().unwrap() = Some((s, fps, audio));
                            *self.error.lock().unwrap() = None;
                            kbps_now = kbps;
                            if awake.is_none() { awake = Some(os::KeepAwake::new()) }
                            log(&format!("송출 시작: 최대 {fps}fps, {}Mbps", kbps / 1000));
                        }
                        Err(e) => {
                            log(&format!("송출을 시작하지 못했습니다: {e:#}"));
                            *self.error.lock().unwrap() = Some(format!("{e:#}"));
                            retry_at = now_us() + 2_000_000;
                        }
                    }
                }
            }
        }
        drop(self.session.lock().unwrap().take());
    }

    fn begin(self: &Arc<Self>, o: CaptureOpts) -> Result<Session> {
        let sink: Arc<dyn Sink> = self.clone();
        if !self.opts.pattern { return Ok(Session::Screen(os::Capture::start(o, sink)?)) }
        let enc = Arc::new(os::Encoder::new(crate::pattern::W, crate::pattern::H, o.fps, o.kbps, sink.clone())?);
        let stop = Arc::new(AtomicBool::new(false));
        let (e, s) = (enc.clone(), stop.clone());
        std::thread::spawn(move || {
            os::boost_thread();
            let (mut buf, t0) = (vec![], now_us());
            let mut n = 0u32;
            while !s.load(Relaxed) {
                n += 1;
                crate::pattern::draw(n, &mut buf);
                e.encode_nv12(&buf, now_us());
                let due = t0 + n as u64 * 1_000_000 / o.fps as u64;
                std::thread::sleep(Duration::from_micros(due.saturating_sub(now_us())));
            }
        });
        if o.audio {
            let s = stop.clone();
            std::thread::spawn(move || {
                let (mut i, t0) = (0u64, now_us());
                while !s.load(Relaxed) {
                    let pcm: Vec<i16> = (0..480).flat_map(|k| {
                        let v = (((i * 480 + k) as f64 * 440.0 * std::f64::consts::TAU / 48000.0).sin() * 6000.0) as i16;
                        [v, v]
                    }).collect();
                    sink.audio(&pcm);
                    i += 1;
                    std::thread::sleep(Duration::from_micros((t0 + i * 10_000).saturating_sub(now_us())));
                }
            });
        }
        Ok(Session::Pattern(stop, enc))
    }
}

impl Sink for Host {
    fn video(&self, e: Encoded) {
        if e.data.is_empty() { return }
        let e = Arc::new(e);
        let (c, id) = {
            let mut n = self.net.lock().unwrap();
            let Some(c) = n.client else { return };
            let id = self.frame_id.fetch_add(1, Relaxed);
            n.history.push_back((id, e.clone()));
            if n.history.len() > HISTORY { n.history.pop_front(); }
            (c, id)
        };
        let mut b = Vec::with_capacity(1500);
        let count = e.chunks();
        for i in 0..count {
            e.packet(id, i, &mut b);
            if self.opts.drop_pct > 0 && random::<1>()[0] as u32 * 100 / 256 < self.opts.drop_pct { continue }
            let _ = self.sock.send_to(&b, c);
        }
        // 마지막 조각은 뒤따르는 패킷이 없어 손실을 늦게 알아챈다. 한 번 더 보내 둔다.
        let _ = self.sock.send_to(&b, c);
        self.frames.fetch_add(1, Relaxed);
        self.bytes.fetch_add(e.data.len() as u64, Relaxed);
    }

    fn audio(&self, pcm: &[i16]) {
        let Some(c) = self.client() else { return };
        for part in pcm.chunks(480) {
            let mut p = Vec::with_capacity(5 + part.len() * 2);
            p.push(AUDIO);
            p.extend(self.audio_seq.fetch_add(1, Relaxed).to_le_bytes());
            for s in part { p.extend(s.to_le_bytes()) }
            let _ = self.sock.send_to(&p, c);
        }
    }

    fn stopped(&self, why: String) {
        log(&format!("캡처가 멈췄습니다: {why}"));
        *self.error.lock().unwrap() = Some(why);
        self.capture_broken.store(true, Relaxed);
        self.poke();
    }
}

pub fn log(s: &str) { eprintln!("[{:.1}s] {s}", (now_us() - 1_000_000) as f64 / 1e6) }

/// 저지연용으로 설정한 UDP 소켓
pub fn socket(port: u16) -> Result<UdpSocket> {
    use socket2::*;
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = s.set_send_buffer_size(4 << 20);
    let _ = s.set_recv_buffer_size(4 << 20);
    let _ = s.set_tos_v4(0xB8); // DSCP EF: Wi-Fi에서 우선 큐를 쓴다
    s.bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())?;
    Ok(s.into())
}
