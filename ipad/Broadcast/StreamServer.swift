import Foundation
import Network

/// TCP server for the PC, inside the broadcast extension.
///
/// It listens on the loopback interface only. usbmux (Apple's USB service on
/// the PC) delivers its tunnels to the iPad's loopback, so the stream goes
/// over the cable and is never exposed on Wi-Fi. One PC at a time; a new
/// connection replaces the old one.
final class StreamServer {
    private final class Client {
        let connection: NWConnection
        var decoder = FrameDecoder()
        var bytesInFlight = 0
        var benchRemaining = 0
        var benchInFlight = 0
        var benchTotal = 0
        init(_ connection: NWConnection) { self.connection = connection }
    }

    /// Called on the server queue when a PC connects; returns the messages to
    /// send first (the hello).
    var onConnect: (() -> [Data])?
    /// Called on the server queue when the stream needs a new keyframe: a PC
    /// connected, asked for one, or video had to be dropped.
    var onKeyframeNeeded: (() -> Void)?
    /// Appends encoder fields to each STATS message (called on the server queue).
    var appendEncoderStats: ((inout MessageWriter) -> Void)?

    private let port: UInt16
    private let queue = DispatchQueue(label: "usbmirror.server", qos: .userInteractive)
    private var listener: NWListener?
    private var client: Client?
    private var statsTimer: DispatchSourceTimer?
    private var running = false
    private var droppedMessages: UInt32 = 0
    private var waitingForKeyframe = true
    private var videoFramesSent: UInt32 = 0
    private var videoBytesSent: UInt32 = 0

    private let connectedLock = NSLock()
    private var connectedFlag = false
    /// Readable from any thread; lets the capture path skip encoding when no PC
    /// is listening.
    var isClientConnected: Bool {
        connectedLock.lock()
        defer { connectedLock.unlock() }
        return connectedFlag
    }

    /// Small media (audio metadata) is dropped beyond this much queued data.
    private let maxBytesInFlight = 2 * 1024 * 1024
    /// Video is dropped beyond this, so a slow PC causes a skipped stretch and
    /// a fresh keyframe instead of a growing delay. About a quarter second at
    /// 30 Mbit/s; a 1920x1440 keyframe is a few hundred KB.
    private let maxVideoBytesInFlight = 1024 * 1024
    private static let benchChunkSize = 64 * 1024
    private static let benchChunk: Data = {
        var w = MessageWriter(.benchData, capacity: StreamServer.benchChunkSize)
        w.bytes(Data(count: StreamServer.benchChunkSize))
        return w.encoded()
    }()

    init(port: UInt16) {
        self.port = port
    }

    func start() {
        queue.async {
            guard !self.running else { return }
            self.running = true
            self.startListener()
            let timer = DispatchSource.makeTimerSource(queue: self.queue)
            timer.schedule(deadline: .now() + 1, repeating: 1)
            timer.setEventHandler { [weak self] in self?.sendStats() }
            timer.resume()
            self.statsTimer = timer
        }
    }

    func stop() {
        queue.async {
            self.running = false
            self.statsTimer?.cancel()
            self.statsTimer = nil
            self.listener?.cancel()
            self.listener = nil
            self.client?.connection.cancel()
            self.setClient(nil)
        }
    }

    /// Sends a message to the connected PC, if any. Droppable messages
    /// (small media metadata) are skipped when the PC isn't keeping up.
    func send(_ message: Data, droppable: Bool) {
        queue.async { self.sendNow(message, droppable: droppable) }
    }

    /// Sends one encoded video frame. H.264 frames depend on the previous
    /// ones, so once any frame is dropped, everything is dropped until the
    /// next keyframe, and a keyframe is requested.
    func sendVideo(_ message: Data, isKeyframe: Bool) {
        queue.async {
            guard let client = self.client else { return }
            if self.waitingForKeyframe && !isKeyframe {
                self.droppedMessages &+= 1
                return
            }
            if client.bytesInFlight > self.maxVideoBytesInFlight {
                self.droppedMessages &+= 1
                self.waitingForKeyframe = true
                self.onKeyframeNeeded?()
                return
            }
            self.waitingForKeyframe = false
            self.videoFramesSent &+= 1
            self.videoBytesSent &+= UInt32(clamping: message.count)
            self.send(message, to: client)
        }
    }

    private func setClient(_ client: Client?) {
        self.client = client
        connectedLock.lock()
        connectedFlag = client != nil
        connectedLock.unlock()
    }

    // MARK: - Listener

    private func startListener() {
        guard running, listener == nil, let nwPort = NWEndpoint.Port(rawValue: port) else { return }
        let tcp = NWProtocolTCP.Options()
        tcp.noDelay = true
        let parameters = NWParameters(tls: nil, tcp: tcp)
        parameters.requiredInterfaceType = .loopback
        parameters.allowLocalEndpointReuse = true
        do {
            let listener = try NWListener(using: parameters, on: nwPort)
            listener.newConnectionHandler = { [weak self] connection in
                self?.accept(connection)
            }
            listener.stateUpdateHandler = { [weak self, weak listener] state in
                guard let self = self else { return }
                if case .failed(let error) = state {
                    NSLog("[USBMirror] listener failed: \(error)")
                    listener?.cancel()
                    if self.listener === listener { self.listener = nil }
                    self.retryListener()
                }
            }
            listener.start(queue: queue)
            self.listener = listener
        } catch {
            NSLog("[USBMirror] cannot listen on port \(port): \(error)")
            retryListener()
        }
    }

