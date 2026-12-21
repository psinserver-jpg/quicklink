import Foundation
import Darwin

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

    init(port: UInt16) throws {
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
        return client != nil && Date().timeIntervalSince1970 - lastHello < 3.0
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

            if type == 0x01 { // HELLO
                lock.lock()
                let isNew = client == nil
                    || client!.sin_addr.s_addr != from.sin_addr.s_addr
                    || client!.sin_port != from.sin_port
                    || Date().timeIntervalSince1970 - lastHello > 3.0
                client = from
                lastHello = Date().timeIntervalSince1970
                lock.unlock()
                if isNew {
                    var ip = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
                    var a = from.sin_addr
                    inet_ntop(AF_INET, &a, &ip, socklen_t(INET_ADDRSTRLEN))
                    onClientConnected?("\(String(cString: ip)):\(UInt16(bigEndian: from.sin_port))")
                }
            } else {
                // 연결된 클라이언트에서 온 패킷만 받는다
                lock.lock()
                let ok = client != nil && client!.sin_addr.s_addr == from.sin_addr.s_addr
                    && client!.sin_port == from.sin_port
                lock.unlock()
                if !ok { continue }
            }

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
