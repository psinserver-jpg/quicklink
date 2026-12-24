//! 앱 창: 조종할 컴퓨터 목록과 이 컴퓨터의 조종 허용
use crate::client::{Found, discover_once, discovery_socket};
use crate::config::{Config, hex, random_pin};
use crate::host::{Host, HostOpts};
use crate::proto::{VERSION, now_us};
use crate::update::{PAGE, Status, Updater};
use crate::{EXIT_ENDED, EXIT_LOCKED, EXIT_NO_ANSWER, EXIT_PIN, os};
use eframe::egui::{self, Align, Color32, FontId, Layout, RichText, Ui, vec2};
use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const GREEN: Color32 = Color32::from_rgb(38, 166, 91);
const RED: Color32 = Color32::from_rgb(214, 69, 65);

/// `input`을 닫으면 조종 창이 연결을 정리하고 스스로 닫힌다.
struct Conn { child: Child, input: Option<ChildStdin>, key: String, pin: String, ok: Arc<AtomicBool>, saved: bool }

struct Gui {
    cfg: Config,
    opts: HostOpts,
    host: Option<Arc<Host>>,
    host_error: Option<String>,
    perms: Vec<os::Permission>,
    autostart: Option<bool>,
    checked_us: u64,
    found: Arc<Mutex<Vec<Found>>>,
    conn: Option<Conn>,
    /// PIN을 묻는 중인 컴퓨터와 입력한 값
    ask: Option<(Target, String)>,
    manual: String,
    notice: Option<(String, bool)>, // (내용, 오류인지)
    updater: Updater,
    auto_update: Arc<AtomicBool>,
}

#[derive(Clone, PartialEq)]
struct Target { key: String, name: String, addr: String }

pub fn run(cfg: Config, opts: HostOpts) -> anyhow::Result<i32> {
    let o = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("QuickLink").with_inner_size([440.0, 640.0]).with_min_inner_size([380.0, 420.0])
            .with_icon(egui::IconData { rgba: crate::icon::rgba(128), width: 128, height: 128 }),
        ..Default::default()
    };
    eframe::run_native("QuickLink", o, Box::new(move |cc| {
        style(&cc.egui_ctx);
        let found = Arc::new(Mutex::new(vec![]));
        let (f, port, me) = (found.clone(), opts.port, opts.host_id.clone());
        std::thread::spawn(move || {
            let Ok(s) = discovery_socket() else { return };
            loop {
                let got = discover_once(&s, port, Duration::from_millis(1200));
                let mut l = f.lock().unwrap();
                for g in got.into_iter().filter(|g| g.id != me) {
                    match l.iter_mut().find(|x: &&mut Found| x.id == g.id) { Some(x) => *x = g, None => l.push(g) }
                }
                // 패킷 몇 개를 놓쳐도 목록이 깜빡이지 않게 잠시 남겨 둔다
                l.retain(|x| now_us() - x.seen_us < 6_000_000);
                drop(l);
                std::thread::sleep(Duration::from_millis(400));
            }
        });
        let auto_update = Arc::new(AtomicBool::new(cfg.auto_update));
        let au = auto_update.clone();
        let updater = Updater::start(move || au.load(Relaxed));
        Ok(Box::new(Gui { updater, auto_update, cfg, opts, host: None, host_error: None, perms: os::permissions(), autostart: os::autostart(), checked_us: 0, found,
                          conn: None, ask: None, manual: String::new(), notice: None }))
    })).map_err(|e| anyhow::anyhow!("창을 열 수 없습니다: {e}"))?;
    Ok(0)
}

fn style(ctx: &egui::Context) {
    if let Some(b) = os::korean_font() {
        let mut f = egui::FontDefinitions::default();
        f.font_data.insert("ko".into(), Arc::new(egui::FontData::from_owned(b)));
        for v in f.families.values_mut() { v.insert(0, "ko".into()) }
        ctx.set_fonts(f);
    }
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 8.0);
        s.spacing.button_padding = vec2(12.0, 6.0);
        for (k, v) in s.text_styles.iter_mut() {
            v.size = match k { egui::TextStyle::Heading => 19.0, egui::TextStyle::Small => 12.0, _ => 14.0 };
        }
    });
}

fn card(ui: &mut Ui, f: impl FnOnce(&mut Ui)) {
    egui::Frame::group(ui.style()).inner_margin(14.0).corner_radius(10.0).fill(ui.visuals().faint_bg_color).show(ui, |ui| {
        ui.set_width(ui.available_width());
        f(ui)
    });
}
fn small(ui: &mut Ui, s: &str) { ui.label(RichText::new(s).small().weak()); }

