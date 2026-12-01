import Foundation

/// Wire protocol shared with the PC (see docs/PROTOCOL.md).
enum Wire {
    /// TCP port the extension listens on, on the iPad's loopback interface.
    static let port: UInt16 = 7655
    static let version = 3
    static let maxMessageLength = 16 * 1024 * 1024
}

enum MessageType: UInt8 {
    // iPad -> PC
    case hello = 0x01
    case videoMeta = 0x02
    case audioMeta = 0x03
    case pong = 0x04
    case benchData = 0x05
    case benchDone = 0x06
    case event = 0x07
    case stats = 0x08
    case videoFrame = 0x09
    case audioPCM = 0x0A
    // PC -> iPad
    case ping = 0x81
    case benchRequest = 0x82
    case requestKeyframe = 0x83
}

/// Codec identifiers used in VIDEO_FRAME.
enum VideoCodec: UInt8 {
    /// H.264 Annex B byte stream (start codes), SPS/PPS before every keyframe.
    case h264AnnexB = 1
}

/// Builds one message: u32 length (type + payload), u8 type, payload.
/// All integers little-endian.
struct MessageWriter {
    let type: MessageType
    private var payload = Data()

    init(_ type: MessageType, capacity: Int = 64) {
        self.type = type
        payload.reserveCapacity(capacity)
    }

    mutating func u8(_ v: UInt8) { payload.append(v) }
    mutating func u32(_ v: UInt32) { appendLittleEndian(v) }
    mutating func u64(_ v: UInt64) { appendLittleEndian(v) }
    mutating func f64(_ v: Double) { appendLittleEndian(v.bitPattern) }
    mutating func bytes(_ d: Data) { payload.append(d) }
    mutating func text(_ s: String) { payload.append(Data(s.utf8)) }

    private mutating func appendLittleEndian<T: FixedWidthInteger>(_ v: T) {
        withUnsafeBytes(of: v.littleEndian) { payload.append(contentsOf: $0) }
    }

    func encoded() -> Data {
        var out = Data(capacity: payload.count + 5)
        withUnsafeBytes(of: UInt32(payload.count + 1).littleEndian) { out.append(contentsOf: $0) }
        out.append(type.rawValue)
        out.append(payload)
        return out
    }
}

/// Reads little-endian fields from a message payload.
struct MessageReader {
    private let data: Data
    private var offset: Int

    init(_ data: Data) {
        self.data = data
        offset = data.startIndex
    }

    mutating func u32() -> UInt32? { readLittleEndian() }
    mutating func u64() -> UInt64? { readLittleEndian() }

    private mutating func readLittleEndian<T: FixedWidthInteger>() -> T? {
        let size = MemoryLayout<T>.size
        guard offset + size <= data.endIndex else { return nil }
        var value: T = 0
        for i in 0..<size {
            value |= T(data[offset + i]) << (8 * i)
        }
        offset += size
        return value
    }
}

struct WireMessage {
    let type: UInt8
    let payload: Data
}

enum WireError: Error {
    case badLength(Int)
}

/// Splits a byte stream from the PC into messages.
struct FrameDecoder {
    private var buffer = Data()

    mutating func append(_ data: Data) { buffer.append(data) }

    /// The next complete message, or nil if more bytes are needed.
    mutating func next() throws -> WireMessage? {
        guard buffer.count >= 5 else { return nil }
        let s = buffer.startIndex
        let length = Int(UInt32(buffer[s])
            | UInt32(buffer[s + 1]) << 8
            | UInt32(buffer[s + 2]) << 16
            | UInt32(buffer[s + 3]) << 24)
        guard length >= 1, length <= Wire.maxMessageLength else { throw WireError.badLength(length) }
        guard buffer.count >= 4 + length else { return nil }
        let message = WireMessage(type: buffer[s + 4], payload: buffer.subdata(in: (s + 5)..<(s + 4 + length)))
        buffer = buffer.subdata(in: (s + 4 + length)..<buffer.endIndex)
        return message
    }
}
