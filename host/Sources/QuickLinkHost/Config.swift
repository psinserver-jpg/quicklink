import Foundation
import SystemConfiguration

/// 재시작해도 유지되는 설정: PIN, 호스트 ID, 옵션
struct Config: Codable {
    var pin: String
    var hostId: [UInt8]
    var swapCtrlCmd = false
    var introShown = false

    static let url: URL = {
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("QuickLink", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir.appendingPathComponent("host.json")
    }()

    static func randomPIN() -> String { String(format: "%06d", Int.random(in: 0...999_999)) }
    static func randomBytes(_ n: Int) -> [UInt8] { (0..<n).map { _ in UInt8.random(in: 0...255) } }

    static func load() -> Config {
        if let d = try? Data(contentsOf: url), let c = try? JSONDecoder().decode(Config.self, from: d),
           c.hostId.count == 8, c.pin.count == 6 { return c }
        let c = Config(pin: randomPIN(), hostId: randomBytes(8))
        c.save()
        return c
    }

    func save() {
        guard let d = try? JSONEncoder().encode(self) else { return }
        try? d.write(to: Self.url, options: .atomic)
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: Self.url.path)
    }

    static let computerName: String =
        (SCDynamicStoreCopyComputerName(nil, nil) as String?) ?? ProcessInfo.processInfo.hostName
}
