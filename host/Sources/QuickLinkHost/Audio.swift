import Foundation
import CoreMedia
import CoreAudio

/// ScreenCaptureKit 오디오 샘플(float32, 보통 비인터리브) → 48kHz 스테레오 s16 인터리브
enum AudioConvert {
    private static var warnedRate = false

    static func pcm16(from sb: CMSampleBuffer) -> [Int16]? {
        guard let fd = CMSampleBufferGetFormatDescription(sb),
              let asbdP = CMAudioFormatDescriptionGetStreamBasicDescription(fd) else { return nil }
        let asbd = asbdP.pointee
        guard asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0, asbd.mBitsPerChannel == 32 else { return nil }
        if asbd.mSampleRate != 48000 && !warnedRate {
            warnedRate = true
            log("경고: 오디오 샘플레이트가 \(Int(asbd.mSampleRate))Hz 입니다 (48000 기대)")
        }
        let frames = CMSampleBufferGetNumSamples(sb)
        guard frames > 0 else { return nil }

        var needed = 0
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sb, bufferListSizeNeededOut: &needed, bufferListOut: nil, bufferListSize: 0,
            blockBufferAllocator: nil, blockBufferMemoryAllocator: nil, flags: 0, blockBufferOut: nil)
        guard needed > 0 else { return nil }
        let raw = UnsafeMutableRawPointer.allocate(byteCount: needed, alignment: 16)
        defer { raw.deallocate() }
        let ablPtr = raw.bindMemory(to: AudioBufferList.self, capacity: 1)
        var block: CMBlockBuffer?
        let st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sb, bufferListSizeNeededOut: nil, bufferListOut: ablPtr, bufferListSize: needed,
            blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, blockBufferOut: &block)
        guard st == noErr else { return nil }
        let abl = UnsafeMutableAudioBufferListPointer(ablPtr)

        let ch = Int(asbd.mChannelsPerFrame)
        let nonInterleaved = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0
        var out = [Int16](repeating: 0, count: frames * 2)
        for c in 0..<2 {
            let src = min(c, ch - 1)
            if nonInterleaved {
                guard src < abl.count, let p = abl[src].mData?.assumingMemoryBound(to: Float.self) else { continue }
                for f in 0..<frames { out[f * 2 + c] = toS16(p[f]) }
            } else {
                guard let p = abl[0].mData?.assumingMemoryBound(to: Float.self) else { continue }
                for f in 0..<frames { out[f * 2 + c] = toS16(p[f * ch + src]) }
            }
        }
        return out
    }

    @inline(__always) static func toS16(_ v: Float) -> Int16 {
        Int16(max(-1, min(1, v)) * 32767)
    }
}
