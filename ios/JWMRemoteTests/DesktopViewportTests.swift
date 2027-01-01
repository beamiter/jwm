import SwiftUI
import UIKit
import XCTest
@testable import JWMRemote

final class DesktopViewportTests: XCTestCase {
    private let bounds = CGRect(x: 0, y: 0, width: 300, height: 400)
    private let size = CGSize(width: 1280, height: 640)

    func testLetterboxIgnoresTapsButDragReleaseClampsToImageEdge() {
        let view = DesktopViewport(bounds: bounds, image: size, zoom: 1)
        XCTAssertEqual(view.frame, CGRect(x: 0, y: 125, width: 300, height: 150))
        let point = CGPoint(x: 150, y: 124)
        XCTAssertNil(view.normalized(point))
        XCTAssertEqual(view.normalized(point, clamped: true), CGPoint(x: 0.5, y: 0))
        XCTAssertEqual(view.normalized(CGPoint(x: 300, y: 275)), CGPoint(x: 1, y: 1))
    }

    func testZoomAndPanUseSameCoordinatesAcrossDetailFrames() throws {
        let focus = CGPoint(x: 0.8, y: 0.5)
        let view = DesktopViewport(bounds: bounds, image: size, zoom: 2, center: focus)
        let detail = DesktopViewport(bounds: bounds, image: CGSize(width: 2560, height: 1280),
                                     zoom: 2, center: focus)
        XCTAssertEqual(view.frame, CGRect(x: -300, y: 50, width: 600, height: 300))
        XCTAssertEqual(detail.frame, view.frame)
        let touch = CGPoint(x: 150, y: 125)
        let target = try XCTUnwrap(view.normalized(touch))
        XCTAssertEqual(target, CGPoint(x: 0.75, y: 0.25))
        XCTAssertEqual(detail.position(target), touch)
    }

    func testNoCoordinatesBeforeLayoutOrImage() {
        for view in [DesktopViewport(bounds: .zero, image: size, zoom: 1),
                     DesktopViewport(bounds: bounds, image: .zero, zoom: 1)] {
            XCTAssertNil(view.normalized(.zero, clamped: true))
            XCTAssertTrue(view.scrollArea(in: bounds).isEmpty)
        }
    }

    func testScrollAreaUsesOnlySpareSpaceBelowPortraitImage() {
        let view = DesktopViewport(bounds: bounds, image: size, zoom: 1)
        let area = view.scrollArea(in: bounds)
        XCTAssertEqual(area, CGRect(x: 10, y: 283, width: 280, height: 109))
        XCTAssertFalse(view.frame.intersects(area))
        XCTAssertTrue(DesktopViewport(bounds: bounds, image: size, zoom: 2).scrollArea(in: bounds).isEmpty)
        let wide = CGRect(x: 0, y: 0, width: 640, height: 320)
        let panorama = CGSize(width: 1280, height: 160)
        XCTAssertTrue(DesktopViewport(bounds: wide, image: panorama, zoom: 1).scrollArea(in: wide).isEmpty)
    }

    func testReadingFitAndMarginProjection() {
        let zoom = DesktopViewport.coverZoom(size: bounds.size, image: size)
        XCTAssertEqual(zoom, 400.0 / 150, accuracy: 0.00001)
        let filled = DesktopViewport(bounds: bounds, image: size, zoom: zoom)
        XCTAssertEqual(filled.frame.height, bounds.height, accuracy: 0.00001)
        let fit = DesktopViewport(bounds: bounds, image: size, zoom: 1)
        let margin = CGPoint(x: 225, y: 380)
        XCTAssertNil(fit.normalized(margin))
        XCTAssertEqual(fit.normalized(margin, reading: true), CGPoint(x: 0.75, y: 0.5))
        XCTAssertEqual(DesktopViewport.coverZoom(size: .zero, image: size), 1)
        XCTAssertEqual(DesktopViewport.coverZoom(size: size, image: size), 1)
        XCTAssertEqual(DesktopViewport.coverZoom(size: CGSize(width: 60, height: 600), image: size), 5)
    }

