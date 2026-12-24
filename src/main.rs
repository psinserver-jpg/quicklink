#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! QuickLink: 같은 네트워크의 Mac과 Windows를 서로 조종하는 저지연 원격 데스크톱
mod audio;
mod client;
mod config;
mod gui;
mod host;
mod icon;
mod keymap;
#[cfg_attr(target_os = "macos", path = "mac/mod.rs")]
#[cfg_attr(windows, path = "win/mod.rs")]
mod os;
mod pattern;
mod proto;
mod rate;
mod update;
mod viewer;

use anyhow::{Context, Result, bail};
use std::net::ToSocketAddrs;

pub const EXIT_PIN: i32 = 3;
pub const EXIT_ENDED: i32 = 4;
pub const EXIT_LOCKED: i32 = 5;
pub const EXIT_NO_ANSWER: i32 = 6;

const USAGE: &str = "사용법: quicklink            앱 창 열기
       quicklink --host     창 없이 조종받기만 켜기
       quicklink --view 주소 창에서 바로 조종하기
옵션: --port N  --pin NNNNNN  --bitrate Mbps  --fps N  --no-audio  --fullscreen  --name 이름
점검: --test-pattern  --test-frames N  --drop N(%)  --version";

fn main() {
    os::init_process();
    proto::now_us();
    match run() {
        Ok(c) => std::process::exit(c),
        Err(e) => {
            eprintln!("{e:#}");
            // 창으로 켰을 때는 콘솔이 없어 오류가 보이지 않는다
            #[cfg(windows)]
            if std::env::args().len() == 1 { os::alert(&format!("{e:#}")) }
            std::process::exit(1)
        }
    }
}

fn run() -> Result<i32> {
    let mut a = std::env::args().skip(1);
    let (mut host, mut view, mut port, mut pin, mut kbps, mut fps) = (false, None, proto::PORT, None, None, None);
    let (mut audio, mut full, mut name, mut pattern, mut frames, mut drop) = (true, false, String::new(), false, 0, 0);
    let mut follow_stdin = false;
    while let Some(x) = a.next() {
        let mut v = || a.next().with_context(|| format!("{x} 뒤에 값이 필요합니다"));
        match x.as_str() {
            "--host" => host = true,
            "--view" => view = Some(v()?),
            "--port" => port = v()?.parse()?,
            "--pin" => pin = Some(v()?),
            // PIN이 프로세스 목록에 보이지 않게 앱 창은 표준 입력으로 넘긴다
            "--pin-stdin" => { let mut s = String::new(); std::io::stdin().read_line(&mut s)?; follow_stdin = true; pin = Some(s.trim().into()) }
            "--bitrate" => kbps = Some(v()?.parse::<u32>()? * 1000),
            "--fps" => fps = Some(v()?.parse()?),
            "--no-audio" => audio = false,
            "--fullscreen" => full = true,
            "--name" => name = v()?,
            "--test-pattern" => pattern = true,
            "--test-frames" => frames = v()?.parse()?,
            "--drop" => drop = v()?.parse()?,
            "--version" => { println!("QuickLink {}", env!("CARGO_PKG_VERSION")); return Ok(0) }
            "--help" | "-h" => { println!("{USAGE}"); return Ok(0) }
            x if x.starts_with("-psn") => {}
            _ => bail!("{USAGE}"),
        }
    }
    let c = config::Config::load();
    if let Some(v) = view {
        let addr = (v.as_str(), port).to_socket_addrs().or_else(|_| v.to_socket_addrs())
            .with_context(|| format!("주소를 찾을 수 없습니다: {v}"))?.find(|a| a.is_ipv4()).context("IPv4 주소가 아닙니다")?;
        let o = viewer::ViewOpts { addr, pin: pin.unwrap_or_default(), kbps: kbps.unwrap_or(c.bitrate_mbps * 1000), fps: fps.unwrap_or(c.fps),
                                   audio, fullscreen: full, follow_stdin, name: if name.is_empty() { v } else { name } };
        return if frames > 0 { viewer::run_test(o, frames, pattern) } else { viewer::run(o) };
    }
    let opts = host::HostOpts { port, pin: pin.unwrap_or(c.pin.clone()), host_id: c.host_id.clone(), swap_ctrl_cmd: c.swap_ctrl_cmd, audio, pattern, drop_pct: drop };
    if host {
        let h = host::Host::start(opts).with_context(|| format!("UDP {port} 포트를 열 수 없습니다"))?;
        host::log(&format!("연결을 기다리는 중 (UDP {port})"));
        let (mut f, mut b) = (0, 0);
        loop {
            os::idle(std::time::Duration::from_secs(2));
            let (nf, nb) = (h.frames.load(std::sync::atomic::Ordering::Relaxed), h.bytes.load(std::sync::atomic::Ordering::Relaxed));
            if h.client().is_some() { host::log(&format!("{} fps, {:.1} Mbps", (nf - f) / 2, (nb - b) as f64 * 4.0 / 1e6)) }
            (f, b) = (nf, nb);
        }
    }
    gui::run(c, opts)
}
