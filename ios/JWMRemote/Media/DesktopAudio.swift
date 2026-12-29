#if os(iOS)
import AVFoundation
import Foundation

private enum DesktopAudioError: LocalizedError {
    case unavailable
    var errorDescription: String? { "无法播放电脑声音，请检查当前音频输出。" }
}

/// /audio carries raw 24 kHz signed little-endian mono PCM. HTTP boundaries
/// can split a sample or combine many of the host's 20 ms blocks.
struct DesktopPCMQueue {
    private static let frames = 480
    private static let blockBytes = frames * 2
    private static let capacity = 9  // At most 180 ms awaiting rendering.
    private let format = AVAudioFormat(standardFormatWithSampleRate: 24_000, channels: 1)
    private var partial = Data()
    private(set) var queuedBlocks = 0

    var primed: Bool { queuedBlocks >= 3 } // 60 ms to absorb jitter on start or underrun.

    mutating func append(_ chunk: Data) throws -> [AVAudioPCMBuffer] {
        let total = partial.count + chunk.count
        let available = total / Self.blockBytes
        let count = min(available, Self.capacity - queuedBlocks)
        if count < available {
            // Keep the newest complete blocks that fit plus the exact trailing
            // fragment, even when the queue is full and a sample was split.
            let keep = count * Self.blockBytes + total % Self.blockBytes
            partial.removeAll(keepingCapacity: true)
            partial.append(contentsOf: chunk.suffix(keep))
        } else {
            partial.append(chunk)
        }
        guard count > 0 else { return [] }
        guard let format else { throw DesktopAudioError.unavailable }
        let length = AVAudioFrameCount(Self.frames)
        let blocks = try partial.withUnsafeBytes { (bytes: UnsafeRawBufferPointer) in
            try (0..<count).map { index -> AVAudioPCMBuffer in
                guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: length)
                else { throw DesktopAudioError.unavailable }
                buffer.frameLength = length
                guard let output = buffer.floatChannelData?[0] else { throw DesktopAudioError.unavailable }
                for frame in 0..<Self.frames {
                    let offset = index * Self.blockBytes + frame * 2
                    let word = UInt16(bytes[offset]) | (UInt16(bytes[offset + 1]) << 8)
                    output[frame] = Float(Int16(bitPattern: word)) / 32768
                }
                return buffer
            }
        }
        let remainder = total % Self.blockBytes
        if remainder == 0 {
            partial.removeAll(keepingCapacity: true)
        } else {
            partial = Data(partial.suffix(remainder))
        }
        queuedBlocks += count
        return blocks
    }

    mutating func rendered() {
        if queuedBlocks > 0 { queuedBlocks -= 1 }
    }
}

/// A fresh instance belongs to each explicitly enabled audio stream.
@MainActor
final class DesktopAudio {
    var onInterruption: (() -> Void)?
    private var queue = DesktopPCMQueue()
    private var output: DesktopAudioOutput?
    private var stopped = false

    func play(_ data: Data) throws {
        guard !stopped else { throw CancellationError() }
        do {
            if let output, !output.engine.isRunning { throw DesktopAudioError.unavailable }
            let blocks = try queue.append(data)
            guard let first = blocks.first else { return }
            if output == nil {
                let device = DesktopAudioOutput()
                try device.start(format: first.format) { [weak self] in
                    Task { @MainActor [weak self] in self?.interrupt() }
                }
                output = device
            }
            guard let output, output.engine.isRunning else { throw DesktopAudioError.unavailable }
            for buffer in blocks {
                // Track rendered audio independently of Bluetooth device latency.
                output.player.scheduleBuffer(buffer, completionCallbackType: .dataRendered) { [weak self] _ in
                    Task { @MainActor [weak self] in self?.rendered() }
                }
            }
            if queue.primed && !output.player.isPlaying { output.player.play() }
        } catch {
            stop()
            throw error
        }
    }

    private func rendered() {
        guard !stopped else { return }
        queue.rendered()
        if queue.queuedBlocks == 0 { output?.player.pause() }
    }

    private func interrupt() {
        guard !stopped else { return }
        let notify = onInterruption
        stop()
        notify?()
    }

    func stop() {
        guard !stopped else { return }
        stopped = true
        onInterruption = nil
        output = nil
        queue = DesktopPCMQueue()
    }

    nonisolated static func shouldStop(for notification: Notification) -> Bool {
        switch notification.name {
        case AVAudioSession.routeChangeNotification:
            let reason = notification.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt
            return reason == AVAudioSession.RouteChangeReason.oldDeviceUnavailable.rawValue ||
                reason == AVAudioSession.RouteChangeReason.noSuitableRouteForCategory.rawValue
        case AVAudioSession.interruptionNotification:
            let type = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            return type == AVAudioSession.InterruptionType.began.rawValue
        case AVAudioSession.mediaServicesWereLostNotification, AVAudioSession.mediaServicesWereResetNotification,
             .AVAudioEngineConfigurationChange:
            return true
        default: return false
        }
    }
}

/// Own the session, engine and observers together so a failed start or a
/// disappearing desktop always releases the device. There is no input node.
private final class DesktopAudioOutput {
    let engine = AVAudioEngine()
    let player = AVAudioPlayerNode()
    private let session = AVAudioSession.sharedInstance()
    private var active = false
    private var observers: [NSObjectProtocol] = []

    func start(format: AVAudioFormat, interrupted: @escaping @Sendable () -> Void) throws {
        try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
        try session.setActive(true)
        active = true
        let device = engine.outputNode.outputFormat(forBus: 0)
        guard device.channelCount > 0, device.sampleRate > 0 else { throw DesktopAudioError.unavailable }
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: format)
        engine.prepare()
        try engine.start()

        let events: [Notification.Name] = [
            AVAudioSession.interruptionNotification, AVAudioSession.routeChangeNotification,
            AVAudioSession.mediaServicesWereLostNotification, AVAudioSession.mediaServicesWereResetNotification,
            .AVAudioEngineConfigurationChange
        ]
        for event in events {
            let source = event == .AVAudioEngineConfigurationChange ? engine : nil
            let token = NotificationCenter.default.addObserver(forName: event, object: source, queue: nil) { notice in
                if DesktopAudio.shouldStop(for: notice) { interrupted() }
            }
            observers.append(token)
        }
    }

    deinit {
        for token in observers { NotificationCenter.default.removeObserver(token) }
        if active {
            if player.engine != nil { player.stop() }
            if engine.isRunning { engine.stop() }
            try? session.setActive(false, options: .notifyOthersOnDeactivation)
        }
    }
}
#endif