    private func retryListener() {
        queue.asyncAfter(deadline: .now() + 1) { [weak self] in self?.startListener() }
    }

    private func accept(_ connection: NWConnection) {
        if let old = client {
            old.connection.cancel()
        }
        let client = Client(connection)
        setClient(client)
        droppedMessages = 0
        waitingForKeyframe = true
        connection.stateUpdateHandler = { [weak self, weak client] state in
            guard let self = self, let client = client else { return }
            switch state {
            case .ready:
                for message in self.onConnect?() ?? [] {
                    self.sendNow(message, droppable: false)
                }
                self.onKeyframeNeeded?()
                self.receive(client)
            case .failed(let error):
                self.drop(client, reason: "\(error)")
            case .cancelled:
                if self.client === client { self.setClient(nil) }
            default:
                break
            }
        }
        connection.start(queue: queue)
    }

    private func drop(_ client: Client, reason: String) {
        NSLog("[USBMirror] PC disconnected: \(reason)")
        client.connection.cancel()
        if self.client === client { setClient(nil) }
    }

    // MARK: - Receiving

    private func receive(_ client: Client) {
        client.connection.receive(minimumIncompleteLength: 1, maximumLength: 64 * 1024) {
            [weak self, weak client] data, _, isComplete, error in
            guard let self = self, let client = client else { return }
            if let data = data, !data.isEmpty {
                client.decoder.append(data)
                do {
                    while let message = try client.decoder.next() {
                        self.handle(message, from: client)
                    }
                } catch {
                    self.drop(client, reason: "protocol error: \(error)")
                    return
                }
            }
            if let error = error {
                self.drop(client, reason: "\(error)")
            } else if isComplete {
                self.drop(client, reason: "closed by PC")
            } else {
                self.receive(client)
            }
        }
    }

    private func handle(_ message: WireMessage, from client: Client) {
        var reader = MessageReader(message.payload)
        switch MessageType(rawValue: message.type) {
        case .ping?:
            guard let nonce = reader.u64() else { return }
            var pong = MessageWriter(.pong)
            pong.u64(nonce)
            pong.u64(Clock.nowNanos())
            send(pong.encoded(), to: client)
        case .benchRequest?:
            guard let megabytes = reader.u32() else { return }
            client.benchTotal = Int(min(megabytes, 1024)) * 1024 * 1024
            client.benchRemaining = client.benchTotal
            pumpBench(client)
        case .requestKeyframe?:
            // The PC's decoder lost track; P-frames are useless until a keyframe.
            waitingForKeyframe = true
            onKeyframeNeeded?()
        default:
            break // Unknown messages are ignored for forward compatibility.
        }
    }

    // MARK: - Sending

    private func sendNow(_ message: Data, droppable: Bool) {
        guard let client = client else { return }
        if droppable && client.bytesInFlight > maxBytesInFlight {
            droppedMessages &+= 1
            return
        }
        send(message, to: client)
    }

    private func send(_ message: Data, to client: Client) {
        let size = message.count
        client.bytesInFlight += size
        client.connection.send(content: message, completion: .contentProcessed { [weak self, weak client] error in
            guard let self = self, let client = client else { return }
            client.bytesInFlight -= size
            if let error = error {
                self.drop(client, reason: "send failed: \(error)")
            }
        })
    }

    /// Throughput test: keeps a few 64 KiB chunks queued until done, so the
    /// extension never buffers more than ~0.5 MB (it has a 50 MB limit).
    private func pumpBench(_ client: Client) {
        while client.benchRemaining > 0 && client.benchInFlight < 8 {
            client.benchRemaining -= Self.benchChunkSize
            client.benchInFlight += 1
            client.connection.send(content: Self.benchChunk, completion: .contentProcessed { [weak self, weak client] error in
                guard let self = self, let client = client else { return }
                client.benchInFlight -= 1
                if error == nil { self.pumpBench(client) }
            })
        }
        if client.benchRemaining <= 0 && client.benchInFlight == 0 && client.benchTotal > 0 {
            var done = MessageWriter(.benchDone)
            done.u64(UInt64(client.benchTotal))
            client.benchTotal = 0
            send(done.encoded(), to: client)
        }
    }

    /// STATS layout: u64 memory, u32 dropped, u32 video frames sent and u32
    /// video bytes sent in the last second, then the encoder's fields.
    private func sendStats() {
        guard client != nil else { return }
        var stats = MessageWriter(.stats)
        stats.u64(MemoryUsage.footprintBytes())
        stats.u32(droppedMessages)
        stats.u32(videoFramesSent)
        stats.u32(videoBytesSent)
        appendEncoderStats?(&stats)
        videoFramesSent = 0
        videoBytesSent = 0
        sendNow(stats.encoded(), droppable: false)
    }
}
