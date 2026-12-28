#if os(iOS)
import Foundation

enum StreamKind: Sendable {
    case video, audio
}

enum MediaPacket: Sendable {
    case video(VideoRecord)
    case pcm(Data)
}

struct MediaStream {
    let packets: AsyncThrowingStream<MediaPacket, Error>
    let cancel: () -> Void
}

struct VideoRecord: Sendable {
    enum Kind: UInt16 { case heartbeat, key, delta }
    let stream: UInt32
    let sequence: UInt32
    let captureMS: UInt32
    let kind: Kind
    let payload: Data
    let received: TimeInterval
    let transferMS: Int
}

/// Parse the wire format in tools/phone/media.rs independently of HTTP chunk
/// boundaries. Only hold one partial record, even for fragmented 4 MiB IDRs.
struct VideoParser {
    private var header = Data()
    private var payload = Data()
    private var size = 0
    private var stream: UInt32?
    private var sequence: UInt32 = 0
    private var started: TimeInterval = 0
    private var waitingForKey = true

    mutating func append(_ bytes: Data, now: TimeInterval,
                         emit: (VideoRecord) throws -> Void) throws {
        var cursor = bytes.startIndex
        while cursor < bytes.endIndex {
            if header.count < 24 {
                let end = min(cursor + 24 - header.count, bytes.endIndex)
                header.append(bytes[cursor..<end])
                cursor = end
                guard header.count == 24 else { return }
                started = now
                size = Int(field32(0))
                guard size <= 4 * 1024 * 1024 else { throw JWMError.invalidResponse }
            }
            let end = min(cursor + size - payload.count, bytes.endIndex)
            payload.append(bytes[cursor..<end])
            cursor = end
            guard payload.count == size else { return }

            let id = field32(4)
            let next = field32(8)
            let kindCode = UInt16(header[16]) << 8 | UInt16(header[17])
            guard id != 0, stream == nil || stream == id, next != 0, next == (sequence &+ 1)
            else { throw JWMError.invalidResponse }
            if (400...599).contains(kindCode) { throw JWMError.http(Int(kindCode)) }
            guard let kind = VideoRecord.Kind(rawValue: kindCode),
                  (kind == .heartbeat) == payload.isEmpty,
                  !waitingForKey || kind != .delta else { throw JWMError.invalidResponse }
            if kind == .key { waitingForKey = false }
            stream = id
            sequence = next
            try emit(VideoRecord(stream: id, sequence: next, captureMS: field32(12),
                                 kind: kind, payload: payload, received: now,
                                 transferMS: max(0, Int((now - started) * 1000))))
            header.removeAll(keepingCapacity: true)
            payload = Data()
        }
    }

    private func field32(_ offset: Int) -> UInt32 {
        header[offset..<(offset + 4)].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
    }
}

/// URLSession delivers this delegate's callbacks serially. A slow consumer
/// must reconnect from a fresh picture instead of dropping reference frames.
final class StreamReply: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let kind: StreamKind
    private var parser = VideoParser()
    private let sink: AsyncThrowingStream<MediaPacket, Error>.Continuation

    private init(kind: StreamKind, sink: AsyncThrowingStream<MediaPacket, Error>.Continuation) {
        self.kind = kind
        self.sink = sink
    }

    static func start(_ task: URLSessionDataTask, kind: StreamKind) -> MediaStream {
        let (packets, sink) = AsyncThrowingStream<MediaPacket, Error>.makeStream(
            bufferingPolicy: .bufferingOldest(kind == .video ? 10 : 24))
        let reply = StreamReply(kind: kind, sink: sink)
        task.delegate = reply
        sink.onTermination = { [weak task] _ in task?.cancel() }
        task.resume()
        return MediaStream(packets: packets) {
            reply.sink.finish(throwing: CancellationError())
            task.cancel()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                    completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
        guard let http = response as? HTTPURLResponse, http.statusCode == 200,
              http.mimeType == "application/octet-stream" else {
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            sink.finish(throwing: status >= 400 ? JWMError.http(status) : JWMError.invalidResponse)
            completionHandler(.cancel)
            return
        }
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive chunk: Data) {
        func push(_ packet: MediaPacket) throws {
            guard case .enqueued = sink.yield(packet) else { throw JWMError.invalidResponse }
        }
        do {
            switch kind {
            case .video:
                try parser.append(chunk, now: ProcessInfo.processInfo.systemUptime) { try push(.video($0)) }
            case .audio:
                guard chunk.count <= 64 * 1024 else { throw JWMError.invalidResponse }
                try push(.pcm(chunk))
            }
        } catch {
            sink.finish(throwing: error)
            dataTask.cancel()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        sink.finish(throwing: error ?? URLError(.networkConnectionLost))
    }
}
#endif
