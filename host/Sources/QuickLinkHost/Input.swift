import Foundation
import ApplicationServices

/// 클라이언트 입력을 CGEvent로 macOS에 주입한다. (손쉬운 사용 권한 필요)
final class InputInjector {
    private let src = CGEventSource(stateID: .hidSystemState)
    private let displayID: CGDirectDisplayID
    private let swapCtrlCmd: Bool
    private var flags: CGEventFlags = []
    private var buttonsDown = Set<Int>()
    private var lastClick: (button: Int, time: TimeInterval, count: Int64) = (0, 0, 0)

    init(displayID: CGDirectDisplayID, swapCtrlCmd: Bool) {
        self.displayID = displayID
        self.swapCtrlCmd = swapCtrlCmd
    }

    static var isTrusted: Bool {
        let opts = [kAXTrustedCheckOptionPrompt.takeUnretainedValue(): true] as CFDictionary
        return AXIsProcessTrustedWithOptions(opts)
    }

    func handle(type: UInt8, _ p: UnsafeRawBufferPointer) {
        switch type {
        case 0x10 where p.count >= 4:
            let b = CGDisplayBounds(displayID)
            let x = b.minX + CGFloat(get16(p, 0)) / 65535.0 * (b.width - 1)
            let y = b.minY + CGFloat(get16(p, 2)) / 65535.0 * (b.height - 1)
            move(to: CGPoint(x: x, y: y), dx: 0, dy: 0)
        case 0x11 where p.count >= 4:
            let dx = Int16(bitPattern: get16(p, 0)), dy = Int16(bitPattern: get16(p, 2))
            let cur = CGEvent(source: nil)?.location ?? .zero
            let b = CGDisplayBounds(displayID)
            let x = min(max(cur.x + CGFloat(dx), b.minX), b.maxX - 1)
            let y = min(max(cur.y + CGFloat(dy), b.minY), b.maxY - 1)
            move(to: CGPoint(x: x, y: y), dx: Int64(dx), dy: Int64(dy))
        case 0x12 where p.count >= 2:
            button(Int(p[0]), down: p[1] != 0)
        case 0x13 where p.count >= 4:
            let dx = Int32(Int16(bitPattern: get16(p, 0))), dy = Int32(Int16(bitPattern: get16(p, 2)))
            if let e = CGEvent(scrollWheelEvent2Source: src, units: .line, wheelCount: 2,
                               wheel1: dy, wheel2: dx, wheel3: 0) {
                e.flags = flags
                e.post(tap: .cghidEventTap)
            }
        case 0x14 where p.count >= 3:
            key(hid: get16(p, 0), down: p[2] != 0)
        default:
            break
        }
    }

    private var location: CGPoint { CGEvent(source: nil)?.location ?? .zero }

    private func move(to pt: CGPoint, dx: Int64, dy: Int64) {
        let type: CGEventType
        let btn: CGMouseButton
        if buttonsDown.contains(1) { type = .leftMouseDragged; btn = .left }
        else if buttonsDown.contains(3) { type = .rightMouseDragged; btn = .right }
        else if buttonsDown.contains(2) { type = .otherMouseDragged; btn = .center }
        else { type = .mouseMoved; btn = .left }
        guard let e = CGEvent(mouseEventSource: src, mouseType: type, mouseCursorPosition: pt, mouseButton: btn) else { return }
        // 게임은 커서 위치가 아니라 델타 값을 읽는다
        e.setIntegerValueField(.mouseEventDeltaX, value: dx)
        e.setIntegerValueField(.mouseEventDeltaY, value: dy)
        e.flags = flags
        e.post(tap: .cghidEventTap)
    }

    private func button(_ b: Int, down: Bool) {
        let type: CGEventType
        let btn: CGMouseButton
        switch b {
        case 1: type = down ? .leftMouseDown : .leftMouseUp; btn = .left
        case 3: type = down ? .rightMouseDown : .rightMouseUp; btn = .right
        default: type = down ? .otherMouseDown : .otherMouseUp; btn = .center
        }
        if down { buttonsDown.insert(b) } else { buttonsDown.remove(b) }

        // 더블클릭 인식을 위해 click state를 직접 세어 준다
        let now = ProcessInfo.processInfo.systemUptime
        if down {
            if lastClick.button == b && now - lastClick.time < NSEvent_doubleClickInterval {
                lastClick.count += 1
            } else {
                lastClick.count = 1
            }
            lastClick.button = b
            lastClick.time = now
        }
        guard let e = CGEvent(mouseEventSource: src, mouseType: type, mouseCursorPosition: location, mouseButton: btn) else { return }
        e.setIntegerValueField(.mouseEventClickState, value: lastClick.count)
        if btn == .center { e.setIntegerValueField(.mouseEventButtonNumber, value: 2) }
        e.flags = flags
        e.post(tap: .cghidEventTap)
    }

    private func key(hid: UInt16, down: Bool) {
        guard var code = Keymap.macKeyCode(hid: hid) else { return }
        if swapCtrlCmd {
            switch code {
            case 0x3B: code = 0x37   // L Ctrl → L Cmd
            case 0x37: code = 0x3B   // L Cmd → L Ctrl
            case 0x3E: code = 0x36
            case 0x36: code = 0x3E
            default: break
            }
        }
        guard let e = CGEvent(keyboardEventSource: src, virtualKey: code, keyDown: down) else { return }

        if let mask = Keymap.modifierMask(macKeyCode: code) {
            if down { flags.insert(mask) } else { flags.remove(mask) }
            e.type = .flagsChanged
        }
        e.flags = flags
        e.post(tap: .cghidEventTap)
    }

    /// 연결이 끊기면 눌린 채로 남은 키/버튼을 모두 뗀다
    func releaseAll() {
        for b in buttonsDown { button(b, down: false) }
        flags = []
        if let e = CGEvent(keyboardEventSource: src, virtualKey: 0x3B, keyDown: false) {
            e.type = .flagsChanged; e.flags = []; e.post(tap: .cghidEventTap)
        }
    }
}

private let NSEvent_doubleClickInterval: TimeInterval = 0.35