fn exe() -> std::io::Result<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(p) = std::env::var_os("QUICKLINK_EXE") { return Ok(p.into()) }
    std::env::current_exe()
}

impl Gui {
    /// 허용 여부와 권한에 맞춰 조종받기를 켜고 끈다.
    fn sync(&mut self) {
        if now_us() - self.checked_us < 1_000_000 { return }
        self.checked_us = now_us();
        self.perms = os::permissions();
        let want = self.cfg.allow_control && self.perms.iter().all(|p| p.ok || !p.required);
        if want && self.host.is_none() {
            self.opts.pin = self.cfg.pin.clone();
            self.opts.swap_ctrl_cmd = self.cfg.swap_ctrl_cmd;
            match Host::start(self.opts.clone()) {
                Ok(h) => (self.host, self.host_error) = (Some(h), None),
                Err(_) => self.host_error = Some(format!("UDP {} 포트를 다른 프로그램이 쓰고 있습니다. QuickLink가 이미 켜져 있는지 확인하세요.", self.opts.port)),
            }
        } else if !want {
            if let Some(h) = self.host.take() { h.stop() }
            self.host_error = None;
        }
    }

    fn connect(&mut self, t: Target, pin: String) {
        let run = || -> anyhow::Result<Conn> {
            let mut c = Command::new(exe()?);
            c.args(["--view", &t.addr, "--name", &t.name, "--port", &self.opts.port.to_string(), "--pin-stdin"]);
            if !self.cfg.audio { c.arg("--no-audio"); }
            let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
            let mut input = child.stdin.take().unwrap();
            writeln!(input, "{pin}")?;
            let ok = Arc::new(AtomicBool::new(false));
            let (o, out) = (ok.clone(), child.stdout.take().unwrap());
            std::thread::spawn(move || for l in std::io::BufReader::new(out).lines().map_while(Result::ok) { if l == "CONNECTED" { o.store(true, Relaxed) } });
            Ok(Conn { child, input: Some(input), key: t.key.clone(), pin, ok, saved: false })
        };
        match run() {
            Ok(c) => { self.notice = None; self.ask = None; self.conn = Some(c) }
            Err(e) => self.notice = Some((format!("조종 창을 열 수 없습니다: {e}"), true)),
        }
    }

    fn start(&mut self, t: Target) {
        match self.cfg.known.get(&t.key).cloned() {
            Some(p) => { self.ask = Some((t.clone(), String::new())); self.connect(t.clone(), p); self.ask = Some((t, String::new())) }
            None => self.ask = Some((t, String::new())),
        }
        self.notice = None;
    }

    /// 조종 창의 상태를 따라간다.
    fn poll(&mut self) {
        let Some(c) = &mut self.conn else { return };
        if c.ok.load(Relaxed) && !c.saved {
            c.saved = true;
            self.cfg.known.insert(c.key.clone(), c.pin.clone());
            self.cfg.save();
        }
        let Ok(Some(st)) = c.child.try_wait() else { return };
        let (key, was_ok) = (c.key.clone(), c.saved);
        self.conn = None;
        let mut keep = false;
        self.notice = match st.code() {
            Some(EXIT_PIN) => {
                self.cfg.known.remove(&key);
                self.cfg.save();
                keep = true;
                Some(("PIN이 맞지 않습니다. 상대 컴퓨터의 QuickLink 창에 보이는 숫자를 입력하세요.".into(), true))
            }
            Some(EXIT_LOCKED) => Some(("PIN을 여러 번 틀려 잠겼습니다. 1분 뒤에 다시 연결하세요.".into(), true)),
            Some(EXIT_ENDED) => Some(("상대 컴퓨터에서 연결을 끊었거나 다른 기기가 연결했습니다.".into(), false)),
            Some(EXIT_NO_ANSWER) => Some(("응답이 없습니다. 상대 컴퓨터에서 QuickLink가 켜져 있는지, 방화벽이 막고 있지 않은지 확인하세요.".into(), true)),
            Some(0) => None,
            _ => Some((if was_ok { "조종 창이 예기치 않게 닫혔습니다." } else { "조종 창을 열지 못했습니다." }.into(), true)),
        };
        if !keep { self.ask = None }
    }

