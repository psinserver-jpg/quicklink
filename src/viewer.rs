//! 조종 창: 받은 프레임을 해독 즉시 표시하고 입력을 보낸다.
use crate::client::{Client, State};
use crate::os::{self, Decoder, Picture, Renderer};
use crate::proto::*;
use crate::{EXIT_ENDED, EXIT_LOCKED, EXIT_NO_ANSWER, EXIT_PIN, keymap};
use anyhow::Result;
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::*;
use winit::event_loop::*;
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

pub struct ViewOpts { pub addr: SocketAddr, pub pin: String, pub kbps: u32, pub fps: u32, pub audio: bool, pub fullscreen: bool, pub name: String,
    /// 표준 입력이 닫히면 함께 닫는다(앱 창이 띄운 경우)
    pub follow_stdin: bool }

enum Ev { Quit, Lang, Title(String), State(State), Key(u16, bool) }

/// 비율을 지키며 가운데에 맞춘 (x, y, 너비, 높이)
pub fn fit(pw: f64, ph: f64, w: f64, h: f64) -> (f64, f64, f64, f64) {
    let k = (w / pw).min(h / ph);
    ((w - pw * k) / 2.0, (h - ph * k) / 2.0, pw * k, ph * k)
}

/// 1초 동안의 측정값
#[derive(Default)]
pub struct Stats { frames: u32, decode: u64, shown: u64, total: Vec<u64>, last: u64 }
impl Stats {
    fn add(&mut self, c: &Client, f: &Frame, t0: u64, t1: u64, t2: u64) {
        self.frames += 1;
        self.decode += t1 - t0;
        self.shown += t2 - f.done_us.min(t2);
        if f.capture_us > 0 {
            let captured = f.capture_us as i64 - c.clock_offset.load(Relaxed);
            self.total.push((t2 as i64 - captured).max(0) as u64);
        }
    }
    fn line(&mut self, c: &Client) -> Option<String> {
        let now = now_us();
        if self.last == 0 { self.last = now }
        if now - self.last < 1_000_000 { return None }
        let (sec, n) = ((now - self.last) as f64 / 1e6, self.frames.max(1) as f64);
        self.total.sort();
        let pick = |q: usize| self.total.get(self.total.len() * q / 100).map_or(0.0, |v| *v as f64 / 1000.0);
        let s = format!("{:.0}fps {:.1}/{:.0}Mbps | 지연 {:.1}ms (최악 {:.1}) | 해독 {:.1}ms | 수신→표시 {:.1}ms | 왕복 {:.1}ms | 소리 {}ms | 재요청 {} 손실 {}",
            self.frames as f64 / sec, c.bytes.swap(0, Relaxed) as f64 * 8.0 / sec / 1e6, c.kbps.load(Relaxed) as f64 / 1e3, pick(50), pick(99),
            self.decode as f64 / n / 1000.0, self.shown as f64 / n / 1000.0, c.rtt_us.load(Relaxed) as f64 / 1000.0,
            c.audio_ms(), c.nacks.load(Relaxed), c.lost());
        *self = Self { last: now, ..Default::default() };
        Some(s)
    }
}

pub fn run(o: ViewOpts) -> Result<i32> {
    let el = EventLoop::<Ev>::with_user_event().build()?;
    let proxy = el.create_proxy();
    os::install_key_hook(Box::new(move |k, d| { let _ = proxy.send_event(Ev::Key(k, d)); }));
    let proxy = el.create_proxy();
    os::on_input_change(Box::new(move || { let _ = proxy.send_event(Ev::Lang); }));
    if o.follow_stdin {
        let p = el.create_proxy();
        std::thread::spawn(move || { let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink()); let _ = p.send_event(Ev::Quit); });
    }
    let mut app = App { proxy: el.create_proxy(), o, win: None, client: None, size: Default::default(), video: Default::default(),
                        held: BTreeSet::new(), locked: false, show_cursor: false, focused: true, acc: (0.0, 0.0), exit: 0, thread: None, _awake: os::KeepAwake::new() };
    el.run_app(&mut app)?;
    if let Some(c) = &app.client {
        for k in app.held.iter() { c.send(&key_packet(*k, false)) }
        c.close();
    }
    if let Some(t) = app.thread.take() { let _ = t.join(); }
    Ok(app.exit)
}

