import CoreMedia
import Foundation
import VideoToolbox

/// Hardware H.264 encoder tuned for low latency.
///
/// - Real-time mode, no B-frames (no reordering delay), and Apple's
///   low-latency rate control when the device accepts it.
/// - At most `maxFramesInFlight` frames inside the encoder, both to bound
///   delay and to stay far below the extension's 50 MB memory limit.
/// - Output is an Annex B byte stream, with SPS/PPS in front of every
///   keyframe, so the PC decoder can start from any keyframe.
final class VideoEncoder {
    struct Frame {
        let annexB: Data
        let isKeyframe: Bool
        let captureNanos: UInt64
        let encodeMicros: UInt32
        let width: Int32
        let height: Int32
        let orientation: UInt32
    }

    /// Called on a VideoToolbox thread for each encoded frame.
    var onFrame: ((Frame) -> Void)?
    /// Called (on the encoding thread) with a one-line description whenever a
    /// session is created, so the PC can show which settings took effect.
    var onSessionCreated: ((String) -> Void)?

    let bitrate: Int
    let maxFramesInFlight = 3

    private let lock = NSLock()
    private var session: VTCompressionSession?
    private var width: Int32 = 0
    private var height: Int32 = 0
    private var framesInFlight = 0
    private var forceKeyframe = true
    private var consecutiveErrors = 0
    // Statistics, reset by takeStats().
    private var skippedFrames: UInt32 = 0
    private var encodeMicrosTotal: UInt64 = 0
    private var encodeCount: UInt32 = 0
    private var lowLatency = false

    init(bitrate: Int = 30_000_000) {
        self.bitrate = bitrate
    }

    deinit {
        invalidate()
    }

    func requestKeyframe() {
        lock.lock()
        forceKeyframe = true
        lock.unlock()
    }

    func invalidate() {
        lock.lock()
        invalidateLocked()
        lock.unlock()
    }

    /// (frames skipped because the encoder was busy, average encode time in
    /// microseconds, low-latency rate control active) since the last call.
    func takeStats() -> (skipped: UInt32, encodeAvgMicros: UInt32, lowLatency: Bool) {
        lock.lock()
        defer { lock.unlock() }
        let avg = encodeCount > 0 ? UInt32(clamping: encodeMicrosTotal / UInt64(encodeCount)) : 0
        let result = (skippedFrames, avg, lowLatency)
        skippedFrames = 0
        encodeMicrosTotal = 0
        encodeCount = 0
        return result
    }

