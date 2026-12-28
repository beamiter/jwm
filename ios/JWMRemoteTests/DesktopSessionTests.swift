import UIKit
import XCTest
@testable import JWMRemote

/// Request N starts only after DesktopSession has processed response N−1.
/// Use these boundaries instead of sleeping or relying on screen rendering.
@MainActor
private final class ScriptedDesktop: DesktopChannel {
    var onFrame: (Int) throws -> JWMFrame? = { _ in nil }
    var onInput: (RemoteInput) -> Void = { _ in }
    let disconnected = XCTestExpectation(description: "desktop disconnected")
    private(set) var revisions: [UInt32] = []
    private(set) var inputs: [RemoteInput] = []
    private(set) var disconnects = 0

    func frame(revision: UInt32, detail: Bool, dataSaver: Bool) async throws -> JWMFrame? {
        revisions.append(revision)
        return try onFrame(revisions.count)
    }

    func input(_ action: RemoteInput) async throws {
        inputs.append(action)
        onInput(action)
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

    func session(control: Bool = true) throws -> DesktopSession {
        let grant = try JWMGrant.decode(Data("""
            {"token":"test-grant","allow_input":\(control),"services":{"clipboard":true}}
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
}