    fn install(&mut self, file: &std::path::Path) {
        // 새 앱이 같은 포트를 쓸 수 있게 먼저 닫는다
        if let Some(h) = self.host.take() { h.stop() }
        match crate::update::install(file) {
            // 창이 닫히기를 기다리면 그 사이 한 번 더 설치하려 들 수 있어 바로 끝낸다
            Ok(()) => std::process::exit(0),
            Err(e) => self.updater.failed(format!("{e:#}")),
        }
    }

    /// 아무도 연결하지 않았을 때만 저절로 바꾼다.
    fn auto_install(&mut self) {
        let idle = self.conn.is_none() && self.ask.is_none() && self.host.as_ref().is_none_or(|h| h.client().is_none());
        if self.cfg.auto_update && idle && let Status::Ready { file, silent: true, .. } = self.updater.status() { self.install(&file) }
    }

    fn update_ui(&mut self, ui: &mut Ui) {
        match self.updater.status() {
            Status::None => {}
            Status::Downloading(v) => { ui.horizontal(|ui| { ui.spinner(); ui.label(format!("새 버전 {v} 받는 중…")); }); }
            Status::Ready { version, file, silent } => card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("새 버전 {version}")).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| if ui.button("지금 업데이트").clicked() { self.install(&file) });
                });
                small(ui, if silent { "연결이 끝나면 저절로 바뀝니다." } else { "이번에는 업데이트한 뒤 화면 녹화와 손쉬운 사용 권한을 다시 허용해야 합니다." });
            }),
            Status::Failed(e) => { ui.colored_label(RED, format!("업데이트하지 못했습니다: {e}")); ui.hyperlink_to("직접 받기", PAGE); }
        }
    }

    fn remote_ui(&mut self, ui: &mut Ui) {
        ui.heading(RichText::new("다른 컴퓨터 조종하기").strong());
        if let Some((m, bad)) = &self.notice {
            ui.colored_label(if *bad { RED } else { ui.visuals().text_color() }, m);
        }
        let list = self.found.lock().unwrap().clone();
        let busy = self.conn.is_some();
        for f in &list {
            let t = Target { key: hex(&f.id), name: f.name.clone(), addr: f.addr.ip().to_string() };
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&f.name).strong().size(15.0));
                        small(ui, &format!("{}  {}", if f.windows { "Windows" } else { "Mac" }, t.addr));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if f.version != VERSION { small(ui, "버전이 달라 연결할 수 없습니다"); return }
                        if self.conn.as_ref().is_some_and(|c| c.key == t.key) {
                            if ui.button("끊기").clicked() && let Some(c) = &mut self.conn { c.input = None }
                            ui.colored_label(GREEN, if self.conn.as_ref().is_some_and(|c| c.saved) { "조종 중" } else { "연결 중…" });
                        } else if ui.add_enabled(!busy, egui::Button::new("연결")).clicked() { self.start(t.clone()) }
                    });
                });
                if !busy { self.pin_ui(ui, &t.key) }
            });
        }
        if list.is_empty() {
            card(ui, |ui| {
                ui.horizontal(|ui| { ui.spinner(); ui.label("같은 네트워크에서 찾는 중…"); });
                small(ui, "조종할 컴퓨터에서도 QuickLink를 켜고 '이 컴퓨터 조종 허용'을 켜 두세요.");
            });
        }
        ui.horizontal(|ui| {
            let w = ui.available_width() - 64.0;
            let r = ui.add(egui::TextEdit::singleline(&mut self.manual).hint_text("목록에 없으면 IP 주소 입력").desired_width(w));
            let go = ui.add_enabled(!busy && !self.manual.trim().is_empty(), egui::Button::new("연결")).clicked()
                || r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.manual.trim().is_empty() && !busy;
            if go {
                let a = self.manual.trim().to_string();
                self.start(Target { key: a.clone(), name: a.clone(), addr: a });
            }
        });
        if !busy && let Some(k) = self.ask.as_ref().map(|a| a.0.key.clone()) && !list.iter().any(|f| hex(&f.id) == k) { self.pin_ui(ui, &k) }
    }

    fn pin_ui(&mut self, ui: &mut Ui, key: &str) {
        let Some((t, s)) = self.ask.as_mut().filter(|a| a.0.key == key) else { return };
        ui.separator();
        ui.label(format!("{}의 QuickLink 창에 보이는 PIN 6자리", t.name));
        let mut go = false;
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(s).font(FontId::monospace(22.0)).desired_width(130.0).char_limit(7));
            if s.is_empty() { r.request_focus() }
            s.retain(|c| c.is_ascii_digit());
            s.truncate(6);
            go = s.len() == 6; // 다 입력하면 바로 연결
        });
        if go { let (t, s) = (t.clone(), s.clone()); self.connect(t.clone(), s); self.ask = Some((t, String::new())) }
    }

    fn local_ui(&mut self, ui: &mut Ui) {
        ui.heading(RichText::new("이 컴퓨터").strong());
        card(ui, |ui| {
            if ui.checkbox(&mut self.cfg.allow_control, "이 컴퓨터 조종 허용").changed() { self.cfg.save(); self.checked_us = 0 }
            if !self.cfg.allow_control { small(ui, "꺼져 있어 다른 컴퓨터에서 보이지 않습니다."); return }
            let mut blocked = false;
            for p in self.perms.iter().filter(|p| !p.ok) {
                blocked |= p.required;
                ui.horizontal(|ui| {
                    ui.vertical(|ui| { ui.colored_label(RED, format!("'{}' 권한 필요", p.name)); small(ui, p.why); });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| if ui.button("설정 열기").clicked() { p.ask() });
                });
            }
            if blocked { small(ui, "허용한 뒤에도 그대로면 QuickLink를 종료하고 다시 여세요."); return }
            if let Some(e) = &self.host_error { ui.colored_label(RED, e); return }
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    small(ui, "PIN");
                    ui.label(RichText::new(format!("{} {}", &self.cfg.pin[..3], &self.cfg.pin[3..])).font(FontId::monospace(30.0)).strong());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| if ui.button("새 PIN").clicked() {
                    self.cfg.pin = random_pin();
                    self.cfg.save();
                    if let Some(h) = &self.host { h.set_pin(&self.cfg.pin) }
                });
            });
            let Some(h) = &self.host else { return };
            ui.horizontal(|ui| match h.client() {
                Some(c) => {
                    ui.colored_label(GREEN, format!("{}에서 조종 중", c.ip()));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| if ui.button("연결 끊기").clicked() { h.disconnect() });
                }
                None => small(ui, "연결을 기다리는 중입니다. 이 창을 최소화해도 계속 연결을 받습니다."),
            });
            if let Some(e) = h.error() { ui.colored_label(RED, e); }
        });
    }

    fn settings_ui(&mut self, ui: &mut Ui) {
        ui.collapsing("설정", |ui| {
            let mut ch = false;
            ui.label("조종할 때");
            ch |= ui.add(egui::Slider::new(&mut self.cfg.bitrate_mbps, 5..=150).suffix(" Mbps").text("화질")).changed();
            egui::ComboBox::from_label("최대 fps").selected_text(if self.cfg.fps == 0 { "모니터에 맞춤".into() } else { self.cfg.fps.to_string() }).show_ui(ui, |ui| {
                for f in [0, 30, 60, 90, 120, 144, 165, 240] {
                    ch |= ui.selectable_value(&mut self.cfg.fps, f, if f == 0 { "모니터에 맞춤".into() } else { f.to_string() }).changed();
                }
            });
            ch |= ui.checkbox(&mut self.cfg.audio, "소리 듣기").changed();
            small(ui, "다음에 연결할 때 적용됩니다.");
            ui.add_space(6.0);
            ui.label("조종받을 때");
            if ui.checkbox(&mut self.cfg.swap_ctrl_cmd, "Ctrl과 ⌘(Win) 키 맞바꾸기").changed() {
                ch = true;
                if let Some(h) = &self.host { h.set_swap(self.cfg.swap_ctrl_cmd) }
            }
            if let Some(on) = &mut self.autostart && ui.checkbox(on, "로그인할 때 자동 실행").changed() {
                if let Err(e) = os::set_autostart(*on) { self.notice = Some((format!("자동 실행을 바꾸지 못했습니다: {e}"), true)) }
                self.autostart = os::autostart();
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.checkbox(&mut self.cfg.auto_update, "자동 업데이트").changed() { ch = true; self.auto_update.store(self.cfg.auto_update, Relaxed) }
                if ui.button("지금 확인").clicked() { self.updater.check() }
            });
            if ch { self.cfg.save() }
        });
    }
}

