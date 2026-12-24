//! 조종하는 쪽의 통신: 검색, 인증, 프레임 수신, 지연 측정
use crate::audio::Player;
use crate::host::socket;
use crate::proto::*;
use crate::rate::{Rate, WINDOW_US, Window};
use anyhow::Result;
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State { Connecting, Connected, WrongPin, Locked, Ended }

pub struct Client {
    pub sock: UdpSocket,
    pin: String,
    /// 회선에 맞춰 조절하는 목표 화질
    pub kbps: AtomicU32,
    max_kbps: u32,
    video_bytes: AtomicU64,
    /// 이번 구간에서 가장 짧은 왕복 시간
    rtt_low: AtomicU64,
    pub fps: u16,
    audio: Option<Player>,
    state: Mutex<(State, u64)>, // (상태, 마지막으로 무언가 받은 시각)
    nonce: Mutex<[u8; 16]>,
    asm: Mutex<Assembler>,
    frames: (Mutex<VecDeque<Frame>>, Condvar),
    pings: Mutex<VecDeque<(u64, i64)>>, // (왕복 µs, 호스트 시계 - 내 시계)
    pub clock_offset: AtomicI64,
    pub rtt_us: AtomicU64,
    pub bytes: AtomicU64,
    pub audio_packets: AtomicU64,
    pub nacks: AtomicU64,
    idr_us: AtomicU64,
    pub quit: AtomicBool,
}

impl Client {
    pub fn start(addr: SocketAddr, pin: String, kbps: u32, fps: u16, audio: bool) -> Result<Arc<Self>> {
        let sock = socket(0)?;
        sock.connect(addr)?;
        sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        let c = Arc::new(Self {
            sock, pin, kbps: Rate::new(kbps).kbps.into(), max_kbps: kbps, video_bytes: 0.into(), rtt_low: u64::MAX.into(), fps,
            audio: audio.then(Player::start),
            state: Mutex::new((State::Connecting, now_us())),
            nonce: Mutex::new(random()),
            asm: Default::default(), frames: Default::default(), pings: Default::default(),
            clock_offset: 0.into(), rtt_us: 0.into(), bytes: 0.into(), audio_packets: 0.into(), nacks: 0.into(),
            idr_us: 0.into(), quit: false.into(),
        });
        let a = c.clone();
        std::thread::Builder::new().name("view-recv".into()).spawn(move || { crate::os::boost_thread(); a.recv_loop() })?;
        let b = c.clone();
        std::thread::Builder::new().name("view-tick".into()).spawn(move || { crate::os::boost_thread(); b.tick_loop() })?;
        Ok(c)
    }

    pub fn state(&self) -> State { self.state.lock().unwrap().0 }
    /// 마지막 수신 이후 지난 시간(ms)
    pub fn silent_ms(&self) -> u64 { (now_us() - self.state.lock().unwrap().1.min(now_us())) / 1000 }
    fn set(&self, s: State) { self.state.lock().unwrap().0 = s; self.frames.1.notify_all() }
    pub fn send(&self, p: &[u8]) { if self.state() == State::Connected { let _ = self.sock.send(p); } }
    pub fn lost(&self) -> u64 { self.asm.lock().unwrap().lost }
    pub fn audio_ms(&self) -> u32 { self.audio.as_ref().map_or(0, |a| a.queued_ms()) }

    pub fn request_key(&self) {
        let now = now_us();
        if now - self.idr_us.load(Relaxed) > 50_000 + self.rtt_us.load(Relaxed) * 2 {
            self.idr_us.store(now, Relaxed);
            let _ = self.sock.send(&[REQ_IDR]);
        }
    }

    /// 해독할 프레임을 기다린다. 뒤에 더 쌓여 있는지도 알려 준다.
    pub fn next_frame(&self, wait: Duration) -> Option<(Frame, bool)> {
        let q = self.frames.0.lock().unwrap();
        let mut q = self.frames.1.wait_timeout_while(q, wait, |q| q.is_empty() && !self.quit.load(Relaxed)).unwrap().0;
        let f = q.pop_front()?;
        // 회선이 멈췄다 풀리면 여러 장이 한꺼번에 오는데, 해독은 한 장에 1~2ms라 금방 따라잡는다.
        // 그래도 반 초 넘게 밀렸으면 최신 키프레임부터 다시 시작한다.
        if q.len() > (self.fps as usize / 2).max(30) {
            q.clear();
            drop(q);
            self.asm.lock().unwrap().reset();
            self.request_key();
            return None;
        }
        Some((f, !q.is_empty()))
    }

