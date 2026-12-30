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

    var inputCost: Int {
        if case .text(let text) = self { return text.unicodeScalars.count }
        return 1
    }
}

#if os(iOS)
import Combine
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

/// Buttons act once on the live crosshair. Rebuilding a SwiftUI view for the
/// next frame can never repeat a click or carry it over to another screen.
final class TrackpadController: ObservableObject {
    enum Command { case left, double, right, scrollUp, scrollDown, drag }

    let objectWillChange = ObservableObjectPublisher()
    @MainActor fileprivate weak var canvas: DesktopCanvas?
}

@MainActor
extension TrackpadController {
    var dragArmed: Bool { canvas?.dragArmed == true }
    func perform(_ command: Command) { canvas?.perform(command) }

    fileprivate func refresh() {
        // Layout and updateUIView can also cancel an armed drag. Publish
        // after the current SwiftUI update, without delaying the release.
        Task { @MainActor [weak self] in self?.objectWillChange.send() }
    }
}

struct DesktopSurface: UIViewRepresentable {
    let image: UIImage
    let control: Bool
    @Binding var zoom: CGFloat
    var trackpad = false
    var pointer: TrackpadController? = nil
    let send: (RemoteInput) -> Void

    func makeUIView(context: Context) -> DesktopCanvas { DesktopCanvas(self) }

    func updateUIView(_ view: DesktopCanvas, context: Context) { view.update(self) }

    static func dismantleUIView(_ view: DesktopCanvas, coordinator: Void) { view.detach() }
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

    private enum Mode { case idle, pressing, armed, dragging, pointing, panning, pair, pinching, scrolling }
    private var mode = Mode.idle {
        didSet {
            let wasArmed = cursor != nil && (oldValue == .armed || oldValue == .dragging)
            if wasArmed != dragArmed { surface.pointer?.refresh() }
        }
    }
    fileprivate var dragArmed: Bool { cursor != nil && (mode == .armed || mode == .dragging) }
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

    fileprivate func detach() {
        cancelGesture()
        if surface.pointer?.canvas === self { surface.pointer?.canvas = nil }
    }

    func update(_ next: DesktopSurface) {
        if surface.pointer !== next.pointer { detach() }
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
        next.pointer?.canvas = self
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
            // Never round a stationary target through screen coordinates on
            // each decoded frame. Only an explicit pan can push it offscreen.
            if p != aim.center { self.cursor = layout.normalized(aim.center, clamped: true) ?? cursor }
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

    fileprivate func perform(_ command: TrackpadController.Command) {
        guard surface.control, let cursor, !viewport.frame.isEmpty else { return }
        if command == .drag && dragArmed { return cancelGesture() }
        guard fingers.isEmpty, mode == .idle || mode == .armed else { return }
        mode = .idle
        target = cursor
        let x = Double(cursor.x), y = Double(cursor.y)
        switch command {
        case .drag: mode = .armed
        case .left: click(.tap(x: x, y: y))
        case .double: click(.double(x: x, y: y))
        case .right: click(.right(x: x, y: y))
        case .scrollUp: surface.send(.scroll(x: x, y: y, dy: -1))
        case .scrollDown: surface.send(.scroll(x: x, y: y, dy: 1))
        }
    }

    private func click(_ action: RemoteInput) {
        lastTarget = (target, CACurrentMediaTime())
        surface.send(action)
        if case .right = action { UIImpactFeedbackGenerator(style: .medium).impactOccurred() }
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
            let mayScroll = surface.control && zoom == 1 && !dragArmed && (fresh || mode == .pressing)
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
        beginFinger(at: touch.location(in: self))
    }

    func beginFinger(at location: CGPoint) {
        start = location
        guard surface.control, let point = cursor ?? viewport.normalized(start) else {
            mode = .panning
            target = focus
            return
        }
        target = point
        // Arming is local. A stationary contact cancels without pressing
        // either button, even when held beyond the long-press threshold.
        if mode == .armed { return }
        mode = .pressing
        hold = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(550)) } catch { return }
            guard let self, !Task.isCancelled, self.mode == .pressing else { return }
            self.mode = .idle
            self.click(.right(x: Double(self.target.x), y: Double(self.target.y)))
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard mode != .idle else { return }
        if fingers.count == 2 { return movePair() }
        guard let touch = fingers.first else { return }
        moveFinger(to: touch.location(in: self))
    }

    func moveFinger(to p: CGPoint) {
        let dx = p.x - start.x, dy = p.y - start.y
        if mode == .panning && !surface.control {
            keep(target, at: CGPoint(x: bounds.midX + dx, y: bounds.midY + dy))
        }
        if mode == .pressing || mode == .armed {
            guard hypot(dx, dy) >= (cursor == nil ? 8 : 4) else { return }
            hold?.cancel()
            if cursor == nil || mode == .armed {
                mode = .dragging
                surface.send(.down(x: Double(target.x), y: Double(target.y)))
            } else {
                mode = .pointing
            }
        }
        if mode == .dragging, cursor == nil, let point = viewport.normalized(p, clamped: true) {
            surface.send(.move(x: Double(point.x), y: Double(point.y)))
        } else if let cursor, mode == .pointing || mode == .dragging {
            let frame = viewport.frame
            guard !frame.isEmpty else { return }
            let point = CGPoint(x: min(1, max(0, cursor.x + dx / frame.width)),
                                y: min(1, max(0, cursor.y + dy / frame.height)))
            self.cursor = point
            // On a magnified desktop keep the crosshair visible while
            // moving towards an edge. A stationary finger never auto-scrolls.
            func follow(_ pixel: CGFloat, _ delta: CGFloat, _ limit: CGFloat) -> CGFloat {
                let margin = min(28, limit * 0.15)
                if delta > 0 { return min(limit - margin, pixel + delta) }
                if delta < 0 { return max(margin, pixel + delta) }
                return pixel
            }
            let edge = CGPoint(x: follow(aim.center.x, dx, bounds.width),
                               y: follow(aim.center.y, dy, bounds.height))
            keep(point, at: edge)
            start = p
            surface.send(.move(x: Double(point.x), y: Double(point.y)))
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        fingers.subtract(touches)
        guard let touch = touches.first else { return cancelGesture() }
        endFinger(at: touch.location(in: self))
    }

    func endFinger(at p: CGPoint) {
        if mode == .pressing && (cursor != nil || viewport.normalized(p) != nil) {
            click(.tap(x: Double(target.x), y: Double(target.y)))
        } else if mode == .dragging, let point = cursor ?? viewport.normalized(p, clamped: true) {
            mode = .idle
            surface.send(.up(x: Double(point.x), y: Double(point.y)))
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
