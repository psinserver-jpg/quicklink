import Foundation
import ScreenCaptureKit
import CoreMedia
import CoreVideo
import IOKit.pwr_mgt

func log(_ s: String) {
    let f = DateFormatter(); f.dateFormat = "HH:mm:ss"
    FileHandle.standardError.write("[\(f.string(from: Date()))] \(s)\n".data(using: .utf8)!)
}

// MARK: - 옵션

struct Options {
    var port: UInt16 = 47800
    var fps = 60
    var bitrate = 40
    var width = 0            // 0 = 디스플레이의 논리 해상도
    var display = 0
    var testPattern = false
    var swapCtrlCmd = false
    var audio = true
}

func usage() -> Never {
    print("""
    QuickLinkHost — 저지연 macOS 화면 공유 호스트

    사용법: QuickLinkHost [옵션]
      --port N           UDP 포트 (기본 47800)
      --fps N            최대 프레임레이트 (기본 60, 최대 120)
      --bitrate N        비트레이트 Mbps (기본 40)
      --width N          송출 가로 해상도 (기본: 디스플레이 논리 해상도)
      --display N        캡처할 디스플레이 번호 (기본 0)
      --swap-ctrl-cmd    Windows Ctrl ↔ Mac Command 교체 (Ctrl+C가 복사로 동작)
      --no-audio         소리 전송 끄기
      --test-pattern     화면 대신 테스트 패턴 + 440Hz 테스트 음 송출 (권한 없이 연결 점검용)
    """)
    exit(0)
}

var opt = Options()
var args = Array(CommandLine.arguments.dropFirst())
while !args.isEmpty {
    let a = args.removeFirst()
    func next() -> String { guard !args.isEmpty else { usage() }; return args.removeFirst() }
    switch a {
    case "--port": opt.port = UInt16(next()) ?? 47800
    case "--fps": opt.fps = max(1, min(120, Int(next()) ?? 60))
    case "--bitrate": opt.bitrate = max(1, Int(next()) ?? 40)
    case "--width": opt.width = Int(next()) ?? 0
    case "--display": opt.display = Int(next()) ?? 0
    case "--swap-ctrl-cmd": opt.swapCtrlCmd = true
    case "--test-pattern": opt.testPattern = true
    case "--no-audio": opt.audio = false
    default: usage()
    }
}

// MARK: - 캡처

final class Capturer: NSObject, SCStreamOutput, SCStreamDelegate {
    let encoder: H264Encoder
    let server: UDPServer
    var stream: SCStream?

    init(encoder: H264Encoder, server: UDPServer) {
        self.encoder = encoder
        self.server = server
    }

    func start(display: SCDisplay, width: Int, height: Int, fps: Int, audio: Bool) throws {
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let cfg = SCStreamConfiguration()
        cfg.width = width
        cfg.height = height
        cfg.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
        cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange   // 인코더가 바로 먹는 NV12
        cfg.queueDepth = 3
        cfg.showsCursor = true
        cfg.capturesAudio = audio
        cfg.sampleRate = 48000
        cfg.channelCount = 2
        cfg.excludesCurrentProcessAudio = true
        let s = SCStream(filter: filter, configuration: cfg, delegate: self)
        try s.addStreamOutput(self, type: .screen,
                              sampleHandlerQueue: DispatchQueue(label: "capture", qos: .userInteractive))
        if audio {
            try s.addStreamOutput(self, type: .audio,
                                  sampleHandlerQueue: DispatchQueue(label: "audio", qos: .userInteractive))
        }
        stream = s
        let sem = DispatchSemaphore(value: 0)
        var err: Error?
        s.startCapture { e in err = e; sem.signal() }
        sem.wait()
        if let err { throw err }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard server.hasClient else { return }
        if type == .audio {
            if let pcm = AudioConvert.pcm16(from: sb) { server.sendAudio(pcm) }
            return
        }
        guard type == .screen else { return }
        guard let atts = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let raw = atts.first?[.status] as? Int, SCFrameStatus(rawValue: raw) == .complete,
              let pb = CMSampleBufferGetImageBuffer(sb) else { return }
        encoder.encode(pb, pts: CMSampleBufferGetPresentationTimeStamp(sb))
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        log("캡처 중단: \(error.localizedDescription)")
        exit(1)
    }
}

/// 화면 녹화 권한 없이 파이프라인을 점검하기 위한 움직이는 테스트 패턴
final class TestPattern {
    let encoder: H264Encoder
    let server: UDPServer
    let timer: DispatchSourceTimer
    var n = 0
    var pool: CVPixelBufferPool?

