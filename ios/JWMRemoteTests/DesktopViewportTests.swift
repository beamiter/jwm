import CoreGraphics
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
}
