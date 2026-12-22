//! 받은 입력을 SendInput으로 넣고, 조종 창에서는 시스템 단축키를 가로챈다.
use crate::keymap;
use crate::proto::*;
use std::cell::RefCell;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Injector;
impl Injector {
    pub fn new() -> Self { Self }
    pub fn handle(&mut self, p: &[u8], swap: bool) {
        match p[0] {
            MOUSE_ABS => mouse(u16_at(p, 1) as i32, u16_at(p, 3) as i32, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE),
            MOUSE_REL => mouse(i16_at(p, 1) as i32, i16_at(p, 3) as i32, 0, MOUSEEVENTF_MOVE),
            MOUSE_BTN => {
                let (f, d) = match (p[1], p[2] != 0) {
                    (1, true) => (MOUSEEVENTF_LEFTDOWN, 0), (1, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0), (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (3, true) => (MOUSEEVENTF_RIGHTDOWN, 0), (3, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (n @ 4..=5, true) => (MOUSEEVENTF_XDOWN, n as i32 - 3), (n @ 4..=5, false) => (MOUSEEVENTF_XUP, n as i32 - 3),
                    _ => return,
                };
                mouse(0, 0, d, f);
            }
            WHEEL => {
                let (x, y) = (i16_at(p, 1) as i32, i16_at(p, 3) as i32);
                if y != 0 { mouse(0, 0, y, MOUSEEVENTF_WHEEL) }
                if x != 0 { mouse(0, 0, -x, MOUSEEVENTF_HWHEEL) }
            }
            KEY => {
                let hid = match u16_at(p, 1) { h @ (224 | 228) if swap => h + 3, h @ (227 | 231) if swap => h - 3, h => h };
                let up = if p[3] == 0 { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
                match hid {
                    // 한/영과 한자는 키보드 종류마다 스캔코드가 달라 가상 키로 넣는다
                    144 => key(VK_HANGUL, 0, up),
                    145 => key(VK_HANJA, 0, up),
                    _ => if let Some(s) = keymap::to_win(hid) {
                        let ext = if s & 0xff00 == 0xe000 { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
                        key(VIRTUAL_KEY(0), s & 0xff, KEYEVENTF_SCANCODE | ext | up);
                    }
                }
            }
            _ => {}
        }
    }
}
fn mouse(dx: i32, dy: i32, data: i32, f: MOUSE_EVENT_FLAGS) {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: f, time: 0, dwExtraInfo: 0 };
    send(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } });
}
fn key(vk: VIRTUAL_KEY, scan: u16, f: KEYBD_EVENT_FLAGS) {
    let ki = KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: f, time: 0, dwExtraInfo: 0 };
    send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } });
}
fn send(i: INPUT) { unsafe { SendInput(&[i], size_of::<INPUT>() as i32); } }

// ---- 조종 창: 마우스를 잠근 동안 Win, Alt+Tab 등도 상대 컴퓨터로 보낸다 ----
type KeyFn = Box<dyn Fn(u16, bool)>;
thread_local! {
    static HOOK: RefCell<(Option<KeyFn>, Option<HHOOK>)> = const { RefCell::new((None, None)) };
}
pub fn install_key_hook(f: KeyFn) { HOOK.with(|h| h.borrow_mut().0 = Some(f)) }

/// 창을 만든 스레드에서 부른다. 잠근 동안에만 훅을 걸어 평소 입력에는 영향을 주지 않는다.
pub fn grab_keys(on: bool) {
    HOOK.with(|h| {
        let mut h = h.borrow_mut();
        if on && h.1.is_none() { h.1 = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0) }.ok() }
        else if !on && let Some(k) = h.1.take() { let _ = unsafe { UnhookWindowsHookEx(k) }; }
    })
}
unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        let scan = k.scanCode as u16 | if k.flags.0 & LLKHF_EXTENDED.0 != 0 { 0xe000 } else { 0 };
        let hid = if k.vkCode == VK_HANGUL.0 as u32 { Some(144) } else if k.vkCode == VK_HANJA.0 as u32 { Some(145) } else { keymap::from_win(scan) };
        let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if k.flags.0 & LLKHF_INJECTED.0 == 0 && let Some(hid) = hid
            && HOOK.with(|h| h.try_borrow().is_ok_and(|h| h.0.as_ref().map(|f| f(hid, down)).is_some())) { return LRESULT(1) }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}
