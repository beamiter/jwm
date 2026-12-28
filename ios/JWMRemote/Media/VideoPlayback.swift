#if os(iOS)
import UIKit

struct VideoReceipt: Sendable {
    let stream: UInt32
    let sequence: UInt32
    let delay: UInt32
    let rate: UInt32

    var body: [String: Any] {
        // Decoder consumes one access unit at a time. Only pictures already
        // delivered to the display are acknowledged, with no pending decodes.
        ["stream": stream, "sequence": sequence, "delay": delay, "queue": 0, "rate": rate]
    }
}

protocol VideoDecoding: Actor {
    var isHardwareAccelerated: Bool { get }
    func decode(_ data: Data, keyframe: Bool) async throws -> UIImage
}

extension H264Decoder: VideoDecoding {}

/// One decoder and one receipt loop per subscription. Changing resolution
/// inside the stream is allowed only via a new in-band keyframe.
@MainActor
final class VideoPlayback {
    private var subscription: MediaStream?
    private var feedbackTask: Task<Void, Never>?
    private var watchdog: Task<Void, Never>?
    private var pending: VideoReceipt?
    private var feedbackDue: ContinuousClock.Instant?
    private var failure: Error?
    private var stopped = false
    private var painted = false
    private var deadline: TimeInterval = 0
    private let decoder: any VideoDecoding
    private var now: TimeInterval { ProcessInfo.processInfo.systemUptime }

    init(decoder: any VideoDecoding = H264Decoder()) {
        self.decoder = decoder
    }

    func stop() {
        stopped = true
        watchdog?.cancel()
        feedbackTask?.cancel()
        subscription?.cancel()
        subscription = nil
    }

    private func abort(_ error: Error) {
        guard !stopped else { return }
        failure = error
        stop()
    }

    func play(_ client: DesktopChannel, checkLayout: Bool,
              display: (UIImage, Bool) -> Void) async throws {
        let stream = try client.openStream(.video, checkLayout: checkLayout)
        subscription = stream
        defer { stop() }

        // Do not let an endless series of heartbeats hide a missing IDR.
        deadline = now + 3.2
        watchdog = Task {
            while !Task.isCancelled {
                do { try await Task.sleep(for: .milliseconds(200)) } catch { return }
                if now >= deadline { return abort(URLError(.timedOut)) }
            }
        }

        var fastest = Double.infinity
        var rates: [(at: TimeInterval, value: UInt32)] = []
        do {
            for try await packet in stream.packets {
                guard !stopped, !Task.isCancelled else { break }
                guard case .video(let frame) = packet else { throw JWMError.invalidResponse }
                let difference = frame.received * 1000 - Double(frame.captureMS)
                fastest = min(difference, fastest)
                let lag = difference - fastest + (now - frame.received) * 1000
                guard now < deadline, lag <= 1700 else { throw URLError(.timedOut) }

                if frame.kind != .heartbeat {
                    let image = try await decoder.decode(frame.payload, keyframe: frame.kind == .key)
                    let hardware = await decoder.isHardwareAccelerated
                    guard !stopped, !Task.isCancelled else { break }
                    guard now < deadline, !painted || now - frame.received < 1.7 else {
                        throw URLError(.timedOut)
                    }
                    display(image, hardware)
                    painted = true
                    if frame.transferMS > 0, frame.payload.count >= 2048 {
                        let rate = UInt32(frame.payload.count * 8 / frame.transferMS)
                        rates.append((now, rate))
                        if rates.count > 5 { rates.removeFirst() }
                    }
                }
                guard painted else { continue }
                deadline = now + 3.9
                let samples = rates.filter { now - $0.at < 1.8 }.map(\.value).sorted()
                let rate = samples.isEmpty ? 0 : samples[samples.count / 2]
                pending = VideoReceipt(stream: frame.stream, sequence: frame.sequence,
                                       delay: UInt32(max(0, lag.rounded())), rate: rate)
                scheduleFeedback(client)
            }
        } catch {
            if !stopped { throw error }
        }
        if let failure { throw failure }
        if !stopped && !Task.isCancelled { throw URLError(.networkConnectionLost) }
    }

    private func scheduleFeedback(_ client: DesktopChannel) {
        // Count the batching interval from the first new frame even while
        // the previous POST is still in flight on a high-latency relay.
        if feedbackDue == nil { feedbackDue = .now + .milliseconds(85) }
        guard feedbackTask == nil else { return }
        feedbackTask = Task {
            defer { feedbackTask = nil }
            // Allow the newest published picture or heartbeat to cover all
            // earlier records. Never queue concurrent feedback requests.
            while let due = feedbackDue, !Task.isCancelled {
                do {
                    try await Task.sleep(until: due, clock: .continuous)
                    guard !stopped, let receipt = pending else { return }
                    pending = nil
                    feedbackDue = nil
                    try await client.feedback(receipt)
                } catch JWMError.http(409) {
                    // On /feedback this means an expired receipt, not a
                    // layout change. Preserve the monitor picker.
                    abort(JWMError.invalidResponse)
                    return
                } catch {
                    if !Task.isCancelled { abort(error) }
                    return
                }
            }
        }
    }
}
#endif