    init(encoder: H264Encoder, server: UDPServer, width: Int, height: Int, fps: Int) {
        self.encoder = encoder
        self.server = server
        let attrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferWidthKey: width, kCVPixelBufferHeightKey: height,
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
        ]
        CVPixelBufferPoolCreate(nil, nil, attrs as CFDictionary, &pool)
        timer = DispatchSource.makeTimerSource(queue: DispatchQueue(label: "pattern", qos: .userInteractive))
        timer.schedule(deadline: .now(), repeating: 1.0 / Double(fps), leeway: .milliseconds(1))
        timer.setEventHandler { [weak self] in self?.tick(fps: fps) }
        timer.resume()
    }

    func tick(fps: Int) {
        guard server.hasClient, let pool else { return }
        var pbOut: CVPixelBuffer?
        CVPixelBufferPoolCreatePixelBuffer(nil, pool, &pbOut)
        guard let pb = pbOut else { return }
        n += 1
        CVPixelBufferLockBaseAddress(pb, [])
        let w = CVPixelBufferGetWidthOfPlane(pb, 0), h = CVPixelBufferGetHeightOfPlane(pb, 0)
        let ys = CVPixelBufferGetBytesPerRowOfPlane(pb, 0)
        let y = CVPixelBufferGetBaseAddressOfPlane(pb, 0)!.assumingMemoryBound(to: UInt8.self)
        let bar = (n * 8) % w
        for r in 0..<h {
            let row = y + r * ys
            for c in 0..<w {
                row[c] = (c >= bar && c < bar + 40) ? 235 : UInt8(16 + ((c + r) & 0x7f))
            }
        }
        let uvs = CVPixelBufferGetBytesPerRowOfPlane(pb, 1)
        let uv = CVPixelBufferGetBaseAddressOfPlane(pb, 1)!.assumingMemoryBound(to: UInt8.self)
        memset(uv, 128, uvs * CVPixelBufferGetHeightOfPlane(pb, 1))
        CVPixelBufferUnlockBaseAddress(pb, [])
        encoder.encode(pb, pts: CMTime(value: CMTimeValue(n), timescale: CMTimeScale(fps)))
    }
}

/// 테스트용 440Hz 음 (10ms마다 480프레임)
final class TestTone {
    let server: UDPServer
    let timer = DispatchSource.makeTimerSource(queue: DispatchQueue(label: "tone", qos: .userInteractive))
    var phase = 0.0

    init(server: UDPServer) {
        self.server = server
        timer.schedule(deadline: .now(), repeating: 0.010, leeway: .microseconds(500))
        timer.setEventHandler { [weak self] in self?.tick() }
        timer.resume()
    }

    func tick() {
        guard server.hasClient else { return }
        var pcm = [Int16](repeating: 0, count: 480 * 2)
        for i in 0..<480 {
            let v = Int16(sin(phase) * 6000)
            pcm[i * 2] = v; pcm[i * 2 + 1] = v
            phase += 2 * .pi * 440 / 48000
        }
        phase = phase.truncatingRemainder(dividingBy: 2 * .pi)
        server.sendAudio(pcm)
    }
}

// MARK: - 시작

let server: UDPServer
do { server = try UDPServer(port: opt.port) } catch {
    log("포트 \(opt.port)을 열 수 없습니다: \(error)"); exit(1)
}

var width = 1280, height = 720
var displayID: CGDirectDisplayID = CGMainDisplayID()
var scDisplay: SCDisplay?

if !opt.testPattern {
    let sem = DispatchSemaphore(value: 0)
    var content: SCShareableContent?
    var cErr: Error?
    SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { c, e in
        content = c; cErr = e; sem.signal()
    }
    sem.wait()
    guard let content, !content.displays.isEmpty else {
        log("화면 목록을 가져오지 못했습니다: \(cErr?.localizedDescription ?? "알 수 없음")")
        log("시스템 설정 → 개인정보 보호 및 보안 → 화면 및 시스템 오디오 녹화에서 이 터미널 앱을 허용한 뒤 다시 실행하세요.")
        exit(1)
    }
    for (i, d) in content.displays.enumerated() { log("디스플레이 \(i): \(d.width)x\(d.height) (id \(d.displayID))") }
    let d = content.displays[min(opt.display, content.displays.count - 1)]
    scDisplay = d
    displayID = d.displayID
    let aspect = Double(d.height) / Double(d.width)
    width = opt.width > 0 ? opt.width : d.width
    height = Int((Double(width) * aspect).rounded())
} else if opt.width > 0 {
    width = opt.width
    height = width * 9 / 16
}
width &= ~1; height &= ~1

let encoder: H264Encoder
do { encoder = try H264Encoder(width: width, height: height, fps: opt.fps, bitrateMbps: opt.bitrate) } catch {
    log("하드웨어 인코더를 만들 수 없습니다: \(error)"); exit(1)
}

// 통계
var statBytes = 0, statFrames = 0
let statLock = NSLock()

