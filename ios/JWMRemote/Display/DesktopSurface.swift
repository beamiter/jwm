enum RemoteInput: Equatable, Sendable {
    case tap(x: Double, y: Double)
    case double(x: Double, y: Double)
    case right(x: Double, y: Double)
    case down(x: Double, y: Double)
    case move(x: Double, y: Double)
    case up(x: Double, y: Double)
    case scroll(x: Double, y: Double, dy: Int)
    case release
    case key(String)
    case text(String)
    case jwm(String)
}

#if os(iOS)
import SwiftUI
import UIKit

/// The pixels and the hit test use the same aspect-fit rectangle, including
/// when a higher resolution JPEG replaces the overview halfway through a drag.
struct DesktopViewport {
    let frame: CGRect

    init(bounds: CGRect, image: CGSize, zoom: CGFloat, center: CGPoint = CGPoint(x: 0.5, y: 0.5)) {
        guard image.width > 0, image.height > 0, !bounds.isEmpty else {
            frame = .zero
            return
        }
        let scale = min(bounds.width / image.width, bounds.height / image.height) * min(5, max(1, zoom))
        let width = image.width * scale
        let height = image.height * scale
        func offset(_ fraction: CGFloat, _ extent: CGFloat, _ limit: CGFloat) -> CGFloat {
            if extent <= limit { return (limit - extent) / 2 }
            return min(0, max(limit - extent, limit / 2 - fraction * extent))
        }
        frame = CGRect(x: bounds.minX + offset(center.x, width, bounds.width),
                       y: bounds.minY + offset(center.y, height, bounds.height),
                       width: width, height: height)
    }

    func normalized(_ point: CGPoint, clamped: Bool = false) -> CGPoint? {
        guard !frame.isEmpty else { return nil }
        let x = (point.x - frame.minX) / frame.width
        let y = (point.y - frame.minY) / frame.height
        guard clamped || (0...1).contains(x) && (0...1).contains(y) else { return nil }
        return CGPoint(x: min(1, max(0, x)), y: min(1, max(0, y)))
    }

    func position(_ normalized: CGPoint) -> CGPoint {
        CGPoint(x: frame.minX + normalized.x * frame.width, y: frame.minY + normalized.y * frame.height)
    }
}

struct DesktopSurface: UIViewRepresentable {
    let image: UIImage
    let control: Bool
    @Binding var zoom: CGFloat
    var trackpad = false
    let send: (RemoteInput) -> Void

    func makeUIView(context: Context) -> DesktopCanvas { DesktopCanvas(self) }

    func updateUIView(_ view: DesktopCanvas, context: Context) { view.update(self) }

    static func dismantleUIView(_ view: DesktopCanvas, coordinator: Void) { view.cancelGesture() }
}

final class DesktopCanvas: UIView {
    private let picture = UIImageView()
    private let aim = UIImageView(image: UIImage(systemName: "scope"))
    private var surface: DesktopSurface
    private var zoom: CGFloat = 1
    private var focus = CGPoint(x: 0.5, y: 0.5)
    private var cursor: CGPoint?
    private var lastTarget: (point: CGPoint, time: TimeInterval)?
    private var viewBounds = CGRect.zero
    private var viewport: DesktopViewport {
        DesktopViewport(bounds: bounds, image: surface.image.size, zoom: zoom, center: focus)
    }

    private enum Mode { case idle, pressing, dragging, pointing, panning, pair, pinching, scrolling }
    private var mode = Mode.idle
    private var fingers = Set<UITouch>()
    private var hold: Task<Void, Never>?
    private var start = CGPoint.zero
    private var target = CGPoint.zero
    private var initialDistance: CGFloat = 0
    private var initialZoom: CGFloat = 1
    private var anchorOffset = CGPoint.zero
    private var scrollTarget: CGPoint?

