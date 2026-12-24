use windows::Win32::Foundation::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Media::timeBeginPeriod;
use windows::Win32::System::Com::*;
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Power::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::{ComputerNamePhysicalDnsHostname, GetComputerNameExW};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::core::{HSTRING, PWSTR, w};

pub fn init_process() {
    unsafe {
        // 터미널에서 실행했을 때는 그 터미널에 출력한다
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        timeBeginPeriod(1);
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    }
}
/// COM과 Media Foundation을 이 스레드에서 쓸 수 있게 한다.
pub(super) fn init_mf() -> windows::core::Result<()> {
    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); MFStartup(MF_VERSION, MFSTARTUP_FULL) }
}
pub fn boost_thread() { unsafe { let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST); } }

pub fn computer_name() -> String {
    let (mut b, mut n) = ([0u16; 256], 256u32);
    match unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, Some(PWSTR(b.as_mut_ptr())), &mut n) } {
        Ok(()) => String::from_utf16_lossy(&b[..n as usize]),
        Err(_) => "Windows PC".into(),
    }
}

/// 화면이 꺼지거나 잠들지 않게 막는다. 놓으면 풀린다.
pub struct KeepAwake(std::sync::mpsc::Sender<()>);
impl KeepAwake {
    pub fn new() -> Self {
        // 이 설정은 스레드에 묶이므로 전용 스레드에서 켜고 끈다
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
            let _ = rx.recv();
            SetThreadExecutionState(ES_CONTINUOUS);
        });
        Self(tx)
    }
}

/// Windows는 화면 캡처와 입력에 따로 권한이 필요하지 않다.
pub struct Permission { pub name: &'static str, pub why: &'static str, pub ok: bool, pub required: bool }
impl Permission { pub fn ask(&self) {} }
pub fn permissions() -> Vec<Permission> { vec![] }

const RUN: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
pub fn autostart() -> Option<bool> {
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, w!("QuickLink"), RRF_RT_REG_SZ, None, None, None) };
    Some(r == ERROR_SUCCESS)
}
pub fn set_autostart(on: bool) -> Result<(), String> {
    let r = unsafe {
        if on {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let v = HSTRING::from(format!("\"{}\"", exe.display()));
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN, w!("QuickLink"), REG_SZ.0, Some(v.as_ptr().cast()), (v.len() as u32 + 1) * 2)
        } else { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, w!("QuickLink")) }
    };
    r.ok().map_err(|e| e.message())
}

pub fn korean_font() -> Option<Vec<u8>> {
    let d = std::env::var("WINDIR").unwrap_or("C:\\Windows".into());
    std::fs::read(format!("{d}\\Fonts\\malgun.ttf")).ok()
}

pub fn alert(msg: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
    unsafe { MessageBoxW(None, &windows::core::HSTRING::from(msg), windows::core::w!("QuickLink"), MB_ICONERROR); }
}

// 한/영 상태 맞추기는 Mac끼리만 한다. Windows의 한/영 키는 키 그대로 전달된다.
pub fn korean_input() -> Option<bool> { None }
pub fn on_input_change(_: Box<dyn Fn()>) {}
pub fn idle(d: std::time::Duration) { std::thread::sleep(d) }
