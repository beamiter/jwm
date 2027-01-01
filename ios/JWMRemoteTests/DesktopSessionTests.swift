import UIKit
import XCTest
@testable import JWMRemote

/// Request N starts only after DesktopSession has processed response N−1.
/// Use these boundaries instead of sleeping or relying on screen rendering.
@MainActor
final class ScriptedDesktop: DesktopChannel {
    var onFrame: (Int) throws -> JWMFrame? = { _ in nil }
    var onInput: (RemoteInput) throws -> Void = { _ in }
    var onStream: (StreamKind, Bool) throws -> MediaStream = { _, _ in
        XCTFail("Unexpected media request")
        throw JWMError.invalidResponse
    }
    var onFeedback: (VideoReceipt) throws -> Void = { _ in XCTFail("Unexpected feedback") }

    func openStream(_ kind: StreamKind, checkLayout: Bool) throws -> MediaStream {
        try onStream(kind, checkLayout)
    }

    func feedback(_ receipt: VideoReceipt) async throws { try onFeedback(receipt) }

    func files(_ body: [String: Any]) async throws -> Data {
        XCTFail("Unexpected file request")
        throw JWMError.invalidResponse
    }

    let disconnected = XCTestExpectation(description: "desktop disconnected")
    private(set) var revisions: [UInt32] = []
    private(set) var inputs: [RemoteInput] = []
    private(set) var disconnects = 0
    private(set) var layouts: [Bool] = []
    private(set) var details: [Bool] = []
    private(set) var readings: [Bool] = []
    private(set) var inputScreens: [Int?] = []

    func frame(revision: UInt32, detail: Bool, dataSaver: Bool, checkLayout: Bool,
               reading: Bool) async throws -> JWMFrame? {
        revisions.append(revision)
        layouts.append(checkLayout)
        details.append(detail)
        readings.append(reading)
        return try onFrame(revisions.count)
    }

    func input(_ action: RemoteInput, monitor: JWMMonitor?) async throws {
        inputs.append(action)
        inputScreens.append(monitor?.id)
        try onInput(action)
    }

    func readClipboard() async throws -> String {
        XCTFail("Unexpected clipboard read")
        return ""
    }

    func writeClipboard(_ text: String) async throws {
        XCTFail("Unexpected clipboard write")
    }

    func disconnect() async {
        disconnects += 1
        disconnected.fulfill()
    }

    func session(control: Bool = true, multiple: Bool = false, media: Bool = false) throws -> DesktopSession {
        let layout = multiple ? """
            {"schema_version":1,"width":8,"height":8,"monitors":[
              {"name":"A","origin":[0,0],"size":[4,8],"primary":true},
              {"name":"B","origin":[4,0],"size":[4,8]}]}
            """ : "null"
        let codec = media ? "avc1.42C02A" : ""
        let grant = try JWMGrant.decode(Data("""
            {"token":"test-grant","allow_input":\(control),"video":"\(codec)",
             "unicode_input":\(control),"text_limit":128,
             "services":{"clipboard":true,"audio":\(media),"files":\(media)},
             "zoom_detail":true,"cursorless_reading":true,"layout":\(layout)}
            """.utf8))
        return DesktopSession(client: self, grant: grant, host: "desktop.invalid")
    }

    func jpeg() -> JWMFrame {
        let size = CGSize(width: 8, height: 8)
        let data = UIGraphicsImageRenderer(size: size).jpegData(withCompressionQuality: 0.8) { context in
            UIColor.black.setFill()
            context.fill(CGRect(origin: .zero, size: size))
        }
        return JWMFrame(data: data, revision: 42)
    }
}

