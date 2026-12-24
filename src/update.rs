//! 자동 업데이트: GitHub Releases의 최신 버전을 받아 확인하고 바꿔 끼운다.
//!
//! 배포할 때 함께 올린 update.json에서 버전과 SHA-256을 읽는다. GitHub API는 IP마다 시간당 60번으로
//! 제한돼 공유기나 VPN을 같이 쓰면 막히므로 쓰지 않는다. 받은 파일은 SHA-256과 비교한다. Mac에서는 새 앱이 지금 앱의 서명 조건을
//! 만족할 때만 저절로 설치한다. 서명이 달라지면 macOS가 화면 녹화·손쉬운 사용 권한을 거두기 때문이다.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 시험할 때만 다른 곳을 볼 수 있다(빌드할 때 정해짐).
const BASE: &str = match option_env!("QUICKLINK_UPDATE_BASE") { Some(v) => v, None => "https://github.com/psinserver-jpg/quicklink/releases" };
pub const PAGE: &str = "https://github.com/psinserver-jpg/quicklink/releases/latest";
const ASSET: &str = if cfg!(windows) { "quicklink.exe" } else { "QuickLink-mac.zip" };
const MAX_BYTES: u64 = 200 << 20;

/// 시험할 때만 다른 버전인 척할 수 있다(빌드할 때 정해짐).
pub const VERSION: &str = match option_env!("QUICKLINK_PRETEND_VERSION") { Some(v) => v, None => env!("CARGO_PKG_VERSION") };

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    None,
    Downloading(String),
    /// 받아서 확인까지 마침. `silent`이면 권한을 다시 묻지 않고 바꿀 수 있다.
    Ready { version: String, file: PathBuf, silent: bool },
    Failed(String),
}

fn number(v: &str) -> Option<[u32; 3]> {
    let mut n = v.trim_start_matches('v').split('.').map(|x| x.parse().ok());
    let r = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(r)
}
fn newer(new: &str, old: &str) -> bool { matches!((number(new), number(old)), (Some(a), Some(b)) if a > b) }

#[derive(serde::Deserialize)]
struct Release { version: String, sha256: std::collections::HashMap<String, String> }

/// (버전, 받을 주소, SHA-256). 주소는 안내 파일이 아니라 여기서 정한다.
fn parse(b: &[u8]) -> Result<(String, String, String)> {
    let r: Release = serde_json::from_slice(b).context("업데이트 정보를 읽을 수 없습니다")?;
    ensure!(number(&r.version).is_some(), "버전 정보가 올바르지 않습니다");
    let sum = r.sha256.get(ASSET).filter(|h| h.len() == 64).context("확인용 해시가 없습니다")?.to_lowercase();
    Ok((r.version.clone(), format!("{BASE}/download/v{}/{ASSET}", r.version), sum))
}

fn get(url: &str, limit: u64) -> Result<Vec<u8>> {
    let tls = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
    let a: ureq::Agent = ureq::Agent::config_builder().tls_config(tls).https_only(BASE.starts_with("https:")).timeout_global(Some(Duration::from_secs(300))).user_agent("quicklink-updater").build().into();
    Ok(a.get(url).call()?.body_mut().with_config().limit(limit).read_to_vec()?)
}

/// 이 앱이 놓인 곳. Mac은 .app 묶음, Windows는 실행 파일.
fn installed() -> Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    if cfg!(windows) { return Ok(exe) }
    let app = exe.ancestors().nth(3).filter(|p| p.extension().is_some_and(|e| e == "app")).context("앱 묶음으로 실행하지 않아 업데이트할 수 없습니다")?;
    ensure!(!app.to_string_lossy().contains("/AppTranslocation/"), "QuickLink를 응용 프로그램 폴더로 옮긴 뒤 다시 열어야 업데이트할 수 있습니다");
    Ok(app.into())
}
/// 바꿔 끼울 때 이름만 바꾸면 되도록 같은 폴더에 둔다.
fn beside(p: &Path, tail: &str) -> PathBuf { p.with_file_name(format!(".quicklink-{tail}")) }
fn remove(p: &Path) { let _ = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }; }

