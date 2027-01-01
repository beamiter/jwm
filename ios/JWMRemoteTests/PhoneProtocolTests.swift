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
        let horizontal = try RemoteInput.scroll(x: 0, y: 1, dx: 3).payload()
        XCTAssertEqual(Set(horizontal.keys), ["type", "x", "y", "dx"])
        XCTAssertEqual(horizontal["dx"] as? Int, 3)
        XCTAssertThrowsError(try RemoteInput.scroll(x: 0, y: 1, dx: -6).payload())
        XCTAssertThrowsError(try RemoteInput.scroll(x: 0, y: 1, dx: 1, dy: -1).payload())
        let legacy = try grant(layout: NSNull())
        let origin = try XCTUnwrap(URL(string: "https://desktop.invalid"))
        XCTAssertThrowsError(try legacy.inputRequest(origin: origin, action: .scroll(x: 0, y: 1, dx: 1), monitor: nil))
        XCTAssertEqual(try RemoteInput.release.payload() as? [String: String], ["type": "release"])
        XCTAssertEqual(try RemoteInput.jwm("app_launcher").payload()["action"] as? String, "app_launcher")
        XCTAssertThrowsError(try RemoteInput.scroll(x: 0, y: 1, dy: 0).payload())
        XCTAssertThrowsError(try RemoteInput.scroll(x: 0, y: 1, dy: 6).payload())
        XCTAssertThrowsError(try RemoteInput.move(x: .nan, y: 0).payload())
        XCTAssertThrowsError(try RemoteInput.tap(x: 0.1, y: 1.01).payload())
    }

    func testTextRequestsHonorControlUnicodeAndScalarLimits() throws {
        let origin = try PhoneAddress.parse("https://desktop.invalid").origin
        let control = try JWMGrant.decode(Data("""
            {"token":"test-grant","allow_input":true,"unicode_input":true,"text_limit":128}
            """.utf8))
        func request(_ grant: JWMGrant, _ text: String) throws -> URLRequest {
            try grant.inputRequest(origin: origin, action: .text(text), monitor: nil)
        }
        let text = "Hi，你好 " + String(repeating: "𠀀", count: 122)
        let input = try request(control, text)
        XCTAssertEqual(input.url?.path, "/input")
        XCTAssertEqual(try JSONDecoder().decode([String: String].self, from: XCTUnwrap(input.httpBody)),
                       ["type": "text", "text": text])
        for invalid in ["", text + "x", String(repeating: "e\u{301}", count: 65),
                        "a\nb", "\t", "\u{0}", "\u{7f}", "\u{9f}", "\u{61c}", "\u{200b}",
                        "\u{2028}", "\u{202e}", "\u{2060}", "\u{206f}", "\u{feff}", "\u{fffd}"] {
            XCTAssertThrowsError(try request(control, invalid))
        }
        let legacy = try grant(layout: NSNull())
        XCTAssertNoThrow(try request(legacy, String(repeating: " ", count: 32)))
        XCTAssertThrowsError(try request(legacy, String(repeating: "a", count: 33)))
        XCTAssertThrowsError(try request(legacy, "中文"))
        let view = try grant(layout: NSNull(), control: false)
        XCTAssertThrowsError(try request(view, "a"))
    }

    // Same offset and gap as scripts/test-remote-phone-browser.cjs.
    private var outputs: [[String: Any]] {
        [
            ["name": "Left", "origin": [0, 0], "size": [1120, 1600], "primary": true],
            ["name": "Right", "origin": [1120, 200], "size": [1440, 900]]
        ]
    }

    private var layout: [String: Any] {
        ["schema_version": 1, "width": 2560, "height": 1600, "monitors": outputs]
    }

    private func grant(layout: Any, control: Bool = true) throws -> JWMGrant {
        let data = try JSONSerialization.data(withJSONObject: [
            "token": "test-grant", "allow_input": control, "zoom_detail": true, "layout": layout
        ])
        return try JWMGrant.decode(data)
    }

    func testReadingRequestsCursorFreeFramesOnlyOnSupportingHosts() throws {
        let origin = try PhoneAddress.parse("https://desktop.invalid").origin
        for supported in [true, false] {
            let data = try JSONSerialization.data(withJSONObject: [
                "token": "test-grant", "allow_input": false, "cursorless_reading": supported
            ])
            let viewer = try JWMGrant.decode(data)
            for reading in [true, false] {
                let frame = try viewer.frameRequest(origin: origin, revision: 1, detail: false,
                                                    dataSaver: false, checkLayout: true, reading: reading)
                XCTAssertEqual(frame.value(forHTTPHeaderField: "X-JWM-Reading"),
                               reading && supported ? "1" : nil)
            }
        }
    }

    func testViewOnlyCanCropBothOverviewAndDetail() throws {
        let view = try grant(layout: layout, control: false)
        XCTAssertEqual(view.monitors.map(\.name), ["Left", "Right"])
        let left = try XCTUnwrap(view.monitors.first)
        let right = try XCTUnwrap(view.monitors.last)
        XCTAssertTrue(left.primary)
        XCTAssertFalse(right.primary)
        XCTAssertEqual(right.id, 1)
        XCTAssertEqual(right.normalizedBounds, CGRect(x: 0.4375, y: 0.125, width: 0.5625, height: 0.5625))
        XCTAssertEqual(right.pixelRect(in: CGSize(width: 1280, height: 800)),
                       CGRect(x: 560, y: 100, width: 720, height: 450))
        XCTAssertEqual(right.pixelRect(in: CGSize(width: 2560, height: 1600)),
                       CGRect(x: 1120, y: 200, width: 1440, height: 900))
        let odd = CGSize(width: 411, height: 257)
        let crop = right.pixelRect(in: odd)
        XCTAssertEqual(crop.integral, crop)
        XCTAssertEqual(crop.maxX, odd.width)
        XCTAssertEqual(crop.minX, left.pixelRect(in: odd).maxX)
        XCTAssertEqual(right.pixelRect(in: CGSize(width: 1, height: 1)), CGRect(x: 0, y: 0, width: 1, height: 1))
        XCTAssertEqual(right.pixelRect(in: .zero), .zero)
        let origin = try PhoneAddress.parse("https://desktop.invalid").origin
        XCTAssertThrowsError(try view.inputRequest(origin: origin, action: .key("Tab"), monitor: right))
    }

    func testInvalidOrUnknownLayoutFallsBackToWholeDesktop() throws {
        let origin = try PhoneAddress.parse("https://desktop.invalid").origin
        func check(_ metadata: Any) throws {
            let result = try grant(layout: metadata)
            XCTAssertTrue(result.monitors.isEmpty)
            let frame = try result.frameRequest(origin: origin, revision: 0, detail: false,
                                                dataSaver: false, checkLayout: true)
            XCTAssertNil(frame.value(forHTTPHeaderField: "X-JWM-Layout"))
        }
        try check(NSNull())
        try check("unsupported")
        try check(layout.merging(["schema_version": 2]) { _, new in new })
        try check(layout.merging(["width": 65536]) { _, new in new })
        try check(layout.merging(["monitors": [outputs[0]]]) { _, new in new })
        try check(layout.merging(["monitors": Array(repeating: outputs[0], count: 17)]) { _, new in new })
        let invalid: [[String: Any]] = [
            ["name": ""], ["origin": [-1, 0]], ["origin": [0.5, 1]], ["origin": [1121, 200]],
            ["origin": [0, 65535]], ["size": [1, 2]], ["size": [2]], ["size": [2, 2, 2]]
        ]
        for change in invalid {
            var broken = outputs
            broken[1].merge(change) { _, new in new }
            try check(layout.merging(["monitors": broken]) { _, new in new })
        }
    }

    func testMonitorInputUsesInclusiveRootCoordinatesAndLayoutChecks() throws {
        let origin = try PhoneAddress.parse("https://desktop.invalid").origin
        let control = try grant(layout: layout)
        let right = try XCTUnwrap(control.monitors.last)
        let frame = try control.frameRequest(origin: origin, revision: 0, detail: true,
                                             dataSaver: false, checkLayout: true)
        XCTAssertEqual(frame.value(forHTTPHeaderField: "X-JWM-Layout"), "1")
        XCTAssertEqual(frame.value(forHTTPHeaderField: "X-JWM-Frame"), "0")
        XCTAssertEqual(frame.value(forHTTPHeaderField: "X-JWM-Detail"), "1")
        let reset = try control.frameRequest(origin: origin, revision: 0, detail: false,
                                             dataSaver: false, checkLayout: false)
        XCTAssertNil(reset.value(forHTTPHeaderField: "X-JWM-Layout"))

        func input(_ action: RemoteInput) throws -> [String: Any] {
            let request = try control.inputRequest(origin: origin, action: action, monitor: right)
            XCTAssertEqual(request.value(forHTTPHeaderField: "X-JWM-Layout"), "1")
            let data = try XCTUnwrap(request.httpBody)
            return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        }
        let start = try input(.down(x: 0, y: 0))
        XCTAssertEqual(try XCTUnwrap(start["x"] as? Double), 1120.0 / 2559, accuracy: 1e-12)
        XCTAssertEqual(try XCTUnwrap(start["y"] as? Double), 200.0 / 1599, accuracy: 1e-12)
        let end = try input(.up(x: 1, y: 1))
        XCTAssertEqual(try XCTUnwrap(end["x"] as? Double), 1)
        XCTAssertEqual(try XCTUnwrap(end["y"] as? Double), 1099.0 / 1599, accuracy: 1e-12)
        let scroll = try input(.scroll(x: 0.5, y: 0.5, dy: -1))
        XCTAssertEqual(Set(scroll.keys), ["type", "x", "y", "dy"])
        XCTAssertEqual(try XCTUnwrap(scroll["x"] as? Double), 1839.5 / 2559, accuracy: 1e-12)
        XCTAssertEqual(try XCTUnwrap(scroll["y"] as? Double), 649.5 / 1599, accuracy: 1e-12)
        XCTAssertEqual(try input(.key("Tab"))["key"] as? String, "Tab")
        XCTAssertThrowsError(try RemoteInput.move(x: -0.1, y: 1).payload(monitor: right))
        let release = try control.inputRequest(origin: origin, action: .release, monitor: right)
        XCTAssertNil(release.value(forHTTPHeaderField: "X-JWM-Layout"))
        let whole = try control.inputRequest(origin: origin, action: .tap(x: 0, y: 0), monitor: nil)
        XCTAssertNil(whole.value(forHTTPHeaderField: "X-JWM-Layout"))
        let single = try grant(layout: NSNull())
        XCTAssertThrowsError(try single.inputRequest(origin: origin, action: .tap(x: 0, y: 0), monitor: right))
    }
}