final class DesktopSessionTests: XCTestCase {
    @MainActor
    func testNoContentBeforeFirstJPEGDoesNotEnableInputOrAdvanceRevision() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let acknowledged = expectation(description: "first frame acknowledged")
        channel.onFrame = { [weak session] request in
            switch request {
            case 1: return nil
            case 2:
                XCTAssertEqual(session?.ready, false)
                session?.send(.key("Tab"))
                session?.sendLiveText("a")
                return frame
            case 3: acknowledged.fulfill()
            default: break
            }
            return nil
        }
        session.resume()
        await fulfillment(of: [acknowledged], timeout: 3)
        XCTAssertEqual(Array(channel.revisions.prefix(3)), [0, 0, 42])
        XCTAssertTrue(session.canSend)
        XCTAssertTrue(channel.inputs.isEmpty)
    }

    @MainActor
    func testReadingRequestsCleanFramesAndForwardsOnlyWheelInput() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let restored = expectation(description: "restored cursor")
        let wheel = expectation(description: "wheel")
        let scroll = RemoteInput.scroll(x: 0.25, y: 0.5, dy: -2)
        channel.onInput = { action in
            XCTAssertEqual(action, scroll)
            wheel.fulfill()
        }
        channel.onFrame = { [weak session] request in
            switch request {
            case 1: return frame
            case 2:
                session?.reading = true
                session?.send(.tap(x: 0.25, y: 0.5))
                session?.send(.key("Tab"))
                session?.sendLiveText("a")
                session?.send(scroll)
            case 3: session?.reading = false
            case 4: restored.fulfill()
            default: break
            }
            return nil
        }
        session.resume()
        await fulfillment(of: [wheel, restored], timeout: 3)
        XCTAssertEqual(Array(channel.readings.prefix(4)), [false, false, true, false])
        XCTAssertEqual(channel.inputs, [scroll])
        XCTAssertTrue(session.ready)
    }

    @MainActor
    func testDamagedFrameClearsPictureAndForcesFullRefresh() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let retried = expectation(description: "request after damaged JPEG")
        channel.onFrame = { request in
            switch request {
            case 1: return frame
            case 2: return JWMFrame(data: Data([0xff, 0xd8]), revision: 43)
            case 3: retried.fulfill()
            default: break
            }
            return nil
        }
        session.resume()
        await fulfillment(of: [retried], timeout: 3)
        XCTAssertEqual(Array(channel.revisions.prefix(3)), [0, 42, 0])
        XCTAssertNil(session.image)
        XCTAssertFalse(session.canSend)
    }

    @MainActor
    func testViewOnlyBlocksActionsAndExpiredGrantDisconnectsOnce() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session(control: false)
        defer { session.stop() }
        let frame = channel.jpeg()
        channel.onFrame = { [weak session] request in
            if request == 1 { return frame }
            if request == 2 {
                XCTAssertEqual(session?.ready, true)
                XCTAssertEqual(session?.canSend, false)
                session?.send(.tap(x: 0.5, y: 0.5))
                session?.sendLiveText("a")
                session?.clipboard(fromDesktop: true)
                return nil
            }
            throw JWMError.http(401)
        }
        session.resume()
        await fulfillment(of: [channel.disconnected], timeout: 3)
        session.stop()
        session.resume()
        XCTAssertNotNil(session.ended)
        XCTAssertNil(session.image)
        XCTAssertTrue(channel.inputs.isEmpty)
        XCTAssertEqual(channel.disconnects, 1)
    }

    @MainActor
    func testPauseDuringDragDropsQueuedEventsAndReleasesButton() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let ready = expectation(description: "desktop ready")
        let released = expectation(description: "mouse button released")
        channel.onFrame = { request in
            if request == 2 { ready.fulfill() }
            return request == 1 ? frame : nil
        }
        let down = RemoteInput.down(x: 0.1, y: 0.2)
        channel.onInput = { [weak session] action in
            if action == down { session?.pause() }
            if action == .release { released.fulfill() }
        }
        session.resume()
        await fulfillment(of: [ready], timeout: 3)
        session.send(down)
        session.send(.move(x: 0.2, y: 0.3))
        session.sendLiveText("你好")
        session.send(.key("Tab"))
        await fulfillment(of: [released], timeout: 3)
        XCTAssertEqual(channel.inputs, [down, .release])
        XCTAssertNil(session.image)
        XCTAssertFalse(session.canSend)
    }

    @MainActor
    func testSwitchDropsOldFrameAndLayoutConflictRestoresDesktop() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session(control: false, multiple: true)
        defer { session.stop() }
        let screen = try XCTUnwrap(session.monitors.last)
        let frame = channel.jpeg()
        let restored = expectation(description: "whole desktop ready")
        channel.onFrame = { [weak session] request in
            switch request {
            case 1: return frame
            case 2:
                session?.selectMonitor(screen)
                XCTAssertNil(session?.image)
                return JWMFrame(data: frame.data, revision: 99)
            case 3:
                XCTAssertNil(session?.image)
                return frame
            case 4:
                let size = try XCTUnwrap(session?.image?.size)
                XCTAssertEqual(size.width * 2, size.height)
                XCTAssertFalse(session?.canSend == true)
                throw JWMError.http(409)
            case 5:
                XCTAssertNil(session?.image)
                XCTAssertNil(session?.monitor)
                XCTAssertEqual(session?.monitors.count, 0)
                return frame
            case 6: restored.fulfill()
            default: break
            }
            return nil
        }
        session.resume()
        await fulfillment(of: [restored], timeout: 4)
        XCTAssertEqual(Array(channel.revisions.prefix(6)), [0, 42, 0, 42, 0, 42])
        XCTAssertEqual(Array(channel.layouts.prefix(6)), [true, true, true, true, false, false])
        XCTAssertEqual(Array(channel.details.prefix(6)), [false, false, true, true, false, false])
        XCTAssertEqual(session.image?.size.width, session.image?.size.height)
        XCTAssertTrue(session.ready)
    }

    @MainActor
    func testStaleCroppedInputDropsQueuedKeysAndResetsCoordinates() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session(multiple: true)
        defer { session.stop() }
        let screen = try XCTUnwrap(session.monitors.last)
        let frame = channel.jpeg()
        let ready = expectation(description: "new layout accepted")
        channel.onFrame = { [weak session] request in
            switch request {
            case 1: return frame
            case 2: session?.selectMonitor(screen)
            case 3: return frame
            case 4:
                session?.send(.tap(x: 0.5, y: 0.5))
                session?.send(.key("Enter"))
            default:
                if session?.monitors.isEmpty == true {
                    if session?.ready == true {
                        ready.fulfill()
                        session?.pause()
                    } else {
                        return frame
                    }
                }
            }
            return nil
        }
        channel.onInput = { _ in throw JWMError.http(409) }
        session.resume()
        await fulfillment(of: [ready], timeout: 4)
        XCTAssertEqual(channel.inputScreens, [screen.id])
        XCTAssertEqual(channel.inputs, [.tap(x: 0.5, y: 0.5)])
        XCTAssertNil(session.monitor)
    }

    @MainActor
    func testLiveTextBatchesWithinEachInputPathAndKeepsDraftAcknowledgementSeparate() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let sent = expectation(description: "ordered input drained")
        let prefix = String(repeating: "𠀀", count: 127)
        channel.onFrame = { [weak session] request in
            if request == 1 { return frame }
            guard request == 2, let session else { return nil }
            session.draft = "你好"
            session.sendLiveText("bad\npaste")
            session.sendLiveText(prefix + "太长")
            session.sendLiveText("a")
            session.sendLiveText("B ")
            session.sendLiveText(prefix)
            session.sendLiveText("字")
            session.sendLiveText("你")
            session.sendLiveText("好")
            XCTAssertFalse(session.textPending)
            session.send(.text(session.draft))
            session.sendLiveText("中")
            session.send(.key("Backspace"))
            session.sendLiveText("文")
            session.send(.key("Enter"))
            return nil
        }
        channel.onInput = { [weak session] action in
            // The identical live commit must not acknowledge the queued draft.
            if action == .text("你好") {
                XCTAssertEqual(session?.draft, "你好")
                XCTAssertEqual(session?.textPending, true)
            }
            if action == .key("Enter") { sent.fulfill() }
        }
        session.resume()
        await fulfillment(of: [sent], timeout: 3)
        XCTAssertEqual(channel.inputs, [.text("aB "), .text(prefix + "字"), .text("你好"), .text("你好"),
                                        .text("中"), .key("Backspace"), .text("文"), .key("Enter")])
        XCTAssertFalse(session.textPending)
        XCTAssertEqual(session.draft, "")
    }

    @MainActor
    func testFailedLiveInputDropsBacklogAndDoesNotReplayOrTouchDraft() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let recovered = expectation(description: "new input after refresh")
        channel.onFrame = { [weak session, weak channel] request in
            guard let session, let channel else { return nil }
            if !session.ready { return frame }
            if request == 2 {
                session.draft = "中文"
                session.sendLiveText("中文")
                session.send(.key("Enter"))
                session.sendLiveText("stale")
            } else if channel.inputs.count == 1 {
                session.send(.key("Tab"))
            }
            return nil
        }
        channel.onInput = { action in
            if action == .text("中文") { throw URLError(.networkConnectionLost) }
            if action == .key("Tab") { recovered.fulfill() }
        }
        session.resume()
        await fulfillment(of: [recovered], timeout: 4)
        XCTAssertEqual(channel.inputs, [.text("中文"), .key("Tab")])
        XCTAssertEqual(session.draft, "中文")
        XCTAssertFalse(session.textPending)
        XCTAssertFalse(session.unconfirmedText)
    }

    @MainActor
    func testInterruptedTextRemainsDraftAndDoesNotReplayOnRecovery() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let recovered = expectation(description: "reconnected")
        let text = "测试"
        channel.onFrame = { [weak session] request in
            if request == 1 { return frame }
            if request == 2 {
                session?.draft = text
                session?.send(.text(text))
                session?.send(.text(text))
                XCTAssertTrue(session?.textPending == true)
            } else if session?.unconfirmedText == true {
                if session?.ready == false { return frame }
                recovered.fulfill()
                session?.pause()
            }
            return nil
        }
        channel.onInput = { _ in throw URLError(.networkConnectionLost) }
        session.resume()
        await fulfillment(of: [recovered], timeout: 4)
        XCTAssertEqual(channel.inputs, [.text(text)])
        XCTAssertFalse(session.textPending)
        XCTAssertEqual(session.draft, text)
    }

    @MainActor
    func testConfirmedTextClearsOnlyTheSubmittedDraft() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session()
        defer { session.stop() }
        let frame = channel.jpeg()
        let confirmed = expectation(description: "third text acknowledged")
        channel.onFrame = { [weak session, weak channel] request in
            if request == 1 { return frame }
            guard let session, let channel, !session.textPending else { return nil }
            switch channel.inputs.count {
            case 0:
                session.draft = "first"
                session.send(.text(session.draft))
            case 1:
                XCTAssertEqual(session.draft, "")
                session.draft = "second"
                session.send(.text(session.draft))
                session.draft = "next"
            case 2:
                XCTAssertEqual(session.draft, "next")
                session.send(.text(session.draft))
                session.composingDraft = true
            default:
                XCTAssertTrue(session.composingDraft)
                confirmed.fulfill()
                session.pause()
            }
            return nil
        }
        session.resume()
        await fulfillment(of: [confirmed], timeout: 4)
        XCTAssertEqual(channel.inputs, [.text("first"), .text("second"), .text("next")])
        XCTAssertEqual(session.draft, "next")
        XCTAssertFalse(session.unconfirmedText)
    }

    @MainActor
    func testVideoRequiresFirstJPEGAndZoomRestartsFullDetail() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session(control: false, multiple: true, media: true)
        defer { session.stop() }
        let jpeg = channel.jpeg()
        let started = expectation(description: "video started")
        let canceled = expectation(description: "video canceled")
        let detail = expectation(description: "detail JPEG requested")
        channel.onFrame = { request in
            if request == 1 { return jpeg }
            if request == 2 { detail.fulfill() }
            return nil
        }
        channel.onStream = { [weak session] kind, layout in
            XCTAssertEqual(kind, .video)
            XCTAssertTrue(layout)
            XCTAssertTrue(session?.ready == true)
            XCTAssertFalse(session?.canSend == true)
            let (packets, sink) = AsyncThrowingStream<MediaPacket, Error>.makeStream()
            started.fulfill()
            return MediaStream(packets: packets) { sink.finish(); canceled.fulfill() }
        }
        session.resume()
        await fulfillment(of: [started], timeout: 3)
        XCTAssertFalse(session.grant.audio)
        XCTAssertFalse(session.grant.files)
        session.setAudio(true)
        XCTAssertFalse(session.audioEnabled)
        session.zoom = 2
        await fulfillment(of: [canceled, detail], timeout: 3)
        XCTAssertTrue(session.prefersVideo)
        XCTAssertEqual(Array(channel.revisions.prefix(2)), [0, 0])
        XCTAssertEqual(Array(channel.details.prefix(2)), [false, true])
    }

    @MainActor
    func testVideoDecodeFailureDisablesInputUntilNextJPEG() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session(media: true)
        defer { session.stop() }
        let jpeg = channel.jpeg()
        let recovered = expectation(description: "JPEG restored")
        channel.onFrame = { [weak session] request in
            if request == 1 { return jpeg }
            if request == 2 {
                XCTAssertFalse(session?.ready == true)
                session?.send(.key("Tab"))
                return jpeg
            }
            if request == 3 { recovered.fulfill() }
            return nil
        }
        channel.onStream = { _, _ in
            let (packets, sink) = AsyncThrowingStream<MediaPacket, Error>.makeStream()
            let broken = VideoRecord(stream: 3, sequence: 1, captureMS: 0, kind: .key,
                                     payload: Data([0xff]), received: ProcessInfo.processInfo.systemUptime,
                                     transferMS: 0)
            sink.yield(.video(broken))
            return MediaStream(packets: packets) { sink.finish() }
        }
        session.resume()
        await fulfillment(of: [recovered], timeout: 3)
        XCTAssertTrue(session.canSend)
        XCTAssertTrue(channel.inputs.isEmpty)
        XCTAssertFalse(session.prefersVideo)
        XCTAssertEqual(Array(channel.revisions.prefix(3)), [0, 0, 42])
    }

    @MainActor
    func testAudioIsOptInAndPauseClosesBothStreams() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session(media: true)
        defer { session.stop() }
        let jpeg = channel.jpeg()
        let video = expectation(description: "video started")
        let audio = expectation(description: "audio started")
        let closed = expectation(description: "both streams canceled")
        closed.expectedFulfillmentCount = 2
        channel.onFrame = { _ in jpeg }
        channel.onStream = { kind, _ in
            let (packets, sink) = AsyncThrowingStream<MediaPacket, Error>.makeStream()
            (kind == .audio ? audio : video).fulfill()
            return MediaStream(packets: packets) { sink.finish(); closed.fulfill() }
        }
        session.setAudio(true)
        XCTAssertFalse(session.audioEnabled)
        session.resume()
        await fulfillment(of: [video], timeout: 3)
        XCTAssertFalse(session.audioEnabled)
        session.setAudio(true)
        session.setAudio(true)
        await fulfillment(of: [audio], timeout: 3)
        XCTAssertTrue(session.audioEnabled)
        session.pause()
        await fulfillment(of: [closed], timeout: 3)
        XCTAssertFalse(session.audioEnabled)
        XCTAssertNil(session.image)
    }

    @MainActor
    func testRevokedVideoEndsSessionInsteadOfRetrying() async throws {
        let channel = ScriptedDesktop()
        let session = try channel.session(media: true)
        defer { session.stop() }
        let jpeg = channel.jpeg()
        channel.onFrame = { _ in jpeg }
        channel.onStream = { _, _ in throw JWMError.http(401) }
        session.resume()
        await fulfillment(of: [channel.disconnected], timeout: 3)
        XCTAssertEqual(channel.revisions, [0])
        XCTAssertNotNil(session.ended)
        XCTAssertFalse(session.canSend)
    }
}