    pub fn close(&self) {
        self.quit.store(true, Relaxed);
        for _ in 0..2 { let _ = self.sock.send(&[BYE]); }
        self.frames.1.notify_all();
    }

    fn recv_loop(&self) {
        let mut b = [0u8; 2048];
        while !self.quit.load(Relaxed) {
            let n = match self.sock.recv(&mut b) {
                Ok(n) if n > 0 => n,
                Ok(_) => continue,
                // 호스트가 꺼져 있을 때 바로 돌아오는 오류로 CPU를 태우지 않는다
                Err(_) => { std::thread::sleep(Duration::from_millis(1)); continue }
            };
            let (now, p) = (now_us(), &b[..n]);
            self.state.lock().unwrap().1 = now;
            match p[0] {
                VIDEO => {
                    self.bytes.fetch_add(n as u64, Relaxed);
                    self.video_bytes.fetch_add(n as u64, Relaxed);
                    let mut a = self.asm.lock().unwrap();
                    a.push(p, now);
                    self.drain(&mut a, now);
                }
                AUDIO if n > 5 => {
                    self.audio_packets.fetch_add(1, Relaxed);
                    if let Some(a) = &self.audio { a.push(&p[5..]) }
                }
                PONG if n >= 17 => {
                    let (sent, host) = (u64_at(p, 1), u64_at(p, 9));
                    if sent > now { continue }
                    let rtt = now - sent;
                    let mut q = self.pings.lock().unwrap();
                    q.push_back((rtt, host as i64 - (sent + rtt / 2) as i64));
                    if q.len() > 40 { q.pop_front(); }
                    // 가장 빨리 돌아온 응답이 시계 차이를 가장 정확히 알려 준다
                    self.clock_offset.store(q.iter().min().unwrap().1, Relaxed);
                    self.rtt_us.store(rtt, Relaxed);
                    self.rtt_low.fetch_min(rtt, Relaxed);
                    drop(q);
                    // 튀는 값에 흔들리지 않게 천천히 따라간다
                    let mut a = self.asm.lock().unwrap();
                    a.rtt_us = if a.rtt_us == 0 { rtt } else { (a.rtt_us * 3 + rtt) / 4 };
                }
                CHALLENGE if n >= 41 && p[1..17] == *self.nonce.lock().unwrap() => {
                    let mut r = vec![AUTH];
                    r.extend(&p[1..17]);
                    r.extend(proof(&self.pin, &p[17..33], &p[1..17], &p[33..41]));
                    let _ = self.sock.send(&r);
                }
                AUTH_RESULT if n >= 18 && p[2..18] == *self.nonce.lock().unwrap() && self.state() == State::Connecting => {
                    match p[1] {
                        0 => {
                            self.asm.lock().unwrap().reset();
                            self.set(State::Connected);
                            self.hello();
                        }
                        1 => self.set(State::WrongPin),
                        _ => self.set(State::Locked),
                    }
                }
                SESSION_END if n >= 2 && self.state() == State::Connected => {
                    // 1 = 호스트가 다시 시작돼 인증을 잊음 → 조용히 다시 인증
                    if p[1] == 1 {
                        *self.nonce.lock().unwrap() = random();
                        self.set(State::Connecting);
                    } else { self.set(State::Ended) }
                }
                _ => {}
            }
        }
    }

    fn drain(&self, a: &mut Assembler, now: u64) {
        let mut any = false;
        while let Some(f) = a.pop(now) { self.frames.0.lock().unwrap().push_back(f); any = true }
        if any { self.frames.1.notify_one() }
        let (miss, idr) = a.missing(now);
        for (id, v) in miss {
            self.nacks.fetch_add(1, Relaxed);
            let _ = self.sock.send(&nack_packet(id, &v));
        }
        if idr { self.request_key() }
    }

