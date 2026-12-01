import AudioToolbox
import CoreMedia
import Foundation
import ReplayKit

/// The broadcast extension. iPadOS starts it when you choose "USB Mirror" in
/// the broadcast picker, then hands it every screen frame and audio buffer.
///
/// Video is hardware-encoded to H.264 and sent as VIDEO_FRAME. The game's
/// audio is sent uncompressed as AUDIO_PCM; the iPad keeps playing it too.
final class SampleHandler: RPBroadcastSampleHandler {
    private let server = StreamServer(port: Wire.port)
    private let encoder = VideoEncoder()

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        let hello = Self.makeHello()
        let server = self.server
        let encoder = self.encoder

        server.onConnect = { return [hello] }
        server.onKeyframeNeeded = { [weak encoder] in encoder?.requestKeyframe() }
        server.appendEncoderStats = { [weak encoder] writer in
            let stats = encoder?.takeStats() ?? (skipped: 0, encodeAvgMicros: 0, lowLatency: false)
            writer.u32(stats.skipped)
            writer.u32(stats.encodeAvgMicros)
            writer.u8(stats.lowLatency ? 1 : 0)
        }
        encoder.onSessionCreated = { [weak server] description in
            server?.send(Self.event(description), droppable: false)
        }
        encoder.onFrame = { [weak server] frame in
            server?.sendVideo(Self.videoFrameMessage(frame), isKeyframe: frame.isKeyframe)
        }
        server.start()
    }

    override func broadcastPaused() {
        server.send(Self.event("paused"), droppable: false)
    }

    override func broadcastResumed() {
        encoder.requestKeyframe()
        server.send(Self.event("resumed"), droppable: false)
    }

    override func broadcastFinished() {
        server.send(Self.event("finished"), droppable: false)
        encoder.invalidate()
        server.stop()
    }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with sampleBufferType: RPSampleBufferType) {
        switch sampleBufferType {
        case .video:
            // Don't spend battery or heat encoding when no PC is listening.
            guard server.isClientConnected else { return }
            encoder.encode(sampleBuffer, orientation: Self.orientation(of: sampleBuffer), captureNanos: Clock.nowNanos())
        case .audioApp:
            guard server.isClientConnected else { return }
            sendAudio(sampleBuffer, source: 0)
        case .audioMic:
            break // The picker's microphone button is hidden; nothing to send.
        @unknown default:
            break
        }
    }

    private static func orientation(of sampleBuffer: CMSampleBuffer) -> UInt32 {
        (CMGetAttachment(sampleBuffer, key: RPVideoSampleOrientationKey as CFString, attachmentModeOut: nil)
            as? NSNumber)?.uint32Value ?? 0
    }

    /// VIDEO_FRAME: u64 capture_ns, u64 sent_ns, u32 width, u32 height,
    /// u32 orientation, u32 encode_us, u8 codec, u8 flags (bit 0 = keyframe),
    /// then the Annex B data.
    private static func videoFrameMessage(_ frame: VideoEncoder.Frame) -> Data {
        var w = MessageWriter(.videoFrame, capacity: frame.annexB.count + 34)
        w.u64(frame.captureNanos)
        w.u64(Clock.nowNanos())
        w.u32(UInt32(frame.width))
        w.u32(UInt32(frame.height))
        w.u32(frame.orientation)
        w.u32(frame.encodeMicros)
        w.u8(VideoCodec.h264AnnexB.rawValue)
        w.u8(frame.isKeyframe ? 1 : 0)
        w.bytes(frame.annexB)
        return w.encoded()
    }

    /// AUDIO_PCM: u64 pts_ns, u64 capture_ns, u8 source, u8 channels,
    /// u8 bits_per_channel, u8 reserved, u32 sample_rate, u32 format_flags,
    /// u32 frames, then the samples exactly as ReplayKit delivered them
    /// (the PC converts; about 1.4 Mbit/s for 44.1 kHz 16-bit stereo).
    private func sendAudio(_ sampleBuffer: CMSampleBuffer, source: UInt8) {
        let captureNanos = Clock.nowNanos()
        guard let format = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee,
              asbd.mFormatID == kAudioFormatLinearPCM,
              let block = CMSampleBufferGetDataBuffer(sampleBuffer)
        else { return }
        let length = CMBlockBufferGetDataLength(block)
        guard length > 0 else { return }

        var samples = Data(count: length)
        let copied = samples.withUnsafeMutableBytes { raw in
            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: raw.baseAddress!)
        }
        guard copied == kCMBlockBufferNoErr else { return }

        var w = MessageWriter(.audioPCM, capacity: length + 32)
        w.u64(Clock.nanos(CMSampleBufferGetPresentationTimeStamp(sampleBuffer)))
        w.u64(captureNanos)
        w.u8(source)
        w.u8(UInt8(clamping: asbd.mChannelsPerFrame))
        w.u8(UInt8(clamping: asbd.mBitsPerChannel))
        w.u8(0)
        w.u32(UInt32(asbd.mSampleRate))
        w.u32(asbd.mFormatFlags)
        w.u32(UInt32(CMSampleBufferGetNumSamples(sampleBuffer)))
        w.bytes(samples)
        server.send(w.encoded(), droppable: true)
    }

    private static func makeHello() -> Data {
        let info: [String: Any] = [
            "proto": Wire.version,
            "model": DeviceInfo.model,
            "os": ProcessInfo.processInfo.operatingSystemVersionString,
            "app": Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "?",
            "video": "h264",
            "audio": "pcm",
        ]
        var w = MessageWriter(.hello)
        w.bytes((try? JSONSerialization.data(withJSONObject: info, options: [.sortedKeys])) ?? Data("{}".utf8))
        return w.encoded()
    }

    private static func event(_ text: String) -> Data {
        var w = MessageWriter(.event)
        w.text(text)
        return w.encoded()
    }
}