struct App {
    proxy: EventLoopProxy<Ev>,
    o: ViewOpts,
    win: Option<Arc<Window>>,
    client: Option<Arc<Client>>,
    size: Arc<AtomicU64>,  // 창 크기(위 32비트 너비, 아래 32비트 높이)
    video: Arc<AtomicU64>, // 영상 크기
    held: BTreeSet<u16>,
    locked: bool,
    show_cursor: bool,
    focused: bool,
    acc: (f64, f64),
    exit: i32,
    thread: Option<std::thread::JoinHandle<()>>,
    _awake: os::KeepAwake,
}

fn pack(w: u32, h: u32) -> u64 { (w as u64) << 32 | h as u64 }
fn unpack(v: u64) -> (u32, u32) { ((v >> 32) as u32, v as u32) }
fn key_packet(k: u16, down: bool) -> [u8; 4] { let b = k.to_le_bytes(); [KEY, b[0], b[1], down as u8] }
fn pair(t: u8, a: [u8; 2], b: [u8; 2]) -> [u8; 5] { [t, a[0], a[1], b[0], b[1]] }

impl App {
    fn send(&self, p: &[u8]) { if let Some(c) = &self.client { c.send(p) } }

    fn cursor(&self) {
        let Some(w) = &self.win else { return };
        let connected = self.client.as_ref().is_some_and(|c| c.state() == State::Connected);
        w.set_cursor_visible(!self.locked && (self.show_cursor || !connected));
    }

    fn lock(&mut self, on: bool) {
        let Some(w) = &self.win else { return };
        if on {
            let ok = w.set_cursor_grab(CursorGrabMode::Locked).or_else(|_| w.set_cursor_grab(CursorGrabMode::Confined));
            if ok.is_err() { return }
        } else { let _ = w.set_cursor_grab(CursorGrabMode::None); }
        self.locked = on;
        self.acc = (0.0, 0.0);
        os::grab_keys(on);
        self.cursor();
    }

    fn release(&mut self) { for k in std::mem::take(&mut self.held) { self.send(&key_packet(k, false)) } }

    fn key(&mut self, el: &ActiveEventLoop, k: u16, down: bool) {
        let any = |a, b| self.held.contains(&a) || self.held.contains(&b);
        if down && any(224, 228) && any(225, 229) && any(226, 230) && matches!(k, 16 | 9 | 20 | 6) && !self.held.contains(&k) {
            self.release();
            match k {
                16 => self.lock(!self.locked),
                9 => if let Some(w) = &self.win {
                    w.set_fullscreen(if w.fullscreen().is_some() { None } else { Some(Fullscreen::Borderless(None)) });
                },
                20 => el.exit(),
                _ => { self.show_cursor ^= true; self.cursor() }
            }
            return;
        }
        if down { self.held.insert(k); } else if !self.held.remove(&k) { return }
        self.send(&key_packet(k, down));
    }

    /// 이 Mac의 한/영 상태를 상대 Mac에 맞춘다. 어떤 키로 바꾸든 결과가 같아진다.
    fn lang(&self) {
        if !self.focused { return }
        if let Some(k) = os::korean_input() { self.send(&[LANG, k as u8]) }
    }

    fn quit(&mut self, el: &ActiveEventLoop, code: i32) { self.exit = code; el.exit() }
}