/// 새 버전이 있으면 받아서 확인한다.
fn fetch(note: impl Fn(Status)) -> Result<Status> {
    let (version, url, want) = parse(&get(&format!("{BASE}/latest/download/update.json"), 1 << 20)?)?;
    if !newer(&version, VERSION) { return Ok(Status::None) }
    let me = installed()?;
    note(Status::Downloading(version.clone()));
    let data = get(&url, MAX_BYTES)?;
    let sum = crate::config::hex(&Sha256::digest(&data));
    ensure!(sum == want, "받은 파일이 손상됐습니다");
    let new = beside(&me, "new");
    remove(&new);
    std::fs::create_dir_all(&new).context("앱이 있는 폴더에 쓸 수 없습니다")?;
    let (file, silent) = unpack(&data, &new, &me, &version).inspect_err(|_| remove(&new))?;
    Ok(Status::Ready { version, file, silent })
}

#[cfg(windows)]
fn unpack(data: &[u8], dir: &Path, _me: &Path, _v: &str) -> Result<(PathBuf, bool)> {
    ensure!(data.starts_with(b"MZ"), "실행 파일이 아닙니다");
    let f = dir.join("quicklink.exe");
    std::fs::write(&f, data)?;
    Ok((f, true))
}
#[cfg(not(windows))]
fn unpack(data: &[u8], dir: &Path, me: &Path, version: &str) -> Result<(PathBuf, bool)> {
    let out = |c: &str, a: &[&std::ffi::OsStr]| std::process::Command::new(c).args(a).output();
    let zip = dir.join("new.zip");
    std::fs::write(&zip, data)?;
    ensure!(out("/usr/bin/ditto", &["-x".as_ref(), "-k".as_ref(), zip.as_ref(), dir.as_ref()])?.status.success(), "압축을 풀 수 없습니다");
    remove(&zip);
    let app = dir.join("QuickLink.app");
    let read = |k: &str| -> Result<String> {
        let o = out("/usr/bin/plutil", &["-extract".as_ref(), k.as_ref(), "raw".as_ref(), app.join("Contents/Info.plist").as_ref()])?;
        Ok(String::from_utf8_lossy(&o.stdout).trim().into())
    };
    ensure!(read("CFBundleIdentifier")? == "io.github.psinserver-jpg.quicklink" && read("CFBundleShortVersionString")? == version, "받은 앱의 정보가 맞지 않습니다");
    ensure!(out("/usr/bin/codesign", &["--verify".as_ref(), "--deep".as_ref(), "--strict".as_ref(), app.as_ref()])?.status.success(), "받은 앱의 서명이 깨졌습니다");
    // 지금 앱의 서명 조건을 새 앱도 만족하는가
    let req = out("/usr/bin/codesign", &["-d".as_ref(), "-r-".as_ref(), me.as_ref()])?;
    let text = String::from_utf8_lossy(&req.stdout).into_owned() + &String::from_utf8_lossy(&req.stderr);
    let same = text.lines().find_map(|l| l.trim_start_matches("# ").strip_prefix("designated => ")).is_some_and(|r| {
        out("/usr/bin/codesign", &["--verify".as_ref(), format!("-R={r}").as_ref(), app.as_ref()]).is_ok_and(|o| o.status.success())
    });
    Ok((app, same))
}

