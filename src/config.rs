//! 재시작해도 유지되는 설정
use crate::proto::random;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub pin: String,
    pub host_id: Vec<u8>,
    #[serde(default)]
    pub swap_ctrl_cmd: bool,
    #[serde(default = "yes")]
    pub allow_control: bool,
    #[serde(default = "yes")]
    pub audio: bool,
    #[serde(default = "yes")]
    pub auto_update: bool,
    #[serde(default = "bitrate")]
    pub bitrate_mbps: u32,
    /// 0 = 모니터 주사율에 맞춤
    #[serde(default)]
    pub fps: u32,
    /// 연결해 본 컴퓨터의 PIN (hostId 16진수 → PIN)
    #[serde(default)]
    pub known: BTreeMap<String, String>,
}
fn yes() -> bool { true }
fn bitrate() -> u32 { 40 }

pub fn random_pin() -> String {
    // 나머지 연산 편향이 없도록 범위를 넘는 값은 버린다
    loop {
        let v = u32::from_le_bytes(random());
        if v < 4_294_000_000 { return format!("{:06}", v % 1_000_000) }
    }
}
pub fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("QUICKLINK_DIR") { return d.into() }
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join("Library/Application Support");
    base.join("QuickLink")
}

impl Config {
    pub fn load() -> Self {
        // host.json은 0.3 이하 Mac 버전의 설정. PIN을 그대로 이어서 쓴다.
        for f in ["config.json", "host.json"] {
            if let Ok(s) = std::fs::read(dir().join(f))
                && let Ok(c) = serde_json::from_slice::<Config>(&s)
                && c.host_id.len() == 8 && c.pin.len() == 6 { return c }
        }
        let c = Config { pin: random_pin(), host_id: random::<8>().to_vec(), swap_ctrl_cmd: false, allow_control: true,
                         audio: true, auto_update: true, bitrate_mbps: bitrate(), fps: 0, known: BTreeMap::new() };
        c.save();
        c
    }
    pub fn save(&self) {
        let d = dir();
        let _ = std::fs::create_dir_all(&d);
        let tmp = d.join("config.json.tmp");
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let r = o.open(&tmp).and_then(|mut f| std::io::Write::write_all(&mut f, &serde_json::to_vec_pretty(self).unwrap()))
            .and_then(|_| std::fs::rename(&tmp, d.join("config.json")));
        if let Err(e) = r { eprintln!("설정을 저장하지 못했습니다: {e}") }
    }
}
