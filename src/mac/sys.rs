use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString, NSURL};
use objc2_service_management::{SMAppService, SMAppServiceStatus};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(o: *const CFDictionary) -> u8;
    static kAXTrustedCheckOptionPrompt: &'static CFString;
}
unsafe extern "C" { fn pthread_set_qos_class_self_np(class: u32, rel: i32) -> i32; }

/// 이 스레드를 가장 높은 우선순위(성능 코어)로 올린다.
pub fn boost_thread() { unsafe { pthread_set_qos_class_self_np(0x21, 0); } }
pub fn init_process() {}

#[allow(deprecated)] // 대체 API에는 컴퓨터 이름을 읽는 기능이 없다
pub fn computer_name() -> String {
    objc2_foundation::NSHost::currentHost().localizedName().map_or("Mac".into(), |s| s.to_string())
}

/// 화면이 꺼지거나 앱이 느려지지 않게 막는다. 놓으면 풀린다.
pub struct KeepAwake(Retained<ProtocolObject<dyn NSObjectProtocol>>);
unsafe impl Send for KeepAwake {}
impl KeepAwake {
    pub fn new() -> Self {
        let o = NSActivityOptions::UserInitiated | NSActivityOptions::LatencyCritical | NSActivityOptions::IdleDisplaySleepDisabled;
        Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(o, &NSString::from_str("QuickLink")))
    }
}
impl Drop for KeepAwake { fn drop(&mut self) { unsafe { NSProcessInfo::processInfo().endActivity(&self.0) } } }

/// 조종받는 데 필요한 권한. 하나라도 없으면 사용자에게 보여 준다.
pub struct Permission { pub name: &'static str, pub why: &'static str, pub ok: bool, pub required: bool, pane: &'static str }
impl Permission {
    /// 시스템의 권한 안내를 띄우고 설정 화면을 연다.
    pub fn ask(&self) {
        if self.required { objc2_core_graphics::CGRequestScreenCaptureAccess(); }
        else {
            unsafe {
                let d = CFDictionary::from_slices(&[kAXTrustedCheckOptionPrompt], &[CFBoolean::new(true)]);
                AXIsProcessTrustedWithOptions((&*d as *const CFDictionary<CFString, CFBoolean>).cast());
            }
        }
        let u = format!("x-apple.systempreferences:com.apple.preference.security?{}", self.pane);
        if let Some(u) = NSURL::URLWithString(&NSString::from_str(&u)) { NSWorkspace::sharedWorkspace().openURL(&u); }
    }
}
pub fn permissions() -> Vec<Permission> {
    vec![
        Permission { name: "화면 및 시스템 오디오 녹화", why: "화면과 소리를 보내는 데 필요합니다", required: true,
                     ok: objc2_core_graphics::CGPreflightScreenCaptureAccess(), pane: "Privacy_ScreenCapture" },
        Permission { name: "손쉬운 사용", why: "마우스와 키보드를 움직이는 데 필요합니다", required: false,
                     ok: unsafe { AXIsProcessTrusted() != 0 }, pane: "Privacy_Accessibility" },
    ]
}

/// 로그인할 때 자동 실행. .app으로 실행했을 때만 쓸 수 있다.
pub fn autostart() -> Option<bool> {
    objc2_foundation::NSBundle::mainBundle().bundleIdentifier()?;
    Some(unsafe { SMAppService::mainAppService().status() } == SMAppServiceStatus::Enabled)
}
pub fn set_autostart(on: bool) -> Result<(), String> {
    let s = unsafe { SMAppService::mainAppService() };
    unsafe { if on { s.registerAndReturnError() } else { s.unregisterAndReturnError() } }
        .map_err(|e| e.localizedDescription().to_string())
}

pub fn korean_font() -> Option<Vec<u8>> { std::fs::read("/System/Library/Fonts/AppleSDGothicNeo.ttc").ok() }

/// 단축키 가로채기는 Windows에만 필요하다.
pub fn grab_keys(_on: bool) {}
pub fn install_key_hook(_f: Box<dyn Fn(u16, bool)>) {}