impl ApplicationHandler<Ev> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.win.is_some() { return }
        el.set_control_flow(ControlFlow::Wait);
        let mut a = Window::default_attributes().with_title(format!("{} 연결 중…", self.o.name)).with_inner_size(LogicalSize::new(1280, 800))
            .with_window_icon(winit::window::Icon::from_rgba(crate::icon::rgba(64), 64, 64).ok());
        if self.o.fullscreen { a = a.with_fullscreen(Some(Fullscreen::Borderless(None))) }
        let r = (|| -> Result<()> {
            let w = Arc::new(el.create_window(a)?);
            let ren = Renderer::new(&w)?;
            // 0이면 이 모니터의 주사율에 맞춘다
            let hz = w.current_monitor().and_then(|m| m.refresh_rate_millihertz()).map_or(60, |m| m.div_ceil(1000));
            let fps = if self.o.fps == 0 { hz.clamp(30, 240) } else { self.o.fps };
            let c = Client::start(self.o.addr, self.o.pin.clone(), self.o.kbps, fps as u16, self.o.audio)?;
            let s = w.inner_size();
            self.size.store(pack(s.width, s.height), Relaxed);
            let (c2, p, size, video, name) = (c.clone(), self.proxy.clone(), self.size.clone(), self.video.clone(), self.o.name.clone());
            let (tx, rx) = mpsc::channel();
            self.thread = Some(std::thread::Builder::new().name("view-render".into()).spawn(move || {
                os::boost_thread();
                render_loop(&c2, ren, p, size, video, name, tx);
            })?);
            // 디코더를 못 만들면 여기서 알려 준다
            rx.recv()??;
            (self.win, self.client) = (Some(w), Some(c));
            Ok(())
        })();
        if let Err(e) = r { eprintln!("창을 열 수 없습니다: {e:#}"); self.quit(el, 1) }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, e: Ev) {
        match e {
            Ev::Quit => el.exit(),
            Ev::Lang => self.lang(),
            Ev::Title(t) => if let Some(w) = &self.win {
                w.set_title(&format!("{t} | Ctrl+Alt+Shift + M: 마우스 잠금{} F: 전체 화면 Q: 종료", if self.locked { " 해제" } else { "" }));
            },
            Ev::Key(k, d) => self.key(el, k, d),
            Ev::State(s) => {
                self.cursor();
                match s {
                    State::Connected => { println!("CONNECTED"); let _ = std::io::Write::flush(&mut std::io::stdout()); self.lang() }
                    State::Connecting => { self.held.clear(); if self.locked { self.lock(false) } }
                    State::WrongPin => self.quit(el, EXIT_PIN),
                    State::Locked => self.quit(el, EXIT_LOCKED),
                    State::Ended => self.quit(el, EXIT_ENDED),
                }
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, e: WindowEvent) {
        match e {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(s) => self.size.store(pack(s.width, s.height), Relaxed),
            WindowEvent::Focused(true) => { self.focused = true; self.lang() }
            WindowEvent::Focused(false) => { self.focused = false; self.release(); if self.locked { self.lock(false) } }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                let hid = match (&event.logical_key, event.physical_key) {
                    (Key::Named(NamedKey::HangulMode), _) => Some(144), // 한/영
                    (Key::Named(NamedKey::HanjaMode), _) => Some(145),  // 한자
                    (_, PhysicalKey::Code(c)) => keymap::from_winit(c),
                    _ => None,
                };
                if let Some(k) = hid { self.key(el, k, event.state.is_pressed()) }
            }
            WindowEvent::CursorMoved { position: PhysicalPosition { x, y }, .. } if !self.locked => {
                let ((w, h), (vw, vh)) = (unpack(self.size.load(Relaxed)), unpack(self.video.load(Relaxed)));
                if vw == 0 { return }
                let r = fit(vw as f64, vh as f64, w as f64, h as f64);
                let n = |v: f64, o: f64, s: f64| (((v - o) / s).clamp(0.0, 1.0) * 65535.0) as u16;
                self.send(&pair(MOUSE_ABS, n(x, r.0, r.2).to_le_bytes(), n(y, r.1, r.3).to_le_bytes()));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let b = match button { MouseButton::Left => 1, MouseButton::Middle => 2, MouseButton::Right => 3, MouseButton::Back => 4, MouseButton::Forward => 5, _ => return };
                self.send(&[MOUSE_BTN, b, state.is_pressed() as u8]);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // 휠 한 칸 = 120
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x as f64 * 120.0, y as f64 * 120.0),
                    MouseScrollDelta::PixelDelta(p) => (p.x * 1.5, p.y * 1.5),
                };
                // winit은 내용이 오른쪽으로 움직이면 양수, 전송 형식은 휠을 왼쪽으로 기울이면 양수
                let c = |v: f64| (v as i16).to_le_bytes();
                self.send(&pair(WHEEL, c(x), c(y)));
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, e: DeviceEvent) {
        let DeviceEvent::MouseMotion { delta: (x, y) } = e else { return };
        if !self.locked { return }
        // 소수점 이하 이동량도 버리지 않고 모은다
        self.acc = (self.acc.0 + x, self.acc.1 + y);
        let (dx, dy) = (self.acc.0.trunc(), self.acc.1.trunc());
        if dx == 0.0 && dy == 0.0 { return }
        self.acc = (self.acc.0 - dx, self.acc.1 - dy);
        self.send(&pair(MOUSE_REL, (dx as i16).to_le_bytes(), (dy as i16).to_le_bytes()));
    }
}