/// 바꿔 끼우고 새 버전을 띄운다. 성공하면 부른 쪽이 바로 끝내야 한다.
pub fn install(file: &Path) -> Result<()> {
    let me = installed()?;
    swap(file, &me)?;
    let started = if cfg!(windows) { std::process::Command::new(&me).spawn().map(|_| true) }
        else { {
            let mut c = std::process::Command::new("/usr/bin/open");
            c.arg("-n");
            if let Ok(d) = std::env::var("QUICKLINK_DIR") { c.args(["--env", &format!("QUICKLINK_DIR={d}")]); }
            c.arg(&me).status()
        }.map(|s| s.success()) };
    if !started.unwrap_or(false) { bail!("새 버전으로 바꿨습니다. QuickLink를 다시 열어 주세요.") }
    Ok(())
}
fn swap(new: &Path, me: &Path) -> Result<()> {
    let old = beside(me, "old");
    remove(&old);
    std::fs::rename(me, &old).context("지금 앱을 옮길 수 없습니다")?;
    if let Err(e) = std::fs::rename(new, me) {
        std::fs::rename(&old, me).context("원래 앱을 되돌리지 못했습니다")?;
        return Err(e).context("새 앱을 옮길 수 없습니다");
    }
    Ok(())
}

/// 지난 업데이트가 남긴 파일을 지운다. Windows에서는 예전 앱이 완전히 끝나야 지워진다.
fn clean() { if let Ok(me) = installed() { for t in ["old", "new"] { remove(&beside(&me, t)) } } }

pub struct Updater { status: Arc<Mutex<Status>>, wake: std::sync::mpsc::Sender<()> }
impl Updater {
    /// 켤 때와 그 뒤 한 시간마다 확인한다. `on`이 false를 돌려주면 건너뛴다.
    pub fn start(on: impl Fn() -> bool + Send + 'static) -> Self {
        let status = Arc::new(Mutex::new(Status::None));
        let (wake, rx) = std::sync::mpsc::channel();
        let st = status.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            clean();
            let mut asked = false;
            loop {
                let ready = matches!(&*st.lock().unwrap(), Status::Ready { .. });
                if !ready && (asked || on()) {
                    let r = fetch(|s| *st.lock().unwrap() = s);
                    *st.lock().unwrap() = match r {
                        Ok(s) => s,
                        // 인터넷이 없을 때마다 오류를 띄우지는 않는다. 직접 눌렀을 때만 알린다.
                        Err(e) => { crate::host::log(&format!("업데이트 확인 실패: {e:#}")); if asked { Status::Failed(format!("{e:#}")) } else { Status::None } }
                    };
                }
                asked = rx.recv_timeout(Duration::from_secs(3600)).is_ok();
            }
        });
        Self { status, wake }
    }
    pub fn status(&self) -> Status { self.status.lock().unwrap().clone() }
    pub fn check(&self) { let _ = self.wake.send(()); }
    pub fn failed(&self, e: String) { *self.status.lock().unwrap() = Status::Failed(e) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 버전_비교() {
        assert!(newer("1.0.10", "1.0.9") && newer("v2.0.0", "1.9.9"));
        assert!(!newer("1.0.1", "1.0.1") && !newer("1.0.0", "1.0.1") && !newer("1.1.0-beta", "1.0.0") && !newer("", "1.0.0"));
    }
    #[test]
    fn 안내_파일_읽기() {
        let j = |v: &str, h: &str| format!(r#"{{"version":"{v}","sha256":{{"{ASSET}":"{h}"}}}}"#);
        let h = "ab".repeat(32);
        let (v, url, sum) = parse(j("9.0.0", &h).as_bytes()).unwrap();
        assert_eq!((v.as_str(), url, sum), ("9.0.0", format!("{BASE}/download/v9.0.0/{ASSET}"), h.clone()));
        assert!(parse(j("9.0.0", "").as_bytes()).is_err() && parse(j("../../x", &h).as_bytes()).is_err());
        assert!(parse(br#"{"version":"9.0.0","sha256":{}}"#).is_err() && parse(b"<html>").is_err());
    }
    #[test]
    fn 실패하면_원래_앱을_되돌린다() {
        let d = std::env::temp_dir().join(format!("ql-swap-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (me, new) = (d.join("app"), d.join("n"));
        std::fs::write(&me, "1").unwrap();
        assert!(swap(&new, &me).is_err());
        assert_eq!(std::fs::read(&me).unwrap(), b"1");
        std::fs::write(&new, "2").unwrap();
        swap(&new, &me).unwrap();
        assert_eq!(std::fs::read(&me).unwrap(), b"2");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