    fn hello(&self) {
        let mut p = vec![HELLO];
        p.extend(self.kbps.load(Relaxed).to_le_bytes());
        p.extend(self.fps.to_le_bytes());
        p.push(self.audio.is_some() as u8);
        let _ = self.sock.send(&p);
    }

    fn tick_loop(&self) {
        let (mut t_hello, mut t_ping, mut t_auth) = (0, 0, 0);
        let (mut rate, mut t_rate, mut lost) = (Rate::new(self.max_kbps), now_us(), 0);
        while !self.quit.load(Relaxed) {
            let now = now_us();
            match self.state() {
                State::Connecting => if now - t_auth > 300_000 {
                    t_auth = now;
                    let mut p = vec![AUTH_REQ];
                    p.extend(*self.nonce.lock().unwrap());
                    let _ = self.sock.send(&p);
                },
                State::Connected => {
                    if now - t_hello > 500_000 { t_hello = now; self.hello() }
                    if now - t_ping > 50_000 {
                        t_ping = now;
                        let mut p = vec![PING];
                        p.extend(now_us().to_le_bytes());
                        let _ = self.sock.send(&p);
                    }
                    let mut a = self.asm.lock().unwrap();
                    self.drain(&mut a, now_us());
                    let sec = now.saturating_sub(t_rate);
                    if sec >= WINDOW_US {
                        t_rate = now;
                        let rtt = self.rtt_low.swap(u64::MAX, Relaxed);
                        let w = Window { rtt_us: (rtt != u64::MAX).then_some(rtt), kbps: (self.video_bytes.swap(0, Relaxed) * 8_000 / sec) as u32,
                                         arrived: std::mem::take(&mut a.arrived), missed: std::mem::take(&mut a.missed), gave_up: a.lost > lost };
                        lost = a.lost;
                        drop(a);
                        rate.update(w, now);
                        if self.kbps.swap(rate.kbps, Relaxed) != rate.kbps { t_hello = now; self.hello() }
                    }
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

// ---- 같은 네트워크의 컴퓨터 찾기 ----
#[derive(Clone, PartialEq, Debug)]
pub struct Found {
    pub id: Vec<u8>,
    pub name: String,
    pub windows: bool,
    pub version: u8,
    pub addr: SocketAddr,
    pub seen_us: u64,
}

fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut v = vec![Ipv4Addr::LOCALHOST, Ipv4Addr::BROADCAST];
    // VPN이나 가상 어댑터가 있어도 모든 네트워크로 보낸다
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(a) = i.addr
            && !a.ip.is_loopback() && !a.ip.is_link_local() {
                let b = a.broadcast.unwrap_or(Ipv4Addr::from(u32::from(a.ip) | !u32::from(a.netmask)));
                if !v.contains(&b) { v.push(b) }
            }
    }
    v
}

/// `port`로 한 번 물어보고 `wait` 동안 들어온 응답을 모은다.
pub fn discover_once(sock: &UdpSocket, port: u16, wait: Duration) -> Vec<Found> {
    let mut q = vec![DISCOVER];
    q.extend(MAGIC);
    q.push(VERSION);
    for t in broadcast_targets() { let _ = sock.send_to(&q, (t, port)); }
    let (mut out, end, mut b) = (Vec::<Found>::new(), now_us() + wait.as_micros() as u64, [0u8; 512]);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    while now_us() < end {
        let Ok((n, addr)) = sock.recv_from(&mut b) else { continue };
        if n < 14 || b[0] != HERE || &b[1..5] != MAGIC { continue }
        let (version, id) = (b[5], b[6..14].to_vec());
        if out.iter().any(|f| f.id == id) { continue }
        // 1.0 이전 버전에는 운영체제 표시가 없다
        let old = version < 2 || n < 15;
        let name = String::from_utf8_lossy(&b[if old { 14 } else { 15 }..n]).into_owned();
        out.push(Found { id, name, windows: !old && b[14] == 1, version, addr, seen_us: now_us() });
    }
    out
}

pub fn discovery_socket() -> Result<UdpSocket> {
    let s = socket(0)?;
    s.set_broadcast(true)?;
    Ok(s)
}