    init(_ surface: DesktopSurface) {
        self.surface = surface
        super.init(frame: .zero)
        clipsToBounds = true
        isMultipleTouchEnabled = true
        isAccessibilityElement = true
        accessibilityTraits = .image
        aim.bounds.size = CGSize(width: 32, height: 32)
        aim.tintColor = .systemCyan
        aim.layer.shadowOpacity = 1
        aim.layer.shadowRadius = 2
        aim.layer.shadowOffset = .zero
        addSubview(picture)
        addSubview(aim)
        NotificationCenter.default.addObserver(self, selector: #selector(deactivate(_:)),
                                               name: UIApplication.willResignActiveNotification, object: nil)
        update(surface)
    }

    required init?(coder: NSCoder) { return nil }

    func update(_ next: DesktopSurface) {
        let pad = next.control && next.trackpad
        if next.control != surface.control || pad != (cursor != nil) || zoom != next.zoom {
            cancelGesture()
        }
        if next.zoom != zoom {
            zoom = next.zoom
            if let cursor {
                focus = cursor
            } else if let lastTarget, CACurrentMediaTime() - lastTarget.time < 8 {
                focus = lastTarget.point
            }
        }
        if pad && cursor == nil { cursor = focus }
        if !pad { cursor = nil }
        surface = next
        picture.image = next.image
        accessibilityLabel = !next.control ? "远程桌面，仅查看" : (pad ? "远程桌面，触控板模式" : "远程桌面，直触模式")
        aim.isHidden = !pad
        setNeedsLayout()
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        if bounds != viewBounds {
            cancelGesture()
            if let cursor { focus = cursor }
            viewBounds = bounds
        }
        placePicture()
    }

    private func placePicture() {
        let layout = viewport
        picture.frame = layout.frame
        if let center = layout.normalized(CGPoint(x: bounds.midX, y: bounds.midY)) { focus = center }
        if let cursor {
            let p = layout.position(cursor)
            aim.center = CGPoint(x: min(bounds.maxX, max(bounds.minX, p.x)),
                                 y: min(bounds.maxY, max(bounds.minY, p.y)))
            self.cursor = layout.normalized(aim.center, clamped: true) ?? cursor
        }
    }

    /// Keep the chosen desktop pixel under a moving fingertip or pinch midpoint.
    private func keep(_ anchor: CGPoint, at point: CGPoint) {
        let frame = viewport.frame
        guard !frame.isEmpty else { return }
        focus = CGPoint(x: anchor.x + (bounds.midX - point.x) / frame.width,
                        y: anchor.y + (bounds.midY - point.y) / frame.height)
        placePicture()
    }

    @objc private func deactivate(_ notification: Notification) {
        fingers.removeAll()
        cancelGesture()
    }

    func cancelGesture() {
        hold?.cancel()
        hold = nil
        let dragging = mode == .dragging
        mode = .idle
        if dragging { surface.send(.release) }
    }

