import Foundation
import Darwin
import CryptoKit

/// UDP 소켓 하나로 영상 송신과 입력 수신을 모두 처리한다.
final class UDPServer {
    private let fd: Int32
    private let lock = NSLock()
    private var client: sockaddr_in?
    private var lastHello: TimeInterval = 0
    private var frameId: UInt32 = 0

    static let maxPayload = 1180

    /// (type, payload) 콜백. 수신 스레드에서 호출된다.
    var onPacket: ((UInt8, UnsafeRawBufferPointer) -> Void)?
    var onClientConnected: ((String) -> Void)?
    var onClientLeft: (() -> Void)?

    // 인증 상태 (모두 lock으로 보호)
    private var pin: String
    private let hostId: [UInt8]
    private struct Challenge { var clientNonce: [UInt8]; var hostNonce: [UInt8]; var time: TimeInterval }
    private var challenges: [UInt64: Challenge] = [:]
    private var failures = 0
    private var lockedUntil: TimeInterval = 0
    private var displaced: UInt64?      // 다른 기기가 연결해서 밀려난 클라이언트

    init(port: UInt16, pin: String, hostId: [UInt8]) throws {
        self.pin = pin
        self.hostId = hostId
        fd = socket(AF_INET, SOCK_DGRAM, 0)
        guard fd >= 0 else { throw NSError(domain: "socket", code: Int(errno)) }

        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, socklen_t(MemoryLayout<Int32>.size))
        var buf: Int32 = 8 * 1024 * 1024
        setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &buf, socklen_t(MemoryLayout<Int32>.size))
        // DSCP EF: Wi‑Fi WMM의 음성/영상 큐로 보내져 지연이 줄어든다
        var tos: Int32 = 0xB8
        setsockopt(fd, IPPROTO_IP, IP_TOS, &tos, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr.s_addr = INADDR_ANY
        let r = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard r == 0 else { throw NSError(domain: "bind", code: Int(errno)) }
    }

    var hasClient: Bool {
        lock.lock(); defer { lock.unlock() }
        return client != nil && ProcessInfo.processInfo.systemUptime - lastHello < 3.0
    }

    func startReceiving() {
        let t = Thread { [weak self] in self?.recvLoop() }
        t.qualityOfService = .userInteractive
        t.name = "udp-recv"
        t.start()
    }

    private func recvLoop() {
        var buf = [UInt8](repeating: 0, count: 2048)
        while true {
            var from = sockaddr_in()
            var len = socklen_t(MemoryLayout<sockaddr_in>.size)
            let n = buf.withUnsafeMutableBytes { b in
                withUnsafeMutablePointer(to: &from) {
                    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                        recvfrom(fd, b.baseAddress, b.count, 0, $0, &len)
                    }
                }
            }
            if n <= 0 { continue }
            let type = buf[0]

            if type == 0x04 { // DISCOVER → 이름과 ID로 응답
                if n >= 6, Array(buf[1..<5]) == Self.magic {
                    reply([0x84] + Self.magic + [1] + hostId + Array(Config.computerName.utf8.prefix(64)), to: from)
                }
                continue
            }
            if type == 0x05 { if n >= 17 { sendChallenge(Array(buf[1..<17]), to: from) }; continue }
            if type == 0x06 { if n >= 49 { checkProof(Array(buf[1..<17]), Array(buf[17..<49]), from: from) }; continue }

            // 여기부터는 PIN 인증을 통과한 현재 클라이언트의 패킷만 처리한다
            let key = Self.addrKey(from)
            let now = ProcessInfo.processInfo.systemUptime
            lock.lock()
            let isCurrent = client.map { Self.addrKey($0) == key } ?? false
            let wasDisplaced = displaced == key
            var resumed = false
            if isCurrent && type == 0x01 {
                resumed = now - lastHello >= 3.0
                lastHello = now
            }
            if isCurrent && type == 0x07 { client = nil }   // BYE
            lock.unlock()
            if !isCurrent {
                if type == 0x01 { reply([0x87, wasDisplaced ? 2 : 1], to: from) }
                continue
            }
            if type == 0x07 { onClientLeft?(); continue }
            if resumed { onClientConnected?(Self.describe(from)) }

            if type == 0x03 && n >= 9 { // PING → PONG
                var pong = [UInt8](repeating: 0, count: 9)
                pong[0] = 0x83
                for i in 1..<9 { pong[i] = buf[i] }
                sendRaw(pong)
                continue
            }
            buf.withUnsafeBytes { b in
                onPacket?(type, UnsafeRawBufferPointer(rebasing: b[1..<n]))
            }
        }
    }

    // MARK: 검색과 PIN 인증

    static let magic: [UInt8] = Array("QLNK".utf8)

    static func addrKey(_ a: sockaddr_in) -> UInt64 { UInt64(a.sin_addr.s_addr) << 16 | UInt64(a.sin_port) }

    static func describe(_ a: sockaddr_in) -> String {
        var ip = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
        var x = a.sin_addr
        inet_ntop(AF_INET, &x, &ip, socklen_t(INET_ADDRSTRLEN))
        return String(cString: ip)
    }

    private func reply(_ bytes: [UInt8], to addr: sockaddr_in) {
        var a = addr
        let r = bytes.withUnsafeBytes { b in
            withUnsafePointer(to: &a) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    sendto(fd, b.baseAddress, b.count, 0, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
                }
            }
        }
        if r < 0 { log("응답 전송 실패 (\(String(cString: strerror(errno)))): 로컬 네트워크 권한을 확인하세요") }
    }

    private func sendChallenge(_ clientNonce: [UInt8], to addr: sockaddr_in) {
        let now = ProcessInfo.processInfo.systemUptime, key = Self.addrKey(addr)
        lock.lock()
        challenges = challenges.filter { now - $0.value.time < 10 }
        var ch = challenges[key]
        if ch == nil || ch!.clientNonce != clientNonce {
            guard challenges.count < 256 else { lock.unlock(); return }
            ch = Challenge(clientNonce: clientNonce, hostNonce: Config.randomBytes(16), time: now)
            challenges[key] = ch
        }
        lock.unlock()
        reply([0x85] + clientNonce + ch!.hostNonce + hostId, to: addr)
    }

    private func checkProof(_ clientNonce: [UInt8], _ proof: [UInt8], from: sockaddr_in) {
        let now = ProcessInfo.processInfo.systemUptime, key = Self.addrKey(from)
        lock.lock()
        guard let ch = challenges[key], ch.clientNonce == clientNonce, now - ch.time < 10 else { lock.unlock(); return }
        challenges[key] = nil
        var result: UInt8
        if now < lockedUntil {
            result = 2
        } else {
            let msg = Array("QL1".utf8) + ch.hostNonce + clientNonce + hostId
            let ok = HMAC<SHA256>.isValidAuthenticationCode(proof, authenticating: msg,
                                                            using: SymmetricKey(data: Array(pin.utf8)))
            result = ok ? 0 : 1
            if ok {
                failures = 0
                if let old = client, Self.addrKey(old) != key, now - lastHello < 3.0 { displaced = Self.addrKey(old) }
                if displaced == key { displaced = nil }
                client = from
                lastHello = now
            } else {
                failures += 1
                if failures >= 5 { failures = 0; lockedUntil = now + 60 }
            }
        }
        lock.unlock()
        reply([0x86, result] + clientNonce, to: from)
        if result == 0 { onClientConnected?(Self.describe(from)) }
        else { log("PIN 인증 실패: \(Self.describe(from))") }
    }

    func setPIN(_ p: String) { lock.lock(); pin = p; challenges = [:]; lock.unlock(); disconnect() }

    /// 현재 클라이언트를 끊는다. 다시 연결하려면 인증을 새로 해야 한다.
    func disconnect() {
        lock.lock()
        let old = client
        client = nil
        if let old { displaced = Self.addrKey(old) }
        lock.unlock()
        if let old { reply([0x87, 2], to: old) }
        onClientLeft?()
    }

    private func sendRaw(_ bytes: [UInt8]) {
        lock.lock(); guard var c = client else { lock.unlock(); return }; lock.unlock()
        _ = bytes.withUnsafeBytes { b in
            withUnsafePointer(to: &c) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    sendto(fd, b.baseAddress, b.count, 0, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
                }
            }
        }
    }

    private var audioSeq: UInt32 = 0
    static let audioFramesPerPacket = 240   // 5ms @ 48kHz, 960바이트

    /// 48kHz 스테레오 s16 인터리브 PCM을 5ms 단위 패킷으로 보낸다.
    func sendAudio(_ pcm: [Int16]) {
        lock.lock(); guard var c = client else { lock.unlock(); return }; lock.unlock()
        let frames = pcm.count / 2
        var off = 0
        var pkt = [UInt8](repeating: 0, count: 5 + Self.audioFramesPerPacket * 4)
        pkt[0] = 0x81
        pcm.withUnsafeBytes { src in
            while off < frames {
                let n = min(Self.audioFramesPerPacket, frames - off)
                audioSeq &+= 1
                put32(&pkt, 1, audioSeq)
                pkt.withUnsafeMutableBytes { dst in
                    _ = memcpy(dst.baseAddress! + 5, src.baseAddress! + off * 4, n * 4)
                }
                let total = 5 + n * 4
                _ = pkt.withUnsafeBytes { b in
                    withUnsafePointer(to: &c) {
                        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                            sendto(fd, b.baseAddress, total, 0, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
                        }
                    }
                }
                off += n
            }
        }
    }

    /// 인코딩된 프레임 하나를 MTU 이하 청크로 쪼개 보낸다.
    func sendFrame(_ data: Data, keyframe: Bool, width: Int, height: Int) {
        lock.lock(); guard var c = client else { lock.unlock(); return }; lock.unlock()
        frameId &+= 1
        let fid = frameId
        let count = (data.count + Self.maxPayload - 1) / Self.maxPayload
        guard count > 0, count < 65535 else { return }

        var pkt = [UInt8](repeating: 0, count: 14 + Self.maxPayload)
        pkt[0] = 0x80
        put32(&pkt, 1, fid)
        put16(&pkt, 7, UInt16(count))
        pkt[9] = keyframe ? 1 : 0
        put16(&pkt, 10, UInt16(width))
        put16(&pkt, 12, UInt16(height))

        data.withUnsafeBytes { src in
            for i in 0..<count {
                let off = i * Self.maxPayload
                let len = min(Self.maxPayload, data.count - off)
                put16(&pkt, 5, UInt16(i))
                pkt.withUnsafeMutableBytes { dst in
                    memcpy(dst.baseAddress! + 14, src.baseAddress! + off, len)
                }
                let total = 14 + len
                _ = pkt.withUnsafeBytes { b in
                    withUnsafePointer(to: &c) {
                        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                            sendto(fd, b.baseAddress, total, 0, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
                        }
                    }
                }
            }
        }
    }
}

@inline(__always) func put16(_ b: inout [UInt8], _ o: Int, _ v: UInt16) {
    b[o] = UInt8(v & 0xff); b[o + 1] = UInt8(v >> 8)
}
@inline(__always) func put32(_ b: inout [UInt8], _ o: Int, _ v: UInt32) {
    for i in 0..<4 { b[o + i] = UInt8((v >> (8 * UInt32(i))) & 0xff) }
}
@inline(__always) func get16(_ b: UnsafeRawBufferPointer, _ o: Int) -> UInt16 {
    UInt16(b[o]) | (UInt16(b[o + 1]) << 8)
}
@inline(__always) func get32(_ b: UnsafeRawBufferPointer, _ o: Int) -> UInt32 {
    UInt32(b[o]) | (UInt32(b[o + 1]) << 8) | (UInt32(b[o + 2]) << 16) | (UInt32(b[o + 3]) << 24)
}
