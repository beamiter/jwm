import UIKit
import XCTest
@testable import JWMRemote

final class KeyboardFieldTests: XCTestCase {
    @MainActor
    private func withField(draft: String? = nil, test: (KeyboardField) -> Void) throws -> [KeyboardField.Input] {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let previous = scene.keyWindow
        let window = UIWindow(windowScene: scene)
        let controller = UIViewController()
        window.rootViewController = controller
        window.makeKeyAndVisible()
        var events: [KeyboardField.Input] = []
        let field = KeyboardField(draft: draft) { events.append($0) }
        field.frame = CGRect(x: 0, y: 80, width: 300, height: 44)
        controller.view.addSubview(field)
        XCTAssertTrue(field.isFirstResponder)
        test(field)
        field.detach()
        window.isHidden = true
        previous?.makeKey()
        return events
    }

    @MainActor
    func testPinyinStaysLocalUntilUnmarkedAndIdenticalCommitsRemainDistinct() async throws {
        let events = try withField { field in
            for _ in 0..<2 {
                field.setMarkedText("nihao", selectedRange: NSRange(location: 5, length: 0))
                XCTAssertFalse(field.textFieldShouldReturn(field))
                field.setMarkedText("你好", selectedRange: NSRange(location: 2, length: 0))
                field.unmarkText()
                field.sendActions(for: .editingChanged)
                XCTAssertEqual(field.text, "")
            }
        }
        let once: [KeyboardField.Input] = [.composing(true), .composing(false), .live("你好")]
        XCTAssertEqual(events, once + once)
    }

    @MainActor
    func testDirectEnglishDeletionReturnAndDismissal() async throws {
        let events = try withField { field in
            field.insertText("A")
            field.insertText(" ")
            field.deleteBackward()
            XCTAssertFalse(field.textFieldShouldReturn(field))
            XCTAssertTrue(field.isFirstResponder)
            field.setMarkedText("ping", selectedRange: NSRange(location: 4, length: 0))
            field.deleteBackward()
        }
        // UIKit may end the marked range on deletion. Either way the
        // deletion edits only the IME buffer, never the remote document.
        XCTAssertEqual(Array(events.prefix(5)), [.live("A"), .live(" "), .key("Backspace"),
                                                .key("Enter"), .composing(true)])
        let remaining = Array(events.dropFirst(5))
        XCTAssertTrue(remaining.isEmpty || remaining == [.composing(false)])
    }

    @MainActor
    func testDismissingDirectInputDiscardsMarkedPinyin() async throws {
        let events = try withField { field in
            field.setMarkedText("nihao", selectedRange: NSRange(location: 5, length: 0))
            XCTAssertNotNil(field.markedTextRange)
            field.detach()
            XCTAssertFalse(field.isFirstResponder)
            XCTAssertTrue(field.text?.isEmpty ?? true)
        }
        XCTAssertEqual(events, [.composing(true)])
    }

    @MainActor
    func testDraftKeepsOnlyCommittedTextAcrossFrameUpdatesAndResignation() async throws {
        let events = try withField(draft: "") { field in
            field.insertText("JWM")
            XCTAssertFalse(field.textFieldShouldReturn(field))
            field.setMarkedText("zhong", selectedRange: NSRange(location: 5, length: 0))
            field.updateDraft("JWM")
            XCTAssertNotNil(field.markedTextRange)
            XCTAssertFalse(field.textFieldShouldReturn(field))
            XCTAssertTrue(field.resignFirstResponder())
            XCTAssertEqual(field.text, "JWM")
        }
        XCTAssertEqual(events, [.draft("JWM"), .submit, .composing(true), .composing(false)])
    }

    @MainActor
    func testRejectsMultilinePasteAsOneOperation() async throws {
        let events = try withField { field in
            XCTAssertFalse(field.textField(field, shouldChangeCharactersIn: NSRange(location: 0, length: 0),
                                           replacementString: "你好\nworld"))
        }
        XCTAssertEqual(events, [.invalidPaste])
    }
}
