import UIKit
import XCTest
@testable import JWMRemote

private actor TestVideoDecoder: VideoDecoding {
    let isHardwareAccelerated = true
    let image: UIImage
    init(image: UIImage) { self.image = image }

    func decode(_ data: Data, keyframe: Bool) async throws -> UIImage {
        XCTAssertTrue(keyframe)
        XCTAssertEqual(data, Data([7]))
        return image
    }
}

final class MediaStreamTests: XCTestCase {
    private func record(_ kind: UInt16, _ sequence: UInt32 = 1, _ payload: [UInt8] = [],
                        stream: UInt32 = 0x80abcdff, length: UInt32? = nil) -> Data {
        var result = Data()
        func put<T: FixedWidthInteger>(_ n: T) {
            var value = n.bigEndian
            withUnsafeBytes(of: &value) { result.append(contentsOf: $0) }
        }
        put(length ?? UInt32(payload.count))
        put(stream)
        put(sequence)
        put(UInt32(12345678))
        put(kind)
        put(UInt16(30))
        put(UInt32(1400))
        result.append(contentsOf: payload)
        return result
    }

    func testVideoRecordsAcrossArbitraryHTTPBoundaries() throws {
        let bytes = record(0) + record(1, 2, [8, 7, 1]) + record(2, 3, [4]) + record(0, 4)
        for step in 1...bytes.count {
            var parser = VideoParser()
            var records: [VideoRecord] = []
            for i in stride(from: 0, to: bytes.count, by: step) {
                try parser.append(bytes[i..<min(i + step, bytes.count)], now: Double(i)) { records.append($0) }
            }
            XCTAssertEqual(records.map(\.kind), [.heartbeat, .key, .delta, .heartbeat])
            XCTAssertEqual(records.map(\.sequence), [1, 2, 3, 4])
            XCTAssertTrue(records.allSatisfy { $0.stream == 0x80abcdff && $0.captureMS == 12345678 })
            XCTAssertEqual(records.map(\.payload), [Data(), Data([8, 7, 1]), Data([4]), Data()])
        }
    }

    func testVideoRejectsInvalidLengthsOrderingAndSubscriptionChanges() {
        let first = record(1, 1, [1])
        let bad = [
            record(0, stream: 0), record(0, 0), record(2, 1, [1]), record(1), record(0, 1, [1]),
            record(1, length: 4 * 1024 * 1024 + 1), record(3), first + record(0, 2, stream: 2),
            first + record(0, 3), first + record(2, 1, [1])
        ]
        for bytes in bad {
            var parser = VideoParser()
            XCTAssertThrowsError(try parser.append(bytes, now: 1) { _ in })
        }
    }

    func testVideoTerminalStatusAfterPartialPayload() throws {
        var parser = VideoParser()
        let bytes = record(1, 1, [7, 2])
        try parser.append(bytes.dropLast(), now: 1) { _ in XCTFail("Incomplete picture emitted") }
        var frames = 0
        XCTAssertThrowsError(try parser.append(bytes.suffix(1) + record(409, 2), now: 1.5) { frame in
            XCTAssertEqual(frame.transferMS, 500)
            frames += 1
        }) { error in
            guard case JWMError.http(409) = error else { return XCTFail("Lost terminal status") }
        }
        XCTAssertEqual(frames, 1)
    }

    @MainActor
    func testStreamRequestsRespectGrantAndLayoutScope() async throws {
        let channel = ScriptedDesktop()
        let grant = try channel.session(multiple: true, media: true).grant
        let origin = try XCTUnwrap(URL(string: "https://desktop.invalid:9999"))
        let stream = try grant.streamRequest(origin: origin, kind: .video, checkLayout: true)
        XCTAssertEqual(stream.url?.path, "/stream")
        XCTAssertEqual(stream.httpMethod, "POST")
        XCTAssertEqual(stream.value(forHTTPHeaderField: "Authorization"), "Bearer test-grant")
        XCTAssertEqual(stream.value(forHTTPHeaderField: "X-JWM-Layout"), "1")
        XCTAssertNil(stream.value(forHTTPHeaderField: "X-JWM-Frame"))
        XCTAssertNil(stream.httpBody)
        let audio = try grant.streamRequest(origin: origin, kind: .audio, checkLayout: true)
        XCTAssertEqual(audio.url?.path, "/audio")
        XCTAssertNil(audio.value(forHTTPHeaderField: "X-JWM-Layout"))
        XCTAssertTrue(grant.files)
        let legacy = try channel.session().grant
        XCTAssertFalse(legacy.files)
        XCTAssertThrowsError(try legacy.streamRequest(origin: origin, kind: .audio, checkLayout: true))
        XCTAssertThrowsError(try legacy.streamRequest(origin: origin, kind: .video, checkLayout: true))
    }

    @MainActor
    func testFeedbackAcknowledgesDisplayedPictureAndHeartbeatTogether() async throws {
        let channel = ScriptedDesktop()
        let image = try XCTUnwrap(UIImage(data: channel.jpeg().data))
        let player = VideoPlayback(decoder: TestVideoDecoder(image: image))
        let (packets, sink) = AsyncThrowingStream<MediaPacket, Error>.makeStream()
        var displayed = false
        channel.onStream = { kind, _ in
            XCTAssertEqual(kind, .video)
            var parser = VideoParser()
            try parser.append(self.record(1, 1, [7]) + self.record(0, 2),
                              now: ProcessInfo.processInfo.systemUptime) { sink.yield(.video($0)) }
            return MediaStream(packets: packets) { sink.finish() }
        }
        var acknowledgements: [UInt32] = []
        channel.onFeedback = { receipt in
            XCTAssertTrue(displayed)
            XCTAssertEqual(receipt.stream, 0x80abcdff)
            XCTAssertEqual(receipt.body["queue"] as? Int, 0)
            acknowledgements.append(receipt.sequence)
            player.stop()
        }
        try await player.play(channel, checkLayout: false) { frame, hardware in
            XCTAssertTrue(frame === image)
            XCTAssertTrue(hardware)
            displayed = true
        }
        XCTAssertEqual(acknowledgements, [2])
    }
}