fn render_loop(c: &Client, mut ren: Renderer, p: EventLoopProxy<Ev>, size: Arc<AtomicU64>, video: Arc<AtomicU64>, name: String, ready: mpsc::Sender<Result<()>>) {
    let mut dec = match Decoder::new() {
        Ok(d) => { let _ = ready.send(Ok(())); d }
        Err(e) => { let _ = ready.send(Err(e)); return }
    };
    let (mut pic, mut stats): (Option<Picture>, _) = (None, Stats::default());
    let (mut state, mut drawn, started) = (None, 0, now_us());
    let mut was_connected = false;
    while !c.quit.load(Relaxed) {
        let s = c.state();
        if state != Some(s) {
            state = Some(s);
            was_connected |= s == State::Connected;
            let _ = p.send_event(Ev::State(s));
        }
        if s == State::Connecting && !was_connected && now_us() - started > 8_000_000 {
            eprintln!("응답이 없습니다");
            std::process::exit(EXIT_NO_ANSWER);
        }
        let got = c.next_frame(Duration::from_millis(50));
        let now_size = size.load(Relaxed);
        let (w, h) = unpack(now_size);
        if let Some((f, more)) = got {
            let t0 = now_us();
            match dec.decode(&f.data) {
                Ok(Some(n)) => {
                    video.store(pack(n.width as u32, n.height as u32), Relaxed);
                    pic = Some(n);
                }
                Ok(None) => continue,
                Err(_) => { c.request_key(); continue }
            }
            let t1 = now_us();
            // 더 새로운 프레임이 이미 와 있으면 이 프레임은 그리지 않는다
            if !more {
                if let Err(e) = ren.draw(pic.as_ref(), w, h) { eprintln!("표시 오류: {e:#}") }
                drawn = now_size;
            }
            stats.add(c, &f, t0, t1, now_us());
        } else if drawn != now_size {
            let _ = ren.draw(pic.as_ref(), w, h);
            drawn = now_size;
        }
        if let Some(l) = stats.line(c) {
            if std::env::var_os("QUICKLINK_STATS").is_some() { println!("{l}") }
            let t = match s {
                State::Connected if c.silent_ms() < 2000 => format!("{name}: {l}"),
                _ => format!("{name}: 연결이 끊겼습니다. 다시 연결하는 중…"),
            };
            let _ = p.send_event(Ev::Title(t));
        }
    }
}

/// 창 없이 연결·해독만 점검한다. 테스트 화면이면 내용까지 맞는지 본다.
pub fn run_test(o: ViewOpts, frames: u32, pattern: bool) -> Result<i32> {
    let c = Client::start(o.addr, o.pin, o.kbps, o.fps.max(1) as u16, o.audio)?;
    let (mut dec, mut stats, t0) = (Decoder::new()?, Stats::default(), now_us());
    let (mut n, mut last, mut bad) = (0, 0, 0);
    while n < frames {
        match c.state() {
            State::WrongPin => return Ok(EXIT_PIN),
            State::Locked => return Ok(EXIT_LOCKED),
            State::Ended => return Ok(EXIT_ENDED),
            _ => {}
        }
        if now_us() - t0 > 30_000_000 { eprintln!("시간 초과: {n}프레임"); return Ok(EXIT_NO_ANSWER) }
        let Some((f, _)) = c.next_frame(Duration::from_millis(100)) else { continue };
        let a = now_us();
        let r = dec.decode(&f.data);
        let b = now_us();
        match r {
            Ok(Some(p)) => {
                n += 1;
                if pattern {
                    match p.check_pattern() {
                        Ok(i) if i > last => last = i,
                        Ok(i) => { bad += 1; eprintln!("순서 오류: {i} (이전 {last})") }
                        Err(e) => { bad += 1; eprintln!("{e}") }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => { eprintln!("{e:#}"); c.request_key() }
        }
        stats.add(&c, &f, a, b, b);
        if let Some(l) = stats.line(&c) { println!("{l}") }
    }
    println!("프레임 {n}개, 내용 오류 {bad}개, 소리 패킷 {}개", c.audio_packets.load(Relaxed));
    c.close();
    Ok(if bad == 0 { 0 } else { 1 })
}

#[test]
fn 화면_비율을_지킨다() {
    assert_eq!(fit(1600.0, 900.0, 800.0, 600.0), (0.0, 75.0, 800.0, 450.0));
    assert_eq!(fit(100.0, 100.0, 300.0, 100.0), (100.0, 0.0, 100.0, 100.0));
}