    private func click(right: Bool) {
        lastTarget = (target, CACurrentMediaTime())
        let x = Double(target.x), y = Double(target.y)
        surface.send(right ? .right(x: x, y: y) : .tap(x: x, y: y))
        if right { UIImpactFeedbackGenerator(style: .medium).impactOccurred() }
        let mark = UIView(frame: CGRect(x: 0, y: 0, width: 20, height: 20))
        mark.isUserInteractionEnabled = false
        mark.center = viewport.position(target)
        mark.layer.cornerRadius = 10
        mark.backgroundColor = UIColor.systemCyan.withAlphaComponent(0.7)
        addSubview(mark)
        UIView.animate(withDuration: 0.24, animations: { mark.alpha = 0 }, completion: { _ in
            mark.removeFromSuperview()
        })
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        let fresh = fingers.isEmpty
        fingers.formUnion(touches)
        // Once any finger leaves a pinch, ignore the rest until all lift.
        if !fresh && mode == .idle { return }
        if fingers.count == 2 {
            let mayScroll = surface.control && zoom == 1 && (fresh || mode == .pressing)
            cancelGesture()
            mode = .pair
            (start, initialDistance) = pair()
            initialZoom = zoom
            scrollTarget = mayScroll ? (cursor ?? viewport.normalized(start)) : nil
            // A pinch in the letterbox magnifies the cursor or the nearest
            // edge. Preserve its distance to the midpoint to avoid a jump.
            let layout = viewport
            target = layout.normalized(start) ?? cursor ?? layout.normalized(start, clamped: true) ?? focus
            let anchor = layout.position(target)
            anchorOffset = CGPoint(x: anchor.x - start.x, y: anchor.y - start.y)
            return
        }
        guard fingers.count == 1, let touch = touches.first else { return cancelGesture() }
        start = touch.location(in: self)
        guard surface.control, let point = cursor ?? viewport.normalized(start) else {
            mode = .panning
            target = focus
            return
        }
        target = point
        mode = .pressing
        hold = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(550)) } catch { return }
            guard let self, !Task.isCancelled, self.mode == .pressing else { return }
            self.mode = .idle
            self.click(right: true)
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard mode != .idle else { return }
        if fingers.count == 2 { return movePair() }
        guard let touch = fingers.first else { return }
        let p = touch.location(in: self)
        let dx = p.x - start.x, dy = p.y - start.y
        if mode == .panning && !surface.control {
            keep(target, at: CGPoint(x: bounds.midX + dx, y: bounds.midY + dy))
        }
        if mode == .pressing {
            guard hypot(dx, dy) >= (cursor == nil ? 8 : 4) else { return }
            hold?.cancel()
            if cursor == nil {
                mode = .dragging
                surface.send(.down(x: Double(target.x), y: Double(target.y)))
            } else {
                mode = .pointing
            }
        }
        if mode == .dragging, let point = viewport.normalized(p, clamped: true) {
            surface.send(.move(x: Double(point.x), y: Double(point.y)))
        } else if mode == .pointing {
            let next = CGPoint(x: aim.center.x + dx, y: aim.center.y + dy)
            guard let point = viewport.normalized(next, clamped: true) else { return }
            cursor = point
            // At the edge, continue moving across a magnified desktop.
            let edge = CGPoint(x: min(bounds.maxX, max(bounds.minX, next.x)),
                               y: min(bounds.maxY, max(bounds.minY, next.y)))
            keep(point, at: edge)
            start = p
            surface.send(.move(x: Double(point.x), y: Double(point.y)))
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        fingers.subtract(touches)
        if let p = touches.first?.location(in: self) {
            if mode == .pressing && (cursor != nil || viewport.normalized(p) != nil) {
                click(right: false)
            } else if mode == .dragging, let point = viewport.normalized(p, clamped: true) {
                mode = .idle
                surface.send(.up(x: Double(point.x), y: Double(point.y)))
            }
        }
        cancelGesture()
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        fingers.subtract(touches)
        cancelGesture()
    }

    private func pair() -> (CGPoint, CGFloat) {
        let points = fingers.map { $0.location(in: self) }
        let a = points[0], b = points[1]
        return (CGPoint(x: (a.x + b.x) / 2, y: (a.y + b.y) / 2), hypot(a.x - b.x, a.y - b.y))
    }

    private func movePair() {
        let (p, distance) = pair()
        let drift = hypot(p.x - start.x, p.y - start.y)
        if mode == .pair {
            // As in phone.js, lock the first intentional action until lift.
            if abs(distance - initialDistance) >= max(8, drift * 0.3) {
                mode = .pinching
            } else if scrollTarget != nil && abs(p.y - start.y) >= 28 {
                mode = .scrolling
            }
        }
        if mode == .scrolling, let point = scrollTarget {
            let ticks = min(5, max(-5, Int((start.y - p.y) / 28)))
            if ticks != 0 {
                start.y -= CGFloat(ticks) * 28
                surface.send(.scroll(x: Double(point.x), y: Double(point.y), dy: ticks))
            }
            return
        }
        if mode == .pinching {
            let scale = min(5, initialZoom * distance / max(1, initialDistance))
            let next: CGFloat = scale < 1.005 ? 1 : scale
            if zoom != next {
                zoom = next
                surface.zoom = next
            }
        }
        if zoom > 1 || mode == .pinching {
            keep(target, at: CGPoint(x: p.x + anchorOffset.x, y: p.y + anchorOffset.y))
        }
    }
}
#endif
