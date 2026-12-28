#if os(iOS)
import AVFoundation
import XCTest
@testable import JWMRemote

final class DesktopAudioTests: XCTestCase {
    func testSplitSamplesDecodeToMonoPCMAtHostRate() throws {
        var queue = DesktopPCMQueue()
        // -32768, -1, 0, 1, 32767 and 475 silent samples, split mid-sample.
        var data = Data([0x00, 0x80, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, 0xff, 0x7f])
        data.append(Data(repeating: 0, count: 950))
        XCTAssertTrue(try queue.append(data.prefix(1)).isEmpty)
        XCTAssertTrue(try queue.append(data[1..<959]).isEmpty)
        let buffer = try XCTUnwrap(queue.append(data.suffix(1)).first)
        XCTAssertEqual(buffer.frameLength, 480)
        XCTAssertEqual(buffer.format.sampleRate, 24_000)
        XCTAssertEqual(buffer.format.channelCount, 1)
        XCTAssertEqual(buffer.format.commonFormat, .pcmFormatFloat32)
        let samples = try XCTUnwrap(buffer.floatChannelData?[0])
        defer { withExtendedLifetime(buffer) {} }
        XCTAssertEqual(samples[0], -1)
        XCTAssertEqual(samples[1], -1.0 / 32768)
        XCTAssertEqual(samples[2], 0)
        XCTAssertEqual(samples[3], 1.0 / 32768)
        XCTAssertEqual(samples[4], 32767.0 / 32768)
        XCTAssertEqual(samples[479], 0)
    }

    func testPrebufferAndUnderrun() throws {
        var queue = DesktopPCMQueue()
        XCTAssertEqual(try queue.append(Data(repeating: 0, count: 1920)).count, 2)
        XCTAssertFalse(queue.primed)
        XCTAssertEqual(try queue.append(Data(repeating: 0, count: 960)).count, 1)
        XCTAssertTrue(queue.primed)
        for _ in 0..<3 { queue.rendered() }
        XCTAssertEqual(queue.queuedBlocks, 0)
        XCTAssertFalse(queue.primed)
    }

    func testBurstKeepsNewestBlocksAndPreservesSplitSampleWhenFull() throws {
        var queue = DesktopPCMQueue()
        var burst = Data()
        for marker in 1...20 {
            burst.append(UInt8(marker))
            burst.append(Data(repeating: 0, count: 959))
        }
        burst.append(0x67)
        let blocks = try queue.append(burst)
        XCTAssertEqual(blocks.count, 9)
        XCTAssertEqual(try XCTUnwrap(blocks.first?.floatChannelData?[0][0]), 12.0 / 32768)
        XCTAssertEqual(try XCTUnwrap(blocks.last?.floatChannelData?[0][0]), 20.0 / 32768)
        // 959 bytes finish a block we must discard. The last byte starts
        // a new sample that should survive across the queue becoming writable.
        var full = Data(repeating: 0, count: 959)
        full.append(0x34)
        XCTAssertTrue(try queue.append(full).isEmpty)
        XCTAssertEqual(queue.queuedBlocks, 9)
        queue.rendered()
        var next = Data([0x12])
        next.append(Data(repeating: 0, count: 958))
        let buffer = try XCTUnwrap(queue.append(next).first)
        XCTAssertEqual(try XCTUnwrap(buffer.floatChannelData?[0][0]), Float(0x1234) / 32768)
        XCTAssertEqual(queue.queuedBlocks, 9)
    }

    func testRouteLossAndInterruptionDoNotAutoResume() {
        func route(_ reason: AVAudioSession.RouteChangeReason) -> Bool {
            DesktopAudio.shouldStop(for: Notification(name: AVAudioSession.routeChangeNotification,
                userInfo: [AVAudioSessionRouteChangeReasonKey: reason.rawValue]))
        }
        func interruption(_ type: AVAudioSession.InterruptionType) -> Bool {
            DesktopAudio.shouldStop(for: Notification(name: AVAudioSession.interruptionNotification,
                userInfo: [AVAudioSessionInterruptionTypeKey: type.rawValue]))
        }
        XCTAssertTrue(route(.oldDeviceUnavailable))
        XCTAssertTrue(route(.noSuitableRouteForCategory))
        XCTAssertFalse(route(.categoryChange))
        XCTAssertTrue(interruption(.began))
        XCTAssertFalse(interruption(.ended))
        XCTAssertTrue(DesktopAudio.shouldStop(for: Notification(name: AVAudioSession.mediaServicesWereResetNotification)))
    }

    @MainActor
    func testStoppedStreamRejectsLateDataWithoutStartingAudioDevice() async throws {
        let audio = DesktopAudio()
        try audio.play(Data([1]))
        audio.stop()
        audio.stop()
        XCTAssertThrowsError(try audio.play(Data(repeating: 0, count: 959))) { error in
            XCTAssertTrue(error is CancellationError)
        }
    }
}
#endif
