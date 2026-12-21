import Foundation
import ScreenCaptureKit
import CoreMedia
import CoreVideo
import IOKit.pwr_mgt
import AppKit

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
    var pin: String?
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
      --pin NNNNNN       이번 실행에만 쓸 PIN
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
    case "--pin": opt.pin = next()
    case let x where x.hasPrefix("-psn"): break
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

    func stop() {
        stream?.stopCapture { _ in }
        stream = nil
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
        self.stream = nil
        server.disconnect()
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

    deinit { timer.cancel() }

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

    deinit { timer.cancel() }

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

// MARK: - 세션 (연결돼 있는 동안만 캡처·인코딩)

struct HostError: LocalizedError { let errorDescription: String?; init(_ s: String) { errorDescription = s } }

final class Session {
    let encoder: H264Encoder
    let injector: InputInjector
    private var capturer: Capturer?
    private var pattern: TestPattern?
    private var tone: TestTone?

    init(server: UDPServer, opt: Options) throws {
        var width = opt.width > 0 ? opt.width : 1280
        var height = width * 9 / 16
        var displayID = CGMainDisplayID()
        var display: SCDisplay?
        if !opt.testPattern {
            let sem = DispatchSemaphore(value: 0)
            var content: SCShareableContent?
            var err: Error?
            SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { c, e in
                content = c; err = e; sem.signal()
            }
            sem.wait()
            guard let content, !content.displays.isEmpty else {
                throw HostError("화면을 가져오지 못했습니다: \(err?.localizedDescription ?? "디스플레이 없음")")
            }
            // 기본은 주 디스플레이, --display를 주면 그 번호
            let d = opt.display > 0 ? content.displays[min(opt.display, content.displays.count - 1)]
                : content.displays.first { $0.displayID == displayID } ?? content.displays[0]
            display = d
            displayID = d.displayID
            width = opt.width > 0 ? opt.width : d.width
            height = Int((Double(width) * Double(d.height) / Double(d.width)).rounded())
        }
        width &= ~1; height &= ~1
        encoder = try H264Encoder(width: width, height: height, fps: opt.fps, bitrateMbps: opt.bitrate)
        injector = InputInjector(displayID: displayID, swapCtrlCmd: opt.swapCtrlCmd)
        let (w, h) = (width, height)
        encoder.onEncoded = { data, key in
            server.sendFrame(data, keyframe: key, width: w, height: h)
            statLock.lock(); statBytes += data.count; statFrames += 1; statLock.unlock()
        }
        if let display {
            let c = Capturer(encoder: encoder, server: server)
            try c.start(display: display, width: width, height: height, fps: opt.fps, audio: opt.audio)
            capturer = c
        } else {
            pattern = TestPattern(encoder: encoder, server: server, width: width, height: height, fps: opt.fps)
            if opt.audio { tone = TestTone(server: server) }
        }
        log("송출 시작: \(width)x\(height) @ \(opt.fps)fps")
    }

    func stop() { capturer?.stop() }
}

var statBytes = 0, statFrames = 0
let statLock = NSLock()

// MARK: - 호스트

final class HostController {
    let server: UDPServer
    private let control = DispatchQueue(label: "control", qos: .userInteractive)
    private let inputQueue = DispatchQueue(label: "input", qos: .userInteractive)
    private let lock = NSLock()
    private var _session: Session?
    private var session: Session? {
        get { lock.lock(); defer { lock.unlock() }; return _session }
        set { lock.lock(); _session = newValue; lock.unlock() }
    }
    private(set) var clientName: String?      // 메인 스레드 전용
    private var sleepAssertion: IOPMAssertionID = 0
    private var timer: DispatchSourceTimer?

    init(pin: String, hostId: [UInt8]) throws {
        server = try UDPServer(port: opt.port, pin: pin, hostId: hostId)
        server.onPacket = { [weak self] type, payload in
            guard let self, let s = self.session else { return }
            if type == 0x02 { s.encoder.requestKeyframe(); return }
            if type == 0x01, payload.count >= 4 {
                let kbps = Int(get32(payload, 0))
                if kbps > 0 { s.encoder.setBitrate(mbps: max(1, kbps / 1000)) }
                return
            }
            if type >= 0x10 {
                let copy = [UInt8](payload)
                self.inputQueue.async { copy.withUnsafeBytes { s.injector.handle(type: type, $0) } }
            }
        }
        server.onClientConnected = { [weak self] name in
            log("클라이언트 연결: \(name)")
            DispatchQueue.main.async { self?.clientName = name }
            self?.session?.encoder.requestKeyframe()
            self?.control.async { self?.sync() }
        }
        server.onClientLeft = { [weak self] in self?.control.async { self?.sync() } }
    }

    func start() {
        server.startReceiving()
        let t = DispatchSource.makeTimerSource(queue: control)
        t.schedule(deadline: .now() + 2, repeating: 2)
        t.setEventHandler { [weak self] in self?.sync(); self?.logStats() }
        t.resume()
        timer = t
    }

    /// 연결 여부에 맞춰 세션을 켜고 끈다 (control 큐)
    private func sync() {
        if server.hasClient {
            if session != nil { return }
            do {
                session = try Session(server: server, opt: opt)
                if sleepAssertion == 0 {
                    IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleDisplaySleep as CFString,
                                                IOPMAssertionLevel(kIOPMAssertionLevelOn),
                                                "QuickLink streaming" as CFString, &sleepAssertion)
                }
            } catch { log("송출을 시작하지 못했습니다: \(error.localizedDescription)") }
        } else if let s = session {
            log("클라이언트 연결 끊김")
            session = nil
            s.stop()
            inputQueue.async { s.injector.releaseAll() }
            if sleepAssertion != 0 { IOPMAssertionRelease(sleepAssertion); sleepAssertion = 0 }
            DispatchQueue.main.async { self.clientName = nil }
        }
    }

    private func logStats() {
        statLock.lock(); let b = statBytes, f = statFrames; statBytes = 0; statFrames = 0; statLock.unlock()
        if session != nil { log(String(format: "송출 %.0f fps, %.1f Mbps", Double(f) / 2, Double(b) * 8 / 2 / 1e6)) }
    }

    func setSwap(_ on: Bool) { inputQueue.async { self.session?.injector.swapCtrlCmd = on } }
}

// MARK: - 시작

setvbuf(stdout, nil, _IOLBF, 0)
var config = Config.load()
if opt.swapCtrlCmd { config.swapCtrlCmd = true }
opt.swapCtrlCmd = config.swapCtrlCmd
let activePIN = opt.pin ?? config.pin
let host: HostController
do { host = try HostController(pin: activePIN, hostId: config.hostId) } catch {
    log("포트 \(opt.port)을 열 수 없습니다: \(error)")
    if Bundle.main.bundleIdentifier != nil {
        let a = NSAlert()
        a.messageText = "QuickLink를 시작할 수 없습니다"
        a.informativeText = "이미 실행 중인지 메뉴 막대를 확인하세요. (UDP \(opt.port) 포트 사용 중)"
        a.runModal()
    }
    exit(1)
}
signal(SIGINT) { _ in exit(0) }

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let menuApp = MenuApp(host: host, pin: activePIN)
app.delegate = menuApp
app.run()
