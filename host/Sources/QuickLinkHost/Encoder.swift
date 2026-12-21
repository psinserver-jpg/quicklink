import Foundation
import VideoToolbox
import CoreMedia

/// VideoToolbox 하드웨어 H.264 인코더 (저지연 레이트 컨트롤, B프레임 없음).
final class H264Encoder {
    private var session: VTCompressionSession?
    let width: Int
    let height: Int
    private let lock = NSLock()
    private var forceIDR = true
    private var lastPixelBuffer: CVPixelBuffer?
    private var lastPTS = CMTime.zero

    /// (Annex‑B 데이터, keyframe 여부, 캡처 시각)
    var onEncoded: ((Data, Bool) -> Void)?

    init(width: Int, height: Int, fps: Int, bitrateMbps: Int) throws {
        self.width = width
        self.height = height

        let spec: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true,
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true,
        ]
        var s: VTCompressionSession?
        let st = VTCompressionSessionCreate(
            allocator: nil, width: Int32(width), height: Int32(height),
            codecType: kCMVideoCodecType_H264, encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: nil, compressedDataAllocator: nil,
            outputCallback: nil, refcon: nil, compressionSessionOut: &s)
        guard st == noErr, let s else { throw NSError(domain: "VTCompressionSessionCreate", code: Int(st)) }
        session = s

        func set(_ k: CFString, _ v: Any) {
            let r = VTSessionSetProperty(s, key: k, value: v as CFTypeRef)
            if r != noErr { log("경고: 인코더 속성 \(k) 설정 실패 (\(r))") }
        }
        set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue!)
        set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse!)
        set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedHigh_AutoLevel)
        set(kVTCompressionPropertyKey_AverageBitRate, bitrateMbps * 1_000_000)
        set(kVTCompressionPropertyKey_ExpectedFrameRate, fps)
        // 키프레임은 손실 시에만 요청으로 보낸다 (주기적 키프레임은 순간 지연을 만든다)
        set(kVTCompressionPropertyKey_MaxKeyFrameInterval, fps * 60)
        set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, 60)
        VTCompressionSessionPrepareToEncodeFrames(s)
    }

    deinit { if let s = session { VTCompressionSessionInvalidate(s) } }

    func setBitrate(mbps: Int) {
        guard let s = session else { return }
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_AverageBitRate, value: (mbps * 1_000_000) as CFTypeRef)
    }

    func requestKeyframe() {
        lock.lock(); forceIDR = true; let pb = lastPixelBuffer; let pts = lastPTS; lock.unlock()
        // 화면이 멈춰 있으면 새 프레임이 안 오므로 마지막 프레임으로 즉시 키프레임을 만든다
        if let pb { encode(pb, pts: CMTimeAdd(pts, CMTime(value: 1, timescale: 1000))) }
    }

    func encode(_ pb: CVPixelBuffer, pts: CMTime) {
        guard let s = session else { return }
        lock.lock()
        let idr = forceIDR
        forceIDR = false
        lastPixelBuffer = pb
        lastPTS = pts
        lock.unlock()

        let props: CFDictionary? = idr ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        VTCompressionSessionEncodeFrame(s, imageBuffer: pb, presentationTimeStamp: pts,
                                        duration: .invalid, frameProperties: props,
                                        infoFlagsOut: nil) { [weak self] status, _, sb in
            guard status == noErr, let sb, let self else { return }
            self.handle(sb)
        }
    }

    private static let startCode: [UInt8] = [0, 0, 0, 1]

    private func handle(_ sb: CMSampleBuffer) {
        guard let bb = CMSampleBufferGetDataBuffer(sb) else { return }
        var keyframe = true
        if let atts = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[CFString: Any]],
           let notSync = atts.first?[kCMSampleAttachmentKey_NotSync] as? Bool {
            keyframe = !notSync
        }

        var out = Data()
        out.reserveCapacity(CMBlockBufferGetDataLength(bb) + 128)

        if keyframe, let fd = CMSampleBufferGetFormatDescription(sb) {
            var count = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fd, parameterSetIndex: 0, parameterSetPointerOut: nil,
                                                               parameterSetSizeOut: nil, parameterSetCountOut: &count,
                                                               nalUnitHeaderLengthOut: nil)
            for i in 0..<count {
                var p: UnsafePointer<UInt8>?
                var size = 0
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fd, parameterSetIndex: i, parameterSetPointerOut: &p,
                                                                   parameterSetSizeOut: &size, parameterSetCountOut: nil,
                                                                   nalUnitHeaderLengthOut: nil)
                if let p {
                    out.append(contentsOf: Self.startCode)
                    out.append(p, count: size)
                }
            }
        }

        // AVCC(4바이트 길이 접두) → Annex‑B(시작 코드)
        let total = CMBlockBufferGetDataLength(bb)
        var avcc = Data(count: total)
        avcc.withUnsafeMutableBytes { CMBlockBufferCopyDataBytes(bb, atOffset: 0, dataLength: total, destination: $0.baseAddress!) }
        avcc.withUnsafeBytes { (b: UnsafeRawBufferPointer) in
            var off = 0
            while off + 4 <= total {
                let len = Int(b[off]) << 24 | Int(b[off + 1]) << 16 | Int(b[off + 2]) << 8 | Int(b[off + 3])
                off += 4
                guard off + len <= total else { break }
                out.append(contentsOf: Self.startCode)
                out.append(b.baseAddress!.advanced(by: off).assumingMemoryBound(to: UInt8.self), count: len)
                off += len
            }
        }
        onEncoded?(out, keyframe)
    }
}
