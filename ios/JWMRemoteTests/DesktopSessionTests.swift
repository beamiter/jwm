import UIKit
import XCTest
@testable import JWMRemote

/// Request N starts only after DesktopSession has processed response N−1.
/// Use these boundaries instead of sleeping or relying on screen rendering.
@MainActor
private final class ScriptedDesktop: DesktopChannel {
    var onFrame: (Int) throws -> JWMFrame? = { _ in nil }
    var onInput: (RemoteInput) throws -> Void = { _ in }
    let disconnected = XCTestExpectation(description: "desktop disconnected")
    private(set) var revisions: [UInt32] = []
    private(set) var inputs: [RemoteInput] = []
    private(set) var disconnects = 0
    private(set) var layouts: [Bool] = []
    private(set) var details: [Bool] = []
    private(set) var inputScreens: [Int?] = []

    func frame(revision: UInt32, detail: Bool, dataSaver: Bool, checkLayout: Bool) async throws -> JWMFrame? {
        revisions.append(revision)
        layouts.append(checkLayout)
        details.append(detail)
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

    func session(control: Bool = true, multiple: Bool = false) throws -> DesktopSession {
        let layout = multiple ? """
            {"schema_version":1,"width":8,"height":8,"monitors":[
              {"name":"A","origin":[0,0],"size":[4,8],"primary":true},
              {"name":"B","origin":[4,0],"size":[4,8]}]}
            """ : "null"
        let grant = try JWMGrant.decode(Data("""
            {"token":"test-grant","allow_input":\(control),"services":{"clipboard":true},
             "zoom_detail":true,"layout":\(layout)}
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
        let confirmed = expectation(description: "second text acknowledged")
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
            default:
                confirmed.fulfill()
                session.pause()
            }
            return nil
        }
        session.resume()
        await fulfillment(of: [confirmed], timeout: 4)
        XCTAssertEqual(channel.inputs, [.text("first"), .text("second")])
        XCTAssertEqual(session.draft, "next")
        XCTAssertFalse(session.unconfirmedText)
    }
}
