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
        }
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
    func testDirectDragStillUsesAbsoluteCoordinatesAndClampsRelease() async {
        let pointer = TrackpadController()
        var sent: [RemoteInput] = []
        var view = surface(pointer) { sent.append($0) }
        view.trackpad = false
        let canvas = DesktopCanvas(view)
        canvas.frame = bounds
        canvas.layoutIfNeeded()
        pointer.perform(.drag)
        XCTAssertFalse(pointer.dragArmed)
        canvas.beginFinger(at: CGPoint(x: 75, y: 200))
        canvas.moveFinger(to: CGPoint(x: 225, y: 200))
        canvas.endFinger(at: CGPoint(x: 350, y: 350))
        XCTAssertEqual(sent, [.down(x: 0.25, y: 0.5), .move(x: 0.75, y: 0.5), .up(x: 1, y: 1)])
    }
}
