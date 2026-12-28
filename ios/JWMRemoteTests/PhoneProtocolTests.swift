import Foundation
import XCTest
@testable import JWMRemote

final class PhoneProtocolTests: XCTestCase {
    func testPairAndFrameRequestsMatchDesktopHTTPParser() throws {
        let address = try PhoneAddress.parse("https://relay.example.org:8443/connect")
        let pair = try JWMTransport.request(origin: address.origin, path: "/pair", body: ["pin": "01234567"])
        XCTAssertEqual(pair.url?.absoluteString, "https://relay.example.org:8443/pair")
        XCTAssertEqual(pair.httpMethod, "POST")
        XCTAssertEqual(pair.value(forHTTPHeaderField: "Origin"), address.origin.absoluteString)
        XCTAssertEqual(pair.value(forHTTPHeaderField: "Content-Type"), "application/json")
        XCTAssertNil(pair.value(forHTTPHeaderField: "Authorization"))
        let body = try JSONDecoder().decode([String: String].self, from: XCTUnwrap(pair.httpBody))
        XCTAssertEqual(body, ["pin": "01234567"])

        let frame = try JWMTransport.request(origin: address.origin, path: "/frame", token: "test-grant")
        XCTAssertEqual(frame.url?.path, "/frame")
        XCTAssertEqual(frame.value(forHTTPHeaderField: "Authorization"), "Bearer test-grant")
        XCTAssertEqual(frame.value(forHTTPHeaderField: "Content-Type"), "application/json")
        XCTAssertEqual(frame.httpBody?.count ?? 0, 0)
    }

    func testChallengeRequiresMachineBindingAndDesktopProtocol() throws {
        let machine = String(repeating: "a", count: 64)
        let nonce = String(repeating: "b", count: 64)
        func response(_ challenge: String) throws -> Data {
            try JSONSerialization.data(withJSONObject: [
                "machine": machine, "challenge": challenge, "enrolled": true, "adding": true,
                "browser_codes": true
            ])
        }
        let challenge = try JWMChallenge.decode(response("jwm-phone-v1:\(machine):\(nonce)"))
        XCTAssertTrue(challenge.addingBrowser)
        XCTAssertTrue(challenge.browserCodes)
        for invalid in ["jwm-phone-v1:\(nonce):\(machine)", "jwm-terminal-v1:\(machine):\(nonce)",
                        "jwm-phone-v1:\(machine):\(nonce.dropFirst())"] {
            XCTAssertThrowsError(try JWMChallenge.decode(response(invalid)))
        }
    }

    func testControlServicesRequireExplicitGrant() throws {
        func grant(allow: Bool) throws -> JWMGrant {
            let data = Data("""
                {
                  "token":"test-grant", "browser_id":"0123456789", "remembered":"home",
                  "allow_input":\(allow), "relayed":true, "unicode_input":true, "text_limit":128,
                  "services":{"clipboard":true}, "zoom_detail":true,
                  "jwm_shortcuts":[{"title":"常用","items":[{"id":"app_launcher","label":"启动器"}]}]
                }
                """.utf8)
            return try JWMGrant.decode(data)
        }
        let view = try grant(allow: false)
        XCTAssertTrue(view.zoomDetail)
        XCTAssertFalse(view.allowInput)
        XCTAssertFalse(view.unicodeInput)
        XCTAssertFalse(view.clipboard)
        XCTAssertTrue(view.shortcuts.isEmpty)

        let control = try grant(allow: true)
        XCTAssertEqual(control.browserID, "0123456789")
        XCTAssertEqual(control.textLimit, 128)
        XCTAssertTrue(control.unicodeInput)
        XCTAssertTrue(control.clipboard)
        XCTAssertEqual(control.shortcuts.first?.items.first?.id, "app_launcher")
    }

    func testInvalidGrantCannotBecomeAnAuthorizationHeader() throws {
        for token in ["", "bad token", "a\r\nOrigin: b", String(repeating: "x", count: 257)] {
            let data = try JSONSerialization.data(withJSONObject: ["token": token, "allow_input": true])
            XCTAssertThrowsError(try JWMGrant.decode(data))
        }
        XCTAssertThrowsError(try JWMGrant.decode(Data(#"{"token":"test-grant"}"#.utf8)))
    }

    func testRemoteInputPayloads() throws {
        let scroll = try RemoteInput.scroll(x: 0.5, y: 0.75, dy: -5).payload()
        XCTAssertEqual(scroll["type"] as? String, "scroll")
        XCTAssertEqual(scroll["dy"] as? Int, -5)
        XCTAssertEqual(try RemoteInput.release.payload() as? [String: String], ["type": "release"])
        XCTAssertEqual(try RemoteInput.jwm("app_launcher").payload()["action"] as? String, "app_launcher")
        XCTAssertThrowsError(try RemoteInput.scroll(x: 0, y: 1, dy: 0).payload())
        XCTAssertThrowsError(try RemoteInput.scroll(x: 0, y: 1, dy: 6).payload())
        XCTAssertThrowsError(try RemoteInput.move(x: .nan, y: 0).payload())
        XCTAssertThrowsError(try RemoteInput.tap(x: 0.1, y: 1.01).payload())
    }
}