encoder.onEncoded = { data, key in
    server.sendFrame(data, keyframe: key, width: width, height: height)
    statLock.lock(); statBytes += data.count; statFrames += 1; statLock.unlock()
}

let injector = InputInjector(displayID: displayID, swapCtrlCmd: opt.swapCtrlCmd)
let inputQueue = DispatchQueue(label: "input", qos: .userInteractive)
server.onPacket = { type, payload in
    if type == 0x02 { encoder.requestKeyframe(); return }
    if type == 0x01, payload.count >= 4 {
        let kbps = Int(get32(payload, 0))
        if kbps > 0 { encoder.setBitrate(mbps: max(1, kbps / 1000)) }
        return
    }
    if type >= 0x10 {
        let copy = [UInt8](payload)
        inputQueue.async { copy.withUnsafeBytes { injector.handle(type: type, $0) } }
    }
}

// 디스플레이 잠자기 방지 (연결 중일 때만)
var sleepAssertion: IOPMAssertionID = 0
func setPreventSleep(_ on: Bool) {
    if on && sleepAssertion == 0 {
        IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleDisplaySleep as CFString,
                                    IOPMAssertionLevel(kIOPMAssertionLevelOn),
                                    "QuickLink streaming" as CFString, &sleepAssertion)
    } else if !on && sleepAssertion != 0 {
        IOPMAssertionRelease(sleepAssertion); sleepAssertion = 0
    }
}

server.onClientConnected = { addr in
    log("클라이언트 연결: \(addr)")
    encoder.requestKeyframe()
    DispatchQueue.main.async { setPreventSleep(true) }
}
server.startReceiving()

var capturer: Capturer?
var pattern: TestPattern?
var tone: TestTone?
if let d = scDisplay {
    if !InputInjector.isTrusted {
        log("⚠️  손쉬운 사용 권한이 없어 마우스/키보드 입력이 동작하지 않습니다.")
        log("   시스템 설정 → 개인정보 보호 및 보안 → 손쉬운 사용에서 이 터미널 앱을 허용한 뒤 다시 실행하세요.")
    }
    let c = Capturer(encoder: encoder, server: server)
    do { try c.start(display: d, width: width, height: height, fps: opt.fps, audio: opt.audio) } catch {
        log("화면 캡처 시작 실패: \(error.localizedDescription)")
        log("시스템 설정 → 개인정보 보호 및 보안 → 화면 및 시스템 오디오 녹화에서 이 터미널 앱을 허용하세요.")
        exit(1)
    }
    capturer = c
} else {
    pattern = TestPattern(encoder: encoder, server: server, width: width, height: height, fps: opt.fps)
    if opt.audio { tone = TestTone(server: server) }
}

// 내 IP 표시
func localIPs() -> [String] {
    var res: [String] = []
    var ifa: UnsafeMutablePointer<ifaddrs>?
    guard getifaddrs(&ifa) == 0 else { return res }
    var p = ifa
    while let cur = p {
        let a = cur.pointee
        if a.ifa_addr.pointee.sa_family == UInt8(AF_INET), (a.ifa_flags & UInt32(IFF_LOOPBACK)) == 0 {
            var host = [CChar](repeating: 0, count: Int(NI_MAXHOST))
            getnameinfo(a.ifa_addr, socklen_t(a.ifa_addr.pointee.sa_len), &host, socklen_t(host.count), nil, 0, NI_NUMERICHOST)
            res.append("\(String(cString: host)) (\(String(cString: a.ifa_name)))")
        }
        p = a.ifa_next
    }
    freeifaddrs(ifa)
    return res
}

log("QuickLink 호스트 시작: \(width)x\(height) @ \(opt.fps)fps, \(opt.bitrate) Mbps, UDP \(opt.port), 소리 \(opt.audio ? "켜짐" : "꺼짐")\(opt.testPattern ? " [테스트 패턴]" : "")")
for ip in localIPs() { log("  Windows에서 접속할 주소: \(ip)") }
log("클라이언트 연결을 기다리는 중…")

var wasConnected = false
let statTimer = DispatchSource.makeTimerSource(queue: .main)
statTimer.schedule(deadline: .now() + 2, repeating: 2)
statTimer.setEventHandler {
    let connected = server.hasClient
    if wasConnected && !connected {
        log("클라이언트 연결 끊김")
        setPreventSleep(false)
        inputQueue.async { injector.releaseAll() }
    }
    wasConnected = connected
    statLock.lock(); let b = statBytes, f = statFrames; statBytes = 0; statFrames = 0; statLock.unlock()
    if connected { log(String(format: "송출 %.0f fps, %.1f Mbps", Double(f) / 2, Double(b) * 8 / 2 / 1e6)) }
}
statTimer.resume()

signal(SIGINT) { _ in exit(0) }
dispatchMain()