impl eframe::App for Gui {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.sync();
        self.poll();
        self.auto_install();
        ctx.request_repaint_after(Duration::from_millis(300));
    }
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) { self.body(ui) }
    #[cfg(not(windows))]
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) { self.close() }
    #[cfg(windows)]
    fn on_exit(&mut self) { self.close() }
}

impl Gui {
    fn close(&mut self) {
        if let Some(h) = &self.host { h.stop() }
        if let Some(c) = &mut self.conn { c.input = None }
    }
    fn body(&mut self, ui: &mut Ui) {
        egui::CentralPanel::default().frame(egui::Frame::central_panel(ui.style()).inner_margin(18.0)).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.update_ui(ui);
                self.remote_ui(ui);
                ui.add_space(14.0);
                self.local_ui(ui);
                ui.add_space(10.0);
                self.settings_ui(ui);
                ui.add_space(6.0);
                small(ui, &format!("QuickLink {}", crate::update::VERSION));
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Pos2, RawInput, Rect, Shape};

    fn texts(s: &Shape, out: &mut Vec<(String, Pos2)>) {
        match s {
            Shape::Text(t) => out.push((t.galley.text().into(), t.pos + t.galley.size() / 2.0)),
            Shape::Vec(v) => v.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }
    struct Driver { ctx: egui::Context, g: Gui }
    impl Driver {
        fn frame(&mut self, events: Vec<Event>) -> Vec<(String, Pos2)> {
            self.g.poll();
            let i = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(440.0, 900.0))), events, ..Default::default() };
            let mut o = self.ctx.clone().run_ui(i, |ui| self.g.body(ui));
            o.textures_delta.clear();
            let mut v = vec![];
            o.shapes.iter().for_each(|s| texts(&s.shape, &mut v));
            v
        }
        fn wait(&mut self, want: &str) -> Pos2 {
            for _ in 0..400 {
                if let Some(t) = self.frame(vec![]).iter().find(|t| t.0.contains(want)) { return t.1 }
                std::thread::sleep(Duration::from_millis(25));
            }
            panic!("'{want}'이(가) 나타나지 않습니다: {:?}", self.frame(vec![]));
        }
        fn click(&mut self, what: &str) {
            let pos = self.wait(what);
            let b = |pressed| Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            self.frame(vec![Event::PointerMoved(pos)]);
            self.frame(vec![b(true)]);
            self.frame(vec![b(false)]);
        }
    }

    /// 목록에서 연결 → 틀린 PIN → 맞는 PIN → 끊기 → PIN 없이 다시 연결.
    /// 조종 창이 실제로 뜨므로 따로 실행한다: QUICKLINK_EXE와 QUICKLINK_DIR을 지정하고 `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn connect_by_clicking() {
        assert!(std::env::var_os("QUICKLINK_DIR").is_some(), "사용자 설정을 건드리지 않도록 QUICKLINK_DIR을 지정하세요");
        let port = 47931;
        let mut host = Command::new(exe().unwrap()).args(["--host", "--port", "47931", "--pin", "246810", "--test-pattern"]).spawn().unwrap();
        let mut cfg = Config::load();
        (cfg.allow_control, cfg.audio) = (false, false);
        cfg.known.clear();
        let f = Found { id: vec![7; 8], name: "시험용 컴퓨터".into(), windows: false, version: VERSION, addr: ([127, 0, 0, 1], port).into(), seen_us: 0 };
        let g = Gui { updater: Updater::start(|| false), auto_update: Default::default(), cfg, opts: HostOpts { port, ..Default::default() }, host: None, host_error: None, perms: vec![], autostart: None, checked_us: 0,
                      found: Arc::new(Mutex::new(vec![f])), conn: None, ask: None, manual: String::new(), notice: None };
        let mut d = Driver { ctx: egui::Context::default(), g };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            d.click("연결");
            d.wait("PIN 6자리");
            d.frame(vec![Event::Text("111111".into())]);
            d.wait("PIN이 맞지 않습니다");
            d.frame(vec![]);
            d.frame(vec![Event::Text("246810".into())]);
            d.wait("조종 중");
            assert_eq!(d.g.cfg.known.get(&hex(&[7; 8])).map(String::as_str), Some("246810"));
            d.click("끊기");
            d.wait("이 컴퓨터");
            while d.g.conn.is_some() { d.frame(vec![]); std::thread::sleep(Duration::from_millis(20)); }
            assert!(d.g.notice.is_none(), "{:?}", d.g.notice);
            d.click("연결");
            d.wait("조종 중");
            d.click("끊기");
            while d.g.conn.is_some() { d.frame(vec![]); std::thread::sleep(Duration::from_millis(20)); }
        }));
        if let Some(c) = &mut d.g.conn { let _ = c.child.kill(); }
        let _ = host.kill();
        if let Err(e) = r { std::panic::resume_unwind(e) }
    }
}
