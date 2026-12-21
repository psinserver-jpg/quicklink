import ApplicationServices

/// USB HID 키보드 usage(= SDL scancode) → macOS 가상 키코드
enum Keymap {
    private static let table: [UInt16: CGKeyCode] = {
        var t: [UInt16: CGKeyCode] = [:]
        let letters: [CGKeyCode] = [0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E,
                                    0x2D, 0x1F, 0x23, 0x0C, 0x0F, 0x01, 0x11, 0x20, 0x09, 0x0D, 0x07, 0x10, 0x06]
        for (i, c) in letters.enumerated() { t[UInt16(4 + i)] = c }           // A..Z
        let digits: [CGKeyCode] = [0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19, 0x1D]
        for (i, c) in digits.enumerated() { t[UInt16(30 + i)] = c }           // 1..9, 0
        let fkeys: [CGKeyCode] = [0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F]
        for (i, c) in fkeys.enumerated() { t[UInt16(58 + i)] = c }            // F1..F12
        let rest: [(UInt16, CGKeyCode)] = [
            (40, 0x24), (41, 0x35), (42, 0x33), (43, 0x30), (44, 0x31),        // Enter Esc Bksp Tab Space
            (45, 0x1B), (46, 0x18), (47, 0x21), (48, 0x1E), (49, 0x2A), (50, 0x2A),
            (51, 0x29), (52, 0x27), (53, 0x32), (54, 0x2B), (55, 0x2F), (56, 0x2C),
            (57, 0x39),                                                       // Caps Lock
            (70, 0x69), (71, 0x6B), (72, 0x71),                               // PrtSc/ScrLk/Pause → F13/F14/F15
            (73, 0x72), (74, 0x73), (75, 0x74), (76, 0x75), (77, 0x77), (78, 0x79),
            (79, 0x7C), (80, 0x7B), (81, 0x7D), (82, 0x7E),                   // → ← ↓ ↑
            (83, 0x47), (84, 0x4B), (85, 0x43), (86, 0x4E), (87, 0x45), (88, 0x4C),
            (89, 0x53), (90, 0x54), (91, 0x55), (92, 0x56), (93, 0x57), (94, 0x58),
            (95, 0x59), (96, 0x5B), (97, 0x5C), (98, 0x52), (99, 0x41),
            (100, 0x0A), (103, 0x51),
            (104, 0x69), (105, 0x6B), (106, 0x71), (107, 0x6A), (108, 0x40),  // F13..F17
            (135, 0x5E), (137, 0x5D),
            (144, 0x68), (145, 0x66),                                         // 한/영, 한자
            (224, 0x3B), (225, 0x38), (226, 0x3A), (227, 0x37),               // L Ctrl Shift Alt(Option) Win(Cmd)
            (228, 0x3E), (229, 0x3C), (230, 0x3D), (231, 0x36),               // R Ctrl Shift Alt Win
        ]
        for (h, c) in rest { t[h] = c }
        return t
    }()

    static func macKeyCode(hid: UInt16) -> CGKeyCode? { table[hid] }

    static func modifierMask(macKeyCode c: CGKeyCode) -> CGEventFlags? {
        switch c {
        case 0x3B, 0x3E: return .maskControl
        case 0x38, 0x3C: return .maskShift
        case 0x3A, 0x3D: return .maskAlternate
        case 0x37, 0x36: return .maskCommand
        default: return nil
        }
    }
}