    func encode(_ sampleBuffer: CMSampleBuffer, orientation: UInt32, captureNanos: UInt64) {
        guard let image = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let w = Int32(CVPixelBufferGetWidth(image))
        let h = Int32(CVPixelBufferGetHeight(image))

        lock.lock()
        if framesInFlight >= maxFramesInFlight {
            // Skipping before encoding is safe: the stream stays decodable.
            skippedFrames &+= 1
            lock.unlock()
            return
        }
        if session == nil || w != width || h != height {
            invalidateLocked()
            var description = ""
            guard let created = Self.makeSession(width: w, height: h, bitrate: bitrate, lowLatency: &lowLatency, description: &description) else {
                lock.unlock()
                return
            }
            session = created
            width = w
            height = h
            forceKeyframe = true
            onSessionCreated?(description)
        }
        guard let session = session else {
            lock.unlock()
            return
        }
        let keyframe = forceKeyframe
        forceKeyframe = false
        framesInFlight += 1
        lock.unlock()

        let properties: CFDictionary? = keyframe
            ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary
            : nil
        let submitted = Clock.nowNanos()
        let status = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: image,
            presentationTimeStamp: CMSampleBufferGetPresentationTimeStamp(sampleBuffer),
            duration: .invalid,
            frameProperties: properties,
            infoFlagsOut: nil
        ) { [weak self] status, flags, sample in
            self?.handleOutput(status: status, flags: flags, sample: sample, submitted: submitted,
                               captureNanos: captureNanos, orientation: orientation, width: w, height: h)
        }
        if status != noErr {
            lock.lock()
            framesInFlight = max(0, framesInFlight - 1)
            forceKeyframe = true
            consecutiveErrors += 1
            if consecutiveErrors >= 10 {
                // Rebuild the session on the next frame.
                invalidateLocked()
            }
            lock.unlock()
        }
    }

    private func handleOutput(status: OSStatus, flags: VTEncodeInfoFlags, sample: CMSampleBuffer?, submitted: UInt64,
                              captureNanos: UInt64, orientation: UInt32, width: Int32, height: Int32) {
        let now = Clock.nowNanos()
        let micros = UInt32(clamping: now > submitted ? (now - submitted) / 1000 : 0)
        lock.lock()
        // max(): a session that was just invalidated may still report frames.
        framesInFlight = max(0, framesInFlight - 1)
        let ok = status == noErr && !flags.contains(.frameDropped) && sample != nil
        if ok {
            consecutiveErrors = 0
            encodeMicrosTotal += UInt64(micros)
            encodeCount += 1
        } else {
            forceKeyframe = true
        }
        lock.unlock()

        guard ok, let sample = sample, let encoded = Self.annexB(from: sample) else { return }
        onFrame?(Frame(annexB: encoded.data, isKeyframe: encoded.isKeyframe, captureNanos: captureNanos, encodeMicros: micros,
                       width: width, height: height, orientation: orientation))
    }

    private func invalidateLocked() {
        if let session = session {
            VTCompressionSessionInvalidate(session)
        }
        session = nil
        framesInFlight = 0
        consecutiveErrors = 0
    }

    // MARK: - Session setup

    private static func makeSession(width: Int32, height: Int32, bitrate: Int, lowLatency: inout Bool,
                                    description: inout String) -> VTCompressionSession? {
        // Try Apple's low-latency rate control first (iOS 14.5+), then the
        // regular encoder.
        for useLowLatency in [true, false] {
            let specification: CFDictionary? = useLowLatency
                ? [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true] as CFDictionary
                : nil
            var created: VTCompressionSession?
            let status = VTCompressionSessionCreate(
                allocator: nil,
                width: width,
                height: height,
                codecType: kCMVideoCodecType_H264,
                encoderSpecification: specification,
                imageBufferAttributes: nil,
                compressedDataAllocator: nil,
                outputCallback: nil,
                refcon: nil,
                compressionSessionOut: &created
            )
            guard status == noErr, let session = created else { continue }
            let rejected = configure(session, bitrate: bitrate, lowLatency: useLowLatency)
            VTCompressionSessionPrepareToEncodeFrames(session)
            lowLatency = useLowLatency
            description = "encoder: H.264 \(width)x\(height) \(bitrate / 1_000_000) Mbit/s"
                + " low-latency=\(useLowLatency)"
                + (rejected.isEmpty ? "" : " rejected=[\(rejected.joined(separator: ", "))]")
            return session
        }
        return nil
    }

    /// Applies the settings; returns the names of any the encoder refused.
    private static func configure(_ session: VTCompressionSession, bitrate: Int, lowLatency: Bool) -> [String] {
        var rejected: [String] = []
        func set(_ name: String, _ key: CFString, _ value: CFTypeRef) {
            if VTSessionSetProperty(session, key: key, value: value) != noErr {
                rejected.append(name)
            }
        }
        set("RealTime", kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
        set("AllowFrameReordering", kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        set("ProfileLevel", kVTCompressionPropertyKey_ProfileLevel,
            lowLatency ? kVTProfileLevel_H264_ConstrainedHigh_AutoLevel : kVTProfileLevel_H264_High_AutoLevel)
        set("AverageBitRate", kVTCompressionPropertyKey_AverageBitRate, bitrate as CFNumber)
        // Cap bursts at 1.5x the average over any one second.
        set("DataRateLimits", kVTCompressionPropertyKey_DataRateLimits, [bitrate / 8 * 3 / 2, 1] as CFArray)
        set("ExpectedFrameRate", kVTCompressionPropertyKey_ExpectedFrameRate, 60 as CFNumber)
        set("MaxKeyFrameInterval", kVTCompressionPropertyKey_MaxKeyFrameInterval, 120 as CFNumber)
        set("MaxKeyFrameIntervalDuration", kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, 2 as CFNumber)
        set("ColorPrimaries", kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2)
        set("TransferFunction", kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2)
        set("YCbCrMatrix", kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        return rejected
    }

    // MARK: - AVCC to Annex B

    private static let startCode: [UInt8] = [0, 0, 0, 1]

    /// VideoToolbox emits length-prefixed NAL units (AVCC). The PC decoder
    /// wants start codes, with SPS/PPS in front of keyframes.
    static func annexB(from sample: CMSampleBuffer) -> (data: Data, isKeyframe: Bool)? {
        guard let block = CMSampleBufferGetDataBuffer(sample),
              let format = CMSampleBufferGetFormatDescription(sample) else { return nil }

        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[String: Any]]
        let notSync = attachments?.first?[kCMSampleAttachmentKey_NotSync as String] as? Bool ?? false
        let isKeyframe = !notSync

        var parameterSetCount = 0
        var nalHeaderLength: Int32 = 4
        guard CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format, parameterSetIndex: 0, parameterSetPointerOut: nil, parameterSetSizeOut: nil,
            parameterSetCountOut: &parameterSetCount, nalUnitHeaderLengthOut: &nalHeaderLength) == noErr
        else { return nil }

        let length = CMBlockBufferGetDataLength(block)
        guard length > 0 else { return nil }
        var avcc = Data(count: length)
        let copied = avcc.withUnsafeMutableBytes { raw in
            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: raw.baseAddress!)
        }
        guard copied == kCMBlockBufferNoErr else { return nil }

        var out = Data(capacity: length + 64)
        if isKeyframe {
            for index in 0..<parameterSetCount {
                var pointer: UnsafePointer<UInt8>?
                var size = 0
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format, parameterSetIndex: index, parameterSetPointerOut: &pointer, parameterSetSizeOut: &size,
                    parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil) == noErr, let pointer = pointer {
                    out.append(contentsOf: startCode)
                    out.append(pointer, count: size)
                }
            }
        }

        let prefix = Int(nalHeaderLength)
        var offset = 0
        while offset + prefix <= length {
            var nalSize = 0
            for i in 0..<prefix {
                nalSize = (nalSize << 8) | Int(avcc[offset + i])
            }
            offset += prefix
            guard nalSize > 0, offset + nalSize <= length else { break }
            out.append(contentsOf: startCode)
            out.append(avcc[offset..<(offset + nalSize)])
            offset += nalSize
        }
        return (data: out, isKeyframe: isKeyframe)
    }
}
