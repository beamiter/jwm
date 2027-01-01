import Foundation
import XCTest
@testable import JWMRemote

final class DesktopGestureTests: XCTestCase {
    private let target = CGPoint(x: 0.25, y: 0.75)

    private func pair(_ dy: CGFloat = 0, dx: CGFloat = 0, span: CGFloat = 80) -> TouchPair {
        TouchPair(a: CGPoint(x: dx - span / 2, y: dy), b: CGPoint(x: dx + span / 2, y: dy))
    }

    func testScrollStartsEarlyLocksAxisAndReversesFromPeak() {
        var gesture = TwoFingerGesture(initial: pair(), scrollTarget: target, horizontalScroll: true)
        XCTAssertEqual(gesture.move(pair(-7, dx: 1, span: 86)), [])
        XCTAssertEqual(gesture.move(pair(-14, dx: 2, span: 92)), [.scroll(x: 0.25, y: 0.75, dy: 1)])
        XCTAssertEqual(gesture.move(pair(-32, dx: 28, span: 126)), [])
        XCTAssertEqual(gesture.move(pair(-41, dx: 54, span: 140)), [.scroll(x: 0.25, y: 0.75, dy: 1)])
        XCTAssertEqual(gesture.move(pair(-34, dx: 60, span: 130)), [])
        XCTAssertEqual(gesture.move(pair(-27, dx: 62, span: 120)), [.scroll(x: 0.25, y: 0.75, dy: -1)])
        XCTAssertEqual(gesture.mode, .vertical)
    }

    func testHorizontalBatchesKeepDistanceAndRequireHostSupport() {
        var gesture = TwoFingerGesture(initial: pair(), scrollTarget: target, horizontalScroll: true)
        XCTAssertEqual(gesture.move(pair(4, dx: -210)), [
            .scroll(x: 0.25, y: 0.75, dx: 5), .scroll(x: 0.25, y: 0.75, dx: 3)
        ])
        XCTAssertEqual(gesture.move(pair(4, dx: -210)), [])
        XCTAssertEqual(gesture.move(pair(4, dx: -192)), [.scroll(x: 0.25, y: 0.75, dx: -1)])
        var legacy = TwoFingerGesture(initial: pair(), scrollTarget: target, horizontalScroll: false)
        XCTAssertEqual(legacy.move(pair(32, dx: 90)), [])
        XCTAssertEqual(legacy.mode, .pending)
    }

    func testParallelFingersAtDifferentSpeedsAndAnchoredPinch() {
        var swipe = TwoFingerGesture(initial: pair(), scrollTarget: target, horizontalScroll: true)
        // Fingers moved 3 and 27 points respectively in the same direction.
        XCTAssertEqual(swipe.move(pair(dx: 15, span: 104)), [.scroll(x: 0.25, y: 0.75, dx: -1)])
        var pinch = TwoFingerGesture(initial: pair(), scrollTarget: target, horizontalScroll: true)
        // A one-point drift of the anchored thumb is still a pinch.
        XCTAssertEqual(pinch.move(pair(dx: 13, span: 104)), [])
        XCTAssertEqual(pinch.mode, .pending)
        XCTAssertEqual(pinch.move(pair(dx: 15, span: 110)), [])
        XCTAssertEqual(pinch.mode, .pinching)
    }

    func testPinchAndViewOnlyNeverSendScroll() {
        var gesture = TwoFingerGesture(initial: pair(), scrollTarget: target, horizontalScroll: true)
        XCTAssertEqual(gesture.move(pair(14, dx: 22, span: 160)), [])
        XCTAssertEqual(gesture.mode, .pinching)
        XCTAssertEqual(gesture.move(pair(-100)), [])
        var view = TwoFingerGesture(initial: pair(), scrollTarget: nil, horizontalScroll: true)
        XCTAssertEqual(view.move(pair(-80)), [])
        XCTAssertEqual(view.move(pair(-80, span: 240)), [])
        XCTAssertEqual(view.mode, .pinching)
    }

    func testOnlyMatchingQueuedTicksCanMerge() {
        let tick = RemoteInput.scroll(x: 0, y: 1, dy: -1)
        XCTAssertEqual(tick.mergingScroll(.scroll(x: 0, y: 1, dy: -4)), .scroll(x: 0, y: 1, dy: -5))
        for action in [RemoteInput.scroll(x: 0, y: 1, dy: -5), .scroll(x: 1, y: 1, dy: -1),
                       .scroll(x: 0, y: 1, dy: 1), .scroll(x: 0, y: 1, dx: -1), .key("Tab")] {
            XCTAssertNil(tick.mergingScroll(action))
        }
    }

    func testSwipeUsesOnlyConfiguredAndAdvertisedActions() throws {
        func grant(_ control: Bool) throws -> JWMGrant {
            try JWMGrant.decode(Data("""
              {"token":"test","allow_input":\(control),"horizontal_scroll":true,
               "jwm_shortcuts":[{"title":"常用","items":[{"id":"next_tag","label":"下一区"}]}],
               "jwm_swipes":{"threshold":60,"bindings":[
                 {"fingers":3,"direction":"left","action":"next_tag"},
                 {"fingers":3,"direction":"up","action":"unknown"}]}}
              """.utf8))
        }
        let view = try grant(false)
        XCTAssertFalse(view.horizontalScroll)
        XCTAssertNil(view.swipes)
        let desktop = try grant(true)
        XCTAssertTrue(desktop.horizontalScroll)
        let swipes = try XCTUnwrap(desktop.swipes)
        XCTAssertEqual(swipes.choices.count, 1)
        let left = CGPoint(x: -61, y: 2)
        XCTAssertEqual(swipes.choice(for: [left, left, left])?.action, "next_tag")
        XCTAssertNil(swipes.choice(for: [left, left, left, left]))
        XCTAssertNil(swipes.choice(for: [CGPoint(x: -120, y: 0), left, .zero]))
        for p in [CGPoint(x: -80, y: 74), CGPoint(x: -45, y: 0), CGPoint(x: 0, y: -90), .zero] {
            XCTAssertNil(swipes.choice(for: [p, p, p]))
        }
    }
}
