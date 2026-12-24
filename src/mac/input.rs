//! 받은 입력을 CGEvent로 넣는다. (손쉬운 사용 권한 필요)
use super::Shared;
use crate::keymap;
use crate::proto::*;
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::*;
use std::collections::BTreeSet;

pub struct Injector {
    src: Shared<Option<CFRetained<CGEventSource>>>,
    flags: CGEventFlags,
    buttons: BTreeSet<u8>,
    click: (u8, u64, i64), // (버튼, 시각, 연속 횟수)
}

fn cursor() -> CGPoint { CGEvent::location(CGEvent::new(None).as_deref()) }

impl Injector {
    pub fn new() -> Self {
        Self { src: Shared(CGEventSource::new(CGEventSourceStateID::HIDSystemState)), flags: CGEventFlags(0), buttons: BTreeSet::new(), click: (0, 0, 0) }
    }
    fn post(&self, e: Option<CFRetained<CGEvent>>) {
        CGEvent::set_flags(e.as_deref(), self.flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, e.as_deref());
    }

    pub fn handle(&mut self, p: &[u8], swap: bool) {
        let b = CGDisplayBounds(CGMainDisplayID());
        let (w, h) = (b.size.width - 1.0, b.size.height - 1.0);
        match p[0] {
            MOUSE_ABS => self.move_to(CGPoint { x: b.origin.x + u16_at(p, 1) as f64 / 65535.0 * w, y: b.origin.y + u16_at(p, 3) as f64 / 65535.0 * h }, 0, 0),
            MOUSE_REL => {
                let (dx, dy, c) = (i16_at(p, 1), i16_at(p, 3), cursor());
                self.move_to(CGPoint { x: (c.x + dx as f64).clamp(b.origin.x, b.origin.x + w), y: (c.y + dy as f64).clamp(b.origin.y, b.origin.y + h) }, dx as i64, dy as i64);
            }
            MOUSE_BTN => self.button(p[1], p[2] != 0),
            // 1/120칸 단위 → 픽셀 스크롤
            WHEEL => {
                let px = |v: i16| (v as i32 * 40) / 120;
                self.post(CGEvent::new_scroll_wheel_event2(self.src.0.as_deref(), CGScrollEventUnit::Pixel, 2, px(i16_at(p, 3)), px(i16_at(p, 1)), 0));
            }
            LANG => super::set_korean_input(p[1] != 0),
            KEY => self.key(u16_at(p, 1), p[3] != 0, swap),
            _ => {}
        }
    }

    fn move_to(&self, at: CGPoint, dx: i64, dy: i64) {
        let (t, b) = match self.buttons.first() {
            Some(1) => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
            Some(3) => (CGEventType::RightMouseDragged, CGMouseButton::Right),
            Some(_) => (CGEventType::OtherMouseDragged, CGMouseButton::Center),
            None => (CGEventType::MouseMoved, CGMouseButton::Left),
        };
        let e = CGEvent::new_mouse_event(self.src.0.as_deref(), t, at, b);
        // 게임은 커서 위치가 아니라 이동량을 읽는다
        CGEvent::set_integer_value_field(e.as_deref(), CGEventField::MouseEventDeltaX, dx);
        CGEvent::set_integer_value_field(e.as_deref(), CGEventField::MouseEventDeltaY, dy);
        self.post(e);
    }

    fn button(&mut self, n: u8, down: bool) {
        let (t, b) = match (n, down) {
            (1, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            (1, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            (3, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
            (3, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            (_, true) => (CGEventType::OtherMouseDown, CGMouseButton(n.max(3) as u32 - 1)),
            (_, false) => (CGEventType::OtherMouseUp, CGMouseButton(n.max(3) as u32 - 1)),
        };
        if down {
            self.buttons.insert(n);
            let now = now_us();
            let again = self.click.0 == n && now - self.click.1 < 350_000;
            self.click = (n, now, if again { self.click.2 + 1 } else { 1 });
        } else { self.buttons.remove(&n); }
        let e = CGEvent::new_mouse_event(self.src.0.as_deref(), t, cursor(), b);
        CGEvent::set_integer_value_field(e.as_deref(), CGEventField::MouseEventClickState, self.click.2);
        self.post(e);
    }

    fn key(&mut self, hid: u16, down: bool, swap: bool) {
        // Ctrl과 ⌘ 맞바꾸기: 224↔227, 228↔231
        let hid = match hid { 224 | 228 if swap => hid + 3, 227 | 231 if swap => hid - 3, h => h };
        let Some(code) = keymap::to_mac(hid) else { return };
        let e = CGEvent::new_keyboard_event(self.src.0.as_deref(), code, down);
        let mask = match hid {
            224 | 228 => CGEventFlags::MaskControl,
            225 | 229 => CGEventFlags::MaskShift,
            226 | 230 => CGEventFlags::MaskAlternate,
            227 | 231 => CGEventFlags::MaskCommand,
            _ => CGEventFlags(0),
        };
        if mask.0 != 0 {
            self.flags = CGEventFlags(if down { self.flags.0 | mask.0 } else { self.flags.0 & !mask.0 });
            CGEvent::set_type(e.as_deref(), CGEventType::FlagsChanged);
        }
        self.post(e);
    }
}