    @MainActor
    private func surface(_ pointer: TrackpadController, zoom: CGFloat = 1,
                         send: @escaping (RemoteInput) -> Void) -> DesktopSurface {
        let image = UIGraphicsImageRenderer(size: CGSize(width: 20, height: 10)).image { context in
            context.fill(CGRect(x: 0, y: 0, width: 20, height: 10))
        }
        return DesktopSurface(image: image, control: true, zoom: .constant(zoom),
                              trackpad: true, pointer: pointer, send: send)
    }

    @MainActor
    func testThumbScrollNeverClicksOrStartsADrag() async throws {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer) { sent.append($0) }
        view.trackpad = false
        view.thumbScrolling = true
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let start = CGPoint(x: 225, y: 360)
        let end = CGPoint(x: 225, y: 266)
        canvas.beginFinger(at: start)
        canvas.endFinger(at: start)
        canvas.beginFinger(at: start)
        try await Task.sleep(for: .milliseconds(600))
        canvas.endFinger(at: start)
        canvas.beginFinger(at: start)
        canvas.cancelGesture()
        canvas.endFinger(at: end)
        XCTAssertTrue(sent.isEmpty)

        canvas.beginFinger(at: start)
        canvas.moveFinger(to: end)
        canvas.endFinger(at: end)
        XCTAssertEqual(sent, [.scroll(x: 0.75, y: 0.5, dy: 3)])

