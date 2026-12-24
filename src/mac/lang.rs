//! 한/영 입력 상태 읽기와 바꾸기(Text Input Sources). 모두 메인 스레드에서만 부를 수 있다.
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchTime};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType};
use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSOperationQueue, NSString};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::Duration;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyInputSourceLanguages: &'static CFString;
    fn TISCopyCurrentKeyboardInputSource() -> *mut CFType;
    fn TISCopyCurrentASCIICapableKeyboardInputSource() -> *mut CFType;
    static kTISPropertyInputSourceIsSelectCapable: &'static CFString;
    fn TISCreateInputSourceList(filter: *const c_void, all: u8) -> *mut CFArray;
    fn TISGetInputSourceProperty(s: &CFType, key: &CFString) -> *const c_void;
    fn TISSelectInputSource(s: &CFType) -> i32;
}

fn own(p: *mut CFType) -> Option<CFRetained<CFType>> { NonNull::new(p).map(|p| unsafe { CFRetained::from_raw(p) }) }
fn is_korean(s: &CFType) -> bool {
    unsafe {
        let Some(a) = (TISGetInputSourceProperty(s, kTISPropertyInputSourceLanguages) as *const CFArray).as_ref() else { return false };
        a.count() > 0 && (a.value_at_index(0) as *const CFString).as_ref().is_some_and(|l| l.to_string() == "ko")
    }
}

/// 켜져 있는 한국어 입력기 중 실제로 고를 수 있는 것. 상위 항목은 언어가 같아도 고를 수 없다.
fn korean_source() -> Option<CFRetained<CFType>> {
    unsafe {
        let list = CFRetained::from_raw(NonNull::new(TISCreateInputSourceList(std::ptr::null(), 0))?);
        (0..list.count()).filter_map(|i| (list.value_at_index(i) as *const CFType).as_ref())
            .find(|s| is_korean(s) && (TISGetInputSourceProperty(s, kTISPropertyInputSourceIsSelectCapable) as *const CFBoolean).as_ref().is_some_and(|b| b.as_bool()))
            .map(|s| CFRetained::retain(NonNull::from(s)))
    }
}

/// 지금 한글 입력 상태인지. 메인 스레드에서 부른다.
pub fn korean_input() -> Option<bool> { own(unsafe { TISCopyCurrentKeyboardInputSource() }).map(|s| is_korean(&s)) }

/// 메인 스레드에서 입력기를 맞춘다. 한국어 입력기가 없으면 그대로 둔다.
fn apply(korean: bool) {
    if korean_input() == Some(korean) { return }
    let to = if korean { korean_source() } else { own(unsafe { TISCopyCurrentASCIICapableKeyboardInputSource() }) };
    match to {
        Some(s) if is_korean(&s) == korean => { let r = unsafe { TISSelectInputSource(&s) }; if r != 0 { crate::host::log(&format!("입력기를 바꾸지 못했습니다 ({r})")) } }
        _ => crate::host::log("맞는 입력기가 없어 한/영 상태를 맞추지 못했습니다"),
    }
}

pub fn set_korean_input(korean: bool) {
    static TURN: AtomicU32 = AtomicU32::new(0);
    let turn = TURN.fetch_add(1, Relaxed) + 1;
    // 함께 전달된 단축키(Ctrl+Space 등)가 뒤늦게 상태를 뒤집을 수 있어 잠시 뒤 다시 맞춘다
    for ms in [0, 150, 400] {
        let at = DispatchTime::try_from(Duration::from_millis(ms)).unwrap_or(DispatchTime::NOW);
        let _ = DispatchQueue::main().after(at, move || if TURN.load(Relaxed) == turn { apply(korean) });
    }
}

/// 입력기가 바뀔 때마다 부른다.
pub fn on_input_change(f: Box<dyn Fn()>) {
    let b = RcBlock::new(move |_: NonNull<NSNotification>| f());
    unsafe {
        let o = NSDistributedNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(&NSString::from_str("com.apple.Carbon.TISNotifySelectedKeyboardInputSourceChanged")), None, Some(&NSOperationQueue::mainQueue()), &b);
        std::mem::forget(o); // 창이 닫히면 프로세스도 끝난다
    }
}

/// 창 없이 조종받을 때도 메인 스레드의 일이 처리되게 하며 기다린다.
pub fn idle(d: Duration) {
    use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
    let t = std::time::Instant::now();
    while let Some(left) = d.checked_sub(t.elapsed()) {
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, left.as_secs_f64().min(0.5), false);
        std::thread::sleep(Duration::from_millis(5));
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn 문자열_키를_읽는다() { assert!(unsafe { super::kTISPropertyInputSourceLanguages }.to_string().contains("Languages")) }
}
