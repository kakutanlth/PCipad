import CoreMedia
import Foundation
import ReplayKit

/// The broadcast upload extension. iPadOS starts it when you choose
/// "USB Mirror" in the broadcast picker, then hands it every screen frame and
/// audio buffer.
///
/// Step 1 sends only metadata about each sample (size, format, timestamps) so
/// the PC can measure frame rate, audio format and timing. Step 2 replaces
/// the video metadata with hardware-encoded H.264.
final class SampleHandler: RPBroadcastSampleHandler {
    private let server = StreamServer(port: Wire.port)

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        let hello = Self.makeHello()
        server.onConnect = { return [hello] }
        server.start()
    }

    override func broadcastPaused() {
        server.send(Self.event("paused"), droppable: false)
    }

    override func broadcastResumed() {
        server.send(Self.event("resumed"), droppable: false)
    }

    override func broadcastFinished() {
        server.send(Self.event("finished"), droppable: false)
        server.stop()
    }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with sampleBufferType: RPSampleBufferType) {
        switch sampleBufferType {
        case .video:
            sendVideoMeta(sampleBuffer)
        case .audioApp:
            sendAudioMeta(sampleBuffer, source: 0)
        case .audioMic:
            sendAudioMeta(sampleBuffer, source: 1)
        @unknown default:
            break
        }
    }

    private func sendVideoMeta(_ sampleBuffer: CMSampleBuffer) {
        guard let image = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let orientation = (CMGetAttachment(
            sampleBuffer,
            key: RPVideoSampleOrientationKey as CFString,
            attachmentModeOut: nil
        ) as? NSNumber)?.uint32Value ?? 0

        var w = MessageWriter(.videoMeta)
        w.u64(Clock.nanos(CMSampleBufferGetPresentationTimeStamp(sampleBuffer)))
        w.u64(Clock.nowNanos())
        w.u32(UInt32(CVPixelBufferGetWidth(image)))
        w.u32(UInt32(CVPixelBufferGetHeight(image)))
        w.u32(CVPixelBufferGetPixelFormatType(image))
        w.u32(orientation)
        server.send(w.encoded(), droppable: true)
    }

    private func sendAudioMeta(_ sampleBuffer: CMSampleBuffer, source: UInt8) {
        guard let format = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee
        else { return }

        var w = MessageWriter(.audioMeta)
        w.u64(Clock.nanos(CMSampleBufferGetPresentationTimeStamp(sampleBuffer)))
        w.u64(Clock.nowNanos())
        w.u8(source)
        w.f64(asbd.mSampleRate)
        w.u32(asbd.mFormatID)
        w.u32(asbd.mFormatFlags)
        w.u32(asbd.mChannelsPerFrame)
        w.u32(asbd.mBitsPerChannel)
        w.u32(UInt32(CMSampleBufferGetNumSamples(sampleBuffer)))
        server.send(w.encoded(), droppable: true)
    }

    private static func makeHello() -> Data {
        let info: [String: Any] = [
            "proto": Wire.version,
            "model": DeviceInfo.model,
            "os": ProcessInfo.processInfo.operatingSystemVersionString,
            "app": Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "?",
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