        sent.removeAll()
        pointer.perform(.drag)
        canvas.beginFinger(at: start)
        canvas.moveFinger(to: end)
        canvas.endFinger(at: end)
        XCTAssertFalse(pointer.dragArmed)
        view.thumbScrolling = false
        canvas.update(view)
        canvas.beginFinger(at: start)
        canvas.moveFinger(to: end)
        canvas.endFinger(at: end)
        canvas.update(DesktopSurface(image: view.image, control: false, zoom: .constant(1),
                                     thumbScrolling: true, send: { sent.append($0) }))
        canvas.layoutIfNeeded()
        canvas.beginFinger(at: start)
        canvas.moveFinger(to: end)
        canvas.endFinger(at: end)
        XCTAssertTrue(sent.isEmpty)
    }

    @MainActor
    func testSteppingZoomAfterAPanDoesNotJumpBackToLastTap() {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        func direct(_ scale: CGFloat, panning: Bool = false) -> DesktopSurface {
            var view = surface(pointer, zoom: scale) { sent.append($0) }
            view.trackpad = false
            view.panMode = panning
            return view
        }
        let canvas = DesktopCanvas(direct(1))
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let start = CGPoint(x: 90, y: 200)
        canvas.beginFinger(at: start)
        canvas.endFinger(at: start)

        canvas.update(direct(2, panning: true))
        canvas.layoutIfNeeded()
        let center = CGPoint(x: bounds.midX, y: bounds.midY)
        // After zooming around x=0.3, move left by 120 of 600 pixels
        // to bring the middle of the desktop back to the center.
        let end = CGPoint(x: center.x - 120, y: center.y)
        canvas.beginFinger(at: center)
        canvas.moveFinger(to: end)
        canvas.endFinger(at: end)
        canvas.update(direct(2.5))
        canvas.layoutIfNeeded()
        canvas.beginFinger(at: center)
        canvas.endFinger(at: center)
        XCTAssertEqual(sent, [.tap(x: 0.3, y: 0.5), .tap(x: 0.5, y: 0.5)])
    }

    @MainActor
    func testPadButtonsTargetZoomedCrosshairOnceEvenAfterRedraw() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        let view = surface(pointer, zoom: 2) { sent.append($0) }
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        canvas.beginFinger(at: CGPoint(x: 10, y: 370))
        canvas.moveFinger(to: CGPoint(x: 85, y: 370))
        canvas.endFinger(at: CGPoint(x: 85, y: 370))
        pointer.perform(.left)
        pointer.perform(.double)
        pointer.perform(.right)
        pointer.perform(.scrollUp)
        pointer.perform(.scrollDown)
        canvas.update(view)
        canvas.layoutIfNeeded()
        XCTAssertEqual(sent, [
            .move(x: 0.625, y: 0.5), .tap(x: 0.625, y: 0.5), .double(x: 0.625, y: 0.5),
            .right(x: 0.625, y: 0.5), .scroll(x: 0.625, y: 0.5, dy: -1), .scroll(x: 0.625, y: 0.5, dy: 1)
        ])
    }

    @MainActor
    func testLocatorCancelsCleanlyAndCommitsOnlyOnLiftInside() {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var scale: CGFloat = 1
        let image = surface(pointer, send: { _ in }).image
        let canvas = DesktopCanvas(DesktopSurface(image: image, control: true,
            zoom: Binding(get: { scale }, set: { scale = $0 }), pointer: pointer, send: { sent.append($0) }))
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let key = CGRect(x: 60, y: 406, width: 48, height: 44)
        // The 264 x 132 thumbnail is centered below the picture.
        let right = CGPoint(x: 216, y: 320)
        let left = CGPoint(x: 84, y: 320)
        canvas.beginLocate(key: key)
        XCTAssertTrue(pointer.locating)
        XCTAssertFalse(canvas.stepView(dx: 0.1, dy: 0))
        canvas.moveLocator(to: left)
        canvas.moveLocator(to: CGPoint(x: key.midX, y: key.midY))
        canvas.finishLocate(commit: true)
        XCTAssertEqual(scale, 1)
        XCTAssertFalse(pointer.locating)
        canvas.beginLocate(key: key)
        canvas.moveLocator(to: right)
        XCTAssertEqual(scale, 1)
        canvas.finishLocate(commit: true)
        XCTAssertEqual(scale, 2.5)
        canvas.beginLocate(key: key)
        canvas.moveLocator(to: left)
        canvas.cancelGesture()
        canvas.finishLocate(commit: true)
        XCTAssertFalse(pointer.locating)
        XCTAssertTrue(sent.isEmpty)
        let center = CGPoint(x: bounds.midX, y: bounds.midY)
        canvas.beginFinger(at: center)
        canvas.endFinger(at: center)
        XCTAssertEqual(sent, [.tap(x: 0.75, y: 0.5)])
        XCTAssertTrue(canvas.stepView(dx: -0.1, dy: 0))
        XCTAssertEqual(sent.count, 1)
        canvas.beginFinger(at: center)
        canvas.endFinger(at: center)
        guard case let .tap(x, _)? = sent.last else { return XCTFail("Missing tap") }
        XCTAssertEqual(x, 0.65, accuracy: 0.00001)
    }

    @MainActor
    func testReadOnlyLocatorSurvivesFreshFramesButCancelsOnRotation() {
        let pointer = TrackpadController()
        var scale: CGFloat = 1
        let view = DesktopSurface(image: surface(pointer, send: { _ in }).image, control: false,
            zoom: Binding(get: { scale }, set: { scale = $0 }), pointer: pointer,
            send: { _ in XCTFail("View-only input") })
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let key = CGRect(x: 60, y: 406, width: 48, height: 44)
        canvas.beginLocate(key: key)
        canvas.moveLocator(to: CGPoint(x: 150, y: 320))
        canvas.update(view)
        canvas.layoutIfNeeded()
        XCTAssertTrue(pointer.locating)
        canvas.frame = CGRect(x: 0, y: 0, width: 600, height: 300)
        canvas.layoutIfNeeded()
        XCTAssertFalse(pointer.locating)
        canvas.finishLocate(commit: true)
        XCTAssertEqual(scale, 1)
        canvas.beginLocate(key: CGRect(x: -48, y: 140, width: 44, height: 44))
        canvas.moveLocator(to: CGPoint(x: 90, y: 200))
        canvas.finishLocate(commit: true)
        XCTAssertEqual(scale, 2.5)
    }

    @MainActor
    func testKeyboardKeepsTheTappedFieldAndRestoresTheUserZoom() {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer) { sent.append($0) }
        view.trackpad = false
        let canvas = DesktopCanvas(view)
        func resize(_ width: CGFloat, _ height: CGFloat) {
            canvas.frame = CGRect(x: 0, y: 0, width: width, height: height)
            canvas.layoutIfNeeded()
        }
        func tap(_ x: CGFloat, _ y: CGFloat) {
            let point = CGPoint(x: x, y: y)
            canvas.beginFinger(at: point)
            canvas.endFinger(at: point)
        }
        resize(600, 300)
        tap(420, 210)
        view.editing = true
        canvas.update(view)
        resize(300, 120)
        tap(150, 60)
        XCTAssertEqual(sent, [.tap(x: 0.7, y: 0.7), .tap(x: 0.7, y: 0.7)])
        XCTAssertEqual(view.zoom, 1)

        view = surface(pointer, zoom: 2) { sent.append($0) }
        view.trackpad = false
        canvas.update(view)
        resize(600, 300)
        tap(300, 150)
        let before = sent.last
        view.editing = true
        canvas.update(view)
        resize(600, 50)
        resize(540, 80)
        view.editing = false
        canvas.update(view)
        resize(600, 300)
        tap(300, 150)
        XCTAssertEqual(sent.last, before)
        XCTAssertEqual(sent.count, 4)

        // A keyboard resize follows the new view after a pan, even with
        // a fresh tap in the window that is now off screen.
        tap(540, 150)
        for _ in 0..<4 { XCTAssertTrue(canvas.stepView(dx: -0.1, dy: 0)) }
        view.editing = true
        canvas.update(view)
        resize(600, 100)
        tap(300, 50)
        guard case let .tap(x, _)? = sent.last else { return XCTFail("Missing tap") }
        XCTAssertEqual(x, 0.3, accuracy: 0.00001)
    }

    func testLoupeUsesLetterboxOrClearsThePoint() {
        let fit = DesktopViewport(bounds: bounds, image: size, zoom: 1)
        let gap = fit.loupeFrame(in: bounds, at: fit.position(CGPoint(x: 0.1, y: 0.1)))
        XCTAssertTrue(bounds.contains(gap))
        XCTAssertFalse(fit.frame.intersects(gap))
        let zoomed = DesktopViewport(bounds: bounds, image: size, zoom: 2)
        for point in [CGPoint(x: 1, y: 60), CGPoint(x: 299, y: 350)] {
            let lens = zoomed.loupeFrame(in: bounds, at: point)
            XCTAssertTrue(bounds.contains(lens))
            XCTAssertFalse(lens.contains(point))
        }
        let compact = CGRect(x: 12, y: 9, width: 300, height: 130)
        let landscape = DesktopViewport(bounds: compact, image: size, zoom: 1)
        for x in [compact.midX - 1, compact.midX, compact.midX + 1] {
            let point = CGPoint(x: x, y: compact.midY + 24)
            let lens = landscape.loupeFrame(in: compact, at: point)
            XCTAssertTrue(compact.contains(lens))
            XCTAssertFalse(lens.insetBy(dx: -12, dy: -12).contains(point))
        }
    }

    @MainActor
    func testTrackpadFineAdjustmentMatchesClickAndOrdinaryTravel() {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        let canvas = DesktopCanvas(surface(pointer) { sent.append($0) })
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let origin = CGPoint(x: 80, y: 340)
        canvas.beginFinger(at: origin)
        canvas.moveFinger(to: CGPoint(x: 86, y: 340))
        canvas.moveFinger(to: origin)
        canvas.endFinger(at: origin)
        XCTAssertTrue(sent.isEmpty)
        canvas.beginFinger(at: origin)
        canvas.moveFinger(to: CGPoint(x: 84, y: 340), settled: true)
        canvas.moveFinger(to: CGPoint(x: 86, y: 340), settled: true)
        canvas.endFinger(at: CGPoint(x: 86, y: 340))
        pointer.perform(.left)
        guard case let .tap(x, y)? = sent.last else { return XCTFail("Missing tap") }
        XCTAssertEqual(x, 0.5 + 1.5 / 300, accuracy: 0.00001)
        XCTAssertEqual(y, 0.5)
        XCTAssertEqual(sent.dropLast().last, .move(x: x, y: y))

        canvas.beginFinger(at: origin)
        canvas.moveFinger(to: CGPoint(x: 74, y: 340), settled: true)
        canvas.moveFinger(to: CGPoint(x: 56, y: 340), settled: true)
        canvas.moveFinger(to: CGPoint(x: 74, y: 340), settled: true)
        canvas.endFinger(at: CGPoint(x: 74, y: 340))
        guard case let .move(end, _)? = sent.last else { return XCTFail("Missing motion") }
        XCTAssertEqual(end, x - 6 / 300, accuracy: 0.00001)
    }

    @MainActor
    func testZoomedTrackpadScrollKeepsCrosshairAndCancelsHold() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        let canvas = DesktopCanvas(surface(pointer, zoom: 2) { sent.append($0) })
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let first = CGPoint(x: 60, y: 370)
        canvas.beginFinger(at: first)
        canvas.beginPair(TouchPair(a: first, b: CGPoint(x: 140, y: 370)))
        canvas.movePair(to: TouchPair(a: CGPoint(x: 60, y: 350), b: CGPoint(x: 140, y: 350)))
        canvas.endFinger(at: first)
        canvas.endFinger(at: first)
        pointer.perform(.left)
        XCTAssertEqual(sent, [.scroll(x: 0.5, y: 0.5, dy: 1), .tap(x: 0.5, y: 0.5)])
    }

    @MainActor
    func testSecondFingerDuringSmallInitialMovementDoesNotPressMouse() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer) { sent.append($0) }
        view.trackpad = false
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        canvas.beginFinger(at: CGPoint(x: 120, y: 210))
        canvas.moveFinger(to: CGPoint(x: 120, y: 200))
        canvas.beginPair(TouchPair(a: CGPoint(x: 120, y: 200), b: CGPoint(x: 180, y: 200)))
        canvas.movePair(to: TouchPair(a: CGPoint(x: 120, y: 180), b: CGPoint(x: 180, y: 180)))
        canvas.endFinger(at: .zero)
        XCTAssertEqual(sent, [.scroll(x: 0.5, y: 0.5, dy: 1)])
    }

    @MainActor
    func testWorkspaceSwipeOnlyCommitsOnceOnLiftAndNeverAfterCancellation() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer) { sent.append($0) }
        view.swipes = DesktopSwipes(.init(threshold: 60, bindings: [
            .init(fingers: 3, direction: "left", action: "prev_tag")
        ]), labels: ["prev_tag": "上一区"])
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let points = [120, 160, 200].map { CGPoint(x: $0, y: 200) }
        let left = points.map { CGPoint(x: $0.x - 70, y: $0.y) }
        for attempt in 0...2 {
            canvas.beginSwipe(at: points)
            canvas.moveSwipe(to: left)
            XCTAssertTrue(sent.isEmpty)
            if attempt == 0 { canvas.cancelGesture() }
            if attempt == 1 { canvas.moveSwipe(to: points) }
            canvas.endFinger(at: left[0])
            canvas.endFinger(at: left[1])
        }
        XCTAssertEqual(sent, [.jwm("prev_tag")])
    }

    @MainActor
    func testPadDragStartsOnlyAfterMotionAndDropsAtCrosshair() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        let canvas = DesktopCanvas(surface(pointer) { sent.append($0) })
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let start = CGPoint(x: 20, y: 370)
        pointer.perform(.drag)
        XCTAssertTrue(pointer.dragArmed)
        canvas.beginFinger(at: start)
        canvas.moveFinger(to: CGPoint(x: 22, y: 370))
        canvas.endFinger(at: start)
        XCTAssertFalse(pointer.dragArmed)
        XCTAssertTrue(sent.isEmpty)

        pointer.perform(.drag)
        canvas.beginFinger(at: start)
        canvas.moveFinger(to: CGPoint(x: 95, y: 370))
        canvas.moveFinger(to: CGPoint(x: 95, y: 332.5))
        canvas.endFinger(at: CGPoint(x: 95, y: 332.5))
        XCTAssertFalse(pointer.dragArmed)
        canvas.beginFinger(at: start)
        canvas.moveFinger(to: CGPoint(x: 20, y: 332.5))
        canvas.endFinger(at: CGPoint(x: 20, y: 332.5))
        XCTAssertEqual(sent, [
            .down(x: 0.5, y: 0.5), .move(x: 0.75, y: 0.5), .move(x: 0.75, y: 0.25),
            .up(x: 0.75, y: 0.25), .move(x: 0.75, y: 0)
        ])
    }

    @MainActor
    func testRevokingControlReleasesPadDragOnceAndBlocksAllButtons() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        let view = surface(pointer) { sent.append($0) }
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        pointer.perform(.drag)
        canvas.beginFinger(at: .zero)
        canvas.moveFinger(to: CGPoint(x: 75, y: 0))
        canvas.update(DesktopSurface(image: view.image, control: false, zoom: .constant(1),
                                     trackpad: true, pointer: pointer, send: view.send))
        canvas.cancelGesture()
        canvas.endFinger(at: .zero)
        pointer.perform(.double)
        pointer.perform(.right)
        pointer.perform(.scrollDown)
        pointer.perform(.drag)
        XCTAssertFalse(pointer.dragArmed)
        XCTAssertEqual(sent, [.down(x: 0.5, y: 0.5), .move(x: 0.75, y: 0.5), .release])
    }

    @MainActor
    func testBufferedStrokeUsesLastMoveAndAllowsReturningOnLift() {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer) { sent.append($0) }
        view.trackpad = false
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let center = CGPoint(x: 150, y: 200)
        let short = CGPoint(x: 150, y: 187)

        canvas.beginFinger(at: center)
        canvas.moveFinger(to: short)
        canvas.endFinger(at: CGPoint(x: 150, y: 199))
        XCTAssertTrue(sent.isEmpty)

        canvas.beginFinger(at: center)
        canvas.moveFinger(to: short)
        canvas.endFinger(at: CGPoint(x: 150, y: 150))
        XCTAssertEqual(sent, [.scroll(x: 0.5, y: 0.5, dy: 1)])

        view.trackpad = true
        canvas.update(view)
        canvas.layoutIfNeeded()
        sent.removeAll()
        canvas.beginFinger(at: center)
        canvas.moveFinger(to: CGPoint(x: 156, y: 200))
        canvas.endFinger(at: center)
        XCTAssertTrue(sent.isEmpty)
    }

    @MainActor
    func testMagnifiedDirectScrollAndPersistentPan() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer, zoom: 2) { sent.append($0) }
        view.trackpad = false
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let center = CGPoint(x: 150, y: 200)
        let pair = TouchPair(a: CGPoint(x: 120, y: 200), b: CGPoint(x: 180, y: 200))

        canvas.beginFinger(at: center)
        canvas.moveFinger(to: CGPoint(x: 151, y: 245))
        canvas.endFinger(at: .zero)
        canvas.beginPair(pair)
        canvas.movePair(to: TouchPair(a: CGPoint(x: 120, y: 155), b: CGPoint(x: 180, y: 155)))
        canvas.endFinger(at: .zero)
        XCTAssertEqual(sent, [.scroll(x: 0.5, y: 0.5, dy: -2), .scroll(x: 0.5, y: 0.5, dy: 2)])
        sent.removeAll()

        pointer.perform(.drag)
        view.panMode = true
        canvas.update(view)
        pointer.perform(.drag)
        XCTAssertFalse(pointer.dragArmed)
        canvas.beginFinger(at: center)
        canvas.moveFinger(to: CGPoint(x: 210, y: 200))
        canvas.endFinger(at: .zero)
        canvas.beginPair(pair)
        canvas.movePair(to: TouchPair(a: center, b: CGPoint(x: 210, y: 200)))
        canvas.endFinger(at: .zero)
        canvas.beginFinger(at: center)
        canvas.endFinger(at: center)
        XCTAssertEqual(sent, [])

        view.panMode = false
        canvas.update(view)
        canvas.beginFinger(at: center)
        canvas.moveFinger(to: CGPoint(x: 150, y: 187))
        canvas.endFinger(at: .zero)
        guard case let .scroll(x, _, _, _)? = sent.first else { return XCTFail("Expected a wheel event") }
        XCTAssertEqual(x, 0.35, accuracy: 0.000001)
        XCTAssertEqual(sent, [.scroll(x: x, y: 0.5, dy: 1)])
    }

    @MainActor
    func testReadingFillRestoresColumnAfterRotationThroughExactFit() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        func readingView(_ zoom: CGFloat, pan: Bool) -> DesktopSurface {
            var view = surface(pointer, zoom: zoom) { sent.append($0) }
            view.trackpad = false
            view.reading = { _ in }
            view.filling = true
            view.panMode = pan
            return view
        }
        let zoom = DesktopViewport.coverZoom(size: bounds.size, image: size)
        let canvas = DesktopCanvas(readingView(zoom, pan: true))
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let center = CGPoint(x: 150, y: 200)
        canvas.beginFinger(at: center)
        canvas.moveFinger(to: CGPoint(x: 70, y: 200))
        canvas.endFinger(at: .zero)

        canvas.frame = CGRect(x: 0, y: 0, width: 600, height: 300)
        canvas.update(readingView(1, pan: false))
        canvas.layoutIfNeeded()
        canvas.frame = bounds
        canvas.update(readingView(zoom, pan: false))
        canvas.layoutIfNeeded()
        canvas.beginFinger(at: center)
        canvas.moveFinger(to: CGPoint(x: 150, y: 187))
        canvas.endFinger(at: .zero)
        guard case let .scroll(x, _, _, _)? = sent.first else { return XCTFail("Expected a wheel event") }
        XCTAssertEqual(x, 0.6, accuracy: 0.000001)
        XCTAssertEqual(sent, [.scroll(x: x, y: 0.5, dy: 1)])
    }

    @MainActor
    func testReadingKeepsOnlyWheelEventsAndRestoresTrackpad() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var actions: [DesktopSurface.ReadingAction] = []
        var view = surface(pointer) { sent.append($0) }
        view.swipes = DesktopSwipes(.init(threshold: 60, bindings: [
            .init(fingers: 3, direction: "left", action: "prev_tag")
        ]), labels: ["prev_tag": "上一区"])
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        let center = CGPoint(x: 150, y: 200)
        let margin = CGPoint(x: 225, y: 370)
        canvas.beginFinger(at: center)
        canvas.moveFinger(to: CGPoint(x: 180, y: 200))
        canvas.endFinger(at: center)
        XCTAssertEqual(sent, [.move(x: 0.6, y: 0.5)])
        sent.removeAll()
        pointer.perform(.drag)
        view.reading = { actions.append($0) }
        canvas.update(view)
        canvas.layoutIfNeeded()
        pointer.perform(.drag)
        pointer.perform(.left)
        XCTAssertFalse(pointer.dragArmed)
        canvas.beginFinger(at: center)
        canvas.endFinger(at: center)
        canvas.beginFinger(at: margin)
        canvas.endFinger(at: margin)
        canvas.beginFinger(at: center)
        try? await Task.sleep(for: .milliseconds(600))
        canvas.endFinger(at: center)
        XCTAssertEqual(actions, [.toggleTools, .toggleTools])
        XCTAssertTrue(sent.isEmpty)
        canvas.beginFinger(at: margin, directTouch: false)
        canvas.moveFinger(to: CGPoint(x: 225, y: 325))
        canvas.endFinger(at: margin)
        canvas.beginPair(TouchPair(a: CGPoint(x: 120, y: 330), b: CGPoint(x: 180, y: 330)))
        canvas.movePair(to: TouchPair(a: CGPoint(x: 120, y: 375), b: CGPoint(x: 180, y: 375)))
        canvas.endFinger(at: margin)
        let points = [120, 160, 200].map { CGPoint(x: $0, y: 200) }
        canvas.beginSwipe(at: points)
        canvas.moveSwipe(to: points.map { CGPoint(x: $0.x - 70, y: $0.y) })
        canvas.endFinger(at: center)
        XCTAssertEqual(actions, [.toggleTools, .toggleTools, .hideTools, .hideTools])
        XCTAssertEqual(sent, [.scroll(x: 0.75, y: 0.5, dy: 2), .scroll(x: 0.5, y: 0.5, dy: -2)])
        view.reading = nil
        canvas.update(view)
        pointer.perform(.left)
        XCTAssertEqual(sent.last, .tap(x: 0.6, y: 0.5))
    }

    @MainActor
    func testReadingPanAndViewOnlyCanAlwaysRevealTools() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var actions: [DesktopSurface.ReadingAction] = []
        let source = surface(pointer, zoom: 2) { sent.append($0) }
        for control in [true, false] {
            let view = DesktopSurface(image: source.image, control: control, zoom: .constant(2),
                                      panMode: control, pointer: pointer, reading: { actions.append($0) },
                                      send: source.send)
            let canvas = DesktopCanvas(view)
            canvas.frame = bounds
            canvas.layoutIfNeeded()
            let center = CGPoint(x: 150, y: 200)
            canvas.beginFinger(at: center)
            canvas.moveFinger(to: CGPoint(x: 210, y: 200))
            canvas.endFinger(at: center)
            canvas.beginFinger(at: center)
            canvas.endFinger(at: center)
            XCTAssertTrue(canvas.accessibilityActivate())
            XCTAssertEqual(actions, [.hideTools, .toggleTools, .toggleTools])
            XCTAssertTrue(sent.isEmpty)
            actions.removeAll()
        }
    }

    @MainActor
    func testDirectDragStillUsesAbsoluteCoordinatesAndClampsRelease() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer) { sent.append($0) }
        view.trackpad = false
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        pointer.perform(.drag)
        XCTAssertTrue(pointer.dragArmed)
        canvas.beginFinger(at: CGPoint(x: 75, y: 200))
        canvas.moveFinger(to: CGPoint(x: 225, y: 200))
        canvas.endFinger(at: CGPoint(x: 350, y: 350))
        XCTAssertEqual(sent, [.down(x: 0.25, y: 0.5), .move(x: 0.75, y: 0.5), .up(x: 1, y: 1)])
        XCTAssertFalse(pointer.dragArmed)
        canvas.beginFinger(at: CGPoint(x: 75, y: 200))
        canvas.moveFinger(to: CGPoint(x: 75, y: 180))
        canvas.endFinger(at: .zero)
        XCTAssertEqual(sent.last, .scroll(x: 0.25, y: 0.5, dy: 1))

        // A hardware pointer can still drag without first arming a touch.
        sent.removeAll()
        canvas.beginFinger(at: CGPoint(x: 75, y: 200), directTouch: false)
        canvas.moveFinger(to: CGPoint(x: 225, y: 200))
        canvas.endFinger(at: CGPoint(x: 225, y: 200))
        XCTAssertEqual(sent, [.down(x: 0.25, y: 0.5), .move(x: 0.75, y: 0.5), .up(x: 0.75, y: 0.5)])
    }
}
