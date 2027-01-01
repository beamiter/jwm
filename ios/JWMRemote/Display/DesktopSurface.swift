enum RemoteInput: Equatable, Sendable {
    case tap(x: Double, y: Double)
    case double(x: Double, y: Double)
    case right(x: Double, y: Double)
    case down(x: Double, y: Double)
    case move(x: Double, y: Double)
    case up(x: Double, y: Double)
    case scroll(x: Double, y: Double, dx: Int = 0, dy: Int = 0)
    case release
    case key(String)
    case text(String)
    case jwm(String)

    var inputCost: Int {
        if case .text(let text) = self { return text.unicodeScalars.count }
        return 1
    }

    static let maxScroll = 5

    /// Combine only adjacent, unsent ticks on the same axis at the same
    /// pixel. Leave direction changes and all other input in order.
    func mergingScroll(_ other: RemoteInput) -> RemoteInput? {
        guard case let .scroll(x, y, dx, dy) = self,
              case let .scroll(u, v, sx, sy) = other, x == u, y == v,
              (dx == 0 && sx == 0 && dy.signum() == sy.signum()) ||
              (dy == 0 && sy == 0 && dx.signum() == sx.signum()),
              dx.magnitude <= Self.maxScroll, dy.magnitude <= Self.maxScroll,
              dx.magnitude + sx.magnitude <= Self.maxScroll,
              dy.magnitude + sy.magnitude <= Self.maxScroll else { return nil }
        return .scroll(x: x, y: y, dx: dx + sx, dy: dy + sy)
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

    static func coverZoom(size: CGSize, image: CGSize) -> CGFloat {
        guard size.width > 0, size.height > 0, image.width > 0, image.height > 0 else { return 1 }
        let ratio = (size.width / size.height) / (image.width / image.height)
        let scale = max(ratio, 1 / ratio)
        return scale < 1.005 ? 1 : min(5, scale)
    }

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

    func normalized(_ point: CGPoint, clamped: Bool = false, reading: Bool = false) -> CGPoint? {
        guard !frame.isEmpty else { return nil }
        let x = (point.x - frame.minX) / frame.width
        let y = (point.y - frame.minY) / frame.height
        // A stroke in a blank margin scrolls the corresponding column or
        // row at mid-screen. Ordinary clicks still require a visible pixel.
        if reading {
            return CGPoint(x: (0...1).contains(x) ? x : 0.5, y: (0...1).contains(y) ? y : 0.5)
        }
        guard clamped || (0...1).contains(x) && (0...1).contains(y) else { return nil }
        return CGPoint(x: min(1, max(0, x)), y: min(1, max(0, y)))
    }

    func position(_ normalized: CGPoint) -> CGPoint {
        CGPoint(x: frame.minX + normalized.x * frame.width, y: frame.minY + normalized.y * frame.height)
    }

    /// Keep the entire scroll target in the letterbox, clear of the picture.
    func scrollArea(in bounds: CGRect) -> CGRect {
        let height = min(352, floor(bounds.maxY - frame.maxY) - 16)
        guard !frame.isEmpty, bounds.height > bounds.width, height >= 64, bounds.width >= 64 else {
            return .zero
        }
        return CGRect(x: bounds.minX + 10, y: bounds.maxY - height - 8,
                      width: bounds.width - 20, height: height)
    }

    func loupeFrame(in bounds: CGRect, at point: CGPoint) -> CGRect {
        let w = min(136, bounds.width * 0.85)
        let gap = frame.minY - bounds.minY
        if gap >= 48 {
            let h = min(72, floor(gap) - 8)
            return CGRect(x: bounds.midX - w / 2, y: bounds.minY + (gap - h) / 2, width: w, height: h)
        }
        let h = min(72, bounds.height * 0.4)
        if point.y < bounds.minY + h + 42 && point.y > bounds.maxY - h - 48 {
            let width = min(w, max(0, bounds.width / 2 - 24))
            let x = point.x < bounds.midX ? bounds.maxX - width - 6 : bounds.minX + 6
            let y = max(bounds.minY + 6, min(bounds.maxY - h - 6, point.y - h / 2))
            return CGRect(x: x, y: y, width: width, height: h)
        }
        let x = max(bounds.minX + 6, min(bounds.maxX - w - 6, point.x - w / 2))
        let y = point.y >= bounds.minY + h + 42 ? point.y - h - 36 : point.y + 42
        return CGRect(x: x, y: y, width: w, height: h)
    }
}

/// Buttons act once on the live canvas. Rebuilding a SwiftUI view for the
/// next frame can never repeat a click or carry it over to another screen.
final class TrackpadController: ObservableObject {
    enum Command { case left, double, right, scrollUp, scrollDown, drag }

    let objectWillChange = ObservableObjectPublisher()
    @MainActor fileprivate(set) weak var canvas: DesktopCanvas?
}

@MainActor
extension TrackpadController {
    var dragArmed: Bool { canvas?.dragArmed == true }
    var locating: Bool { canvas?.locating == true }
    func perform(_ command: Command) { canvas?.perform(command) }

    fileprivate func refresh() {
        // Layout and updateUIView can also cancel an armed drag. Publish
        // after the current SwiftUI update, without delaying the release.
        Task { @MainActor [weak self] in self?.objectWillChange.send() }
    }
}

struct DesktopSurface: UIViewRepresentable {
    enum ReadingAction { case toggleTools, hideTools }

    let image: UIImage
    let control: Bool
    @Binding var zoom: CGFloat
    var trackpad = false
    var panMode = false
    var pointer: TrackpadController? = nil
    var horizontalScroll = false
    var swipes: DesktopSwipes? = nil
    var reading: ((ReadingAction) -> Void)? = nil
    var filling = false
    var thumbScrolling = false
    var editing = false
    var isReading: Bool { reading != nil }
    let send: (RemoteInput) -> Void

    func makeUIView(context: Context) -> DesktopCanvas { DesktopCanvas(self) }

    func updateUIView(_ view: DesktopCanvas, context: Context) { view.update(self) }

    static func dismantleUIView(_ view: DesktopCanvas, coordinator: Void) { view.detach() }
}

final class DesktopCanvas: UIView {
    private let picture = UIImageView()
    private var locator: DesktopLocator?
    fileprivate var locating: Bool { locator != nil }
    private let scrollArea = UILabel()
    private let aim = UIImageView(image: UIImage(systemName: "scope"))
    private let loupe = UIView()
    private let detail = UIImageView()
    private let reticle = UIImageView(image: UIImage(systemName: "scope"))
    private let swipePreview = UILabel()
    private var surface: DesktopSurface
    private var zoom: CGFloat = 1
    private var panOnly: Bool { !surface.control || (surface.panMode && cursor == nil && zoom > 1) }
    private var allowsThumbScroll: Bool {
        surface.thumbScrolling && !surface.isReading && !panOnly && cursor == nil && !dragArmed
    }
    private var focus = CGPoint(x: 0.5, y: 0.5)
    private var resizeCenter: CGPoint?
    private var keyboardView: (width: CGFloat, target: CGPoint)?
    private var fillCenter: CGPoint?
    private var cursor: CGPoint?
    private var savedCursor: CGPoint?
    private var readingTapUntil: TimeInterval?
    private var lastTarget: (point: CGPoint, time: TimeInterval)?
    private var viewBounds = CGRect.zero
    // Keep an active field readable as the keyboard arrives. This local
    // scale does not change the requested zoom or the streaming format.
    private var visibleZoom: CGFloat {
        guard let keyboardView, !bounds.isEmpty else { return zoom }
        let fit = DesktopViewport(bounds: bounds, image: surface.image.size, zoom: 1)
        let width = fit.frame.width
        guard width > 0, keyboardView.width > width * zoom + 1 else { return zoom }
        return min(5, keyboardView.width / width)
    }

    private var viewport: DesktopViewport {
        DesktopViewport(bounds: bounds, image: surface.image.size, zoom: visibleZoom, center: focus)
    }

    private enum Mode { case idle, pressing, armed, dragging, pointing, scrolling, panning, pair, swiping }
    private var mode = Mode.idle {
        didSet {
            let wasArmed = oldValue == .armed || oldValue == .dragging
            if wasArmed != dragArmed {
                surface.pointer?.refresh()
                setNeedsLayout()
            }
        }
    }
    fileprivate var dragArmed: Bool { mode == .armed || mode == .dragging }
    private var fingers: [UITouch] = []
    private var hold: Task<Void, Never>?
    private var settleUntil: TimeInterval = 0
    private var pendingMove: CGPoint?
    private var tapRadius: CGFloat { cursor == nil ? 8 : 4 }
    private var cancelledTap = false
    private var start = CGPoint.zero
    private var padOrigin: CGPoint?
    private var target = CGPoint.zero
    private var directTouch = true
    private var stroke = ScrollStroke()
    private var pairGesture: TwoFingerGesture?
    private var initialZoom: CGFloat = 1
    private var anchorOffset = CGPoint.zero
    private var canAddFinger = false
    private var swipeOrigins: [CGPoint] = []
    private var swipeChoice: DesktopSwipes.Choice?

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
        scrollArea.isHidden = true
        scrollArea.isUserInteractionEnabled = false
        scrollArea.backgroundColor = UIColor(Ink.panel)
        scrollArea.layer.cornerRadius = 20
        scrollArea.clipsToBounds = true
        scrollArea.textColor = UIColor(Ink.muted)
        scrollArea.textAlignment = .center
        scrollArea.font = .preferredFont(forTextStyle: .subheadline)
        scrollArea.adjustsFontForContentSizeCategory = true
        scrollArea.adjustsFontSizeToFitWidth = true
        scrollArea.minimumScaleFactor = 0.75
        scrollArea.text = "↕  单指滑动滚屏"
        addSubview(scrollArea)
        addSubview(aim)
        loupe.isHidden = true
        loupe.isUserInteractionEnabled = false
        loupe.clipsToBounds = true
        loupe.backgroundColor = .black
        loupe.layer.cornerRadius = 16
        loupe.layer.borderWidth = 2
        loupe.layer.borderColor = UIColor.white.cgColor
        loupe.addSubview(detail)
        reticle.tintColor = .systemMint
        reticle.bounds.size = CGSize(width: 26, height: 26)
        reticle.layer.shadowOpacity = 1
        reticle.layer.shadowRadius = 1
        reticle.layer.shadowOffset = .zero
        loupe.addSubview(reticle)
        addSubview(loupe)
        swipePreview.font = .preferredFont(forTextStyle: .subheadline)
        swipePreview.adjustsFontForContentSizeCategory = true
        swipePreview.textAlignment = .center
        swipePreview.textColor = .white
        swipePreview.backgroundColor = UIColor.black.withAlphaComponent(0.82)
        swipePreview.layer.cornerRadius = 12
        swipePreview.clipsToBounds = true
        swipePreview.isHidden = true
        addSubview(swipePreview)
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
        let pad = next.control && next.trackpad && !next.isReading
        if next.control != surface.control || pad != (cursor != nil) || zoom != next.zoom ||
            next.panMode != surface.panMode || next.isReading != surface.isReading ||
            next.thumbScrolling != surface.thumbScrolling || next.editing != surface.editing {
            cancelGesture()
        }
        if next.editing && !surface.editing && !next.panMode && !next.filling {
            let recent = lastTarget.flatMap {
                CACurrentMediaTime() - $0.time < 8 && bounds.contains(viewport.position($0.point)) ? $0.point : nil
            }
            if let target = cursor ?? recent ?? (zoom > 1 ? focus : nil) {
                keyboardView = (picture.frame.width, target)
                resizeCenter = resizeCenter ?? focus
            }
        } else if !next.editing && surface.editing {
            keyboardView = nil
            focus = cursor ?? resizeCenter ?? focus
        }
        if next.isReading && !surface.isReading { savedCursor = cursor }
        fillCenter = next.filling ? (fillCenter ?? focus) : nil
        if next.zoom != zoom {
            keyboardView = nil
            resizeCenter = nil
            let firstStep = zoom == 1
            zoom = next.zoom
            if let cursor {
                focus = cursor
            } else if firstStep, !next.isReading, let lastTarget, CACurrentMediaTime() - lastTarget.time < 8 {
                focus = lastTarget.point
            }
        }
        if pad && cursor == nil { cursor = savedCursor ?? focus }
        if !next.isReading || !next.control { savedCursor = nil }
        if !pad { cursor = nil }
        surface = next
        next.pointer?.canvas = self
        picture.image = next.image
        accessibilityTraits = next.isReading ? .button : .image
        accessibilityLabel = next.isReading ? "全屏阅读，显示或隐藏工具" :
            (!next.control ? "远程桌面，仅查看" : (pad ? "远程桌面，触控板模式" : "远程桌面，直触模式"))
        aim.isHidden = !pad || locating
        setNeedsLayout()
    }

    override func accessibilityActivate() -> Bool {
        guard let reading = surface.reading else { return super.accessibilityActivate() }
        reading(.toggleTools)
        return true
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        if bounds != viewBounds {
            cancelGesture()
            // A temporarily clamped center must not replace the position
            // chosen by the user before rotation or a keyboard transition.
            if zoom > 1 && resizeCenter == nil { resizeCenter = focus }
            focus = cursor ?? resizeCenter ?? focus
            if let keyboardView, visibleZoom > zoom { focus = cursor ?? keyboardView.target }
            viewBounds = bounds
        }
        if let fillCenter { focus = fillCenter }
        placePicture()
    }

    private func placePicture() {
        let layout = viewport
        if let locator {
            let frame = locator.preview(surface.image, in: bounds, center: cursor ?? focus)
            picture.frame = locator.target == nil ? layout.frame : frame
            return
        }
        picture.frame = layout.frame
        let area = layout.scrollArea(in: bounds)
        scrollArea.isHidden = area.isEmpty || !allowsThumbScroll
        if !scrollArea.isHidden { scrollArea.frame = area }
        if let center = layout.normalized(CGPoint(x: bounds.midX, y: bounds.midY)) { focus = center }
        if let cursor {
            let p = layout.position(cursor)
            aim.center = CGPoint(x: min(bounds.maxX, max(bounds.minX, p.x)),
                                 y: min(bounds.maxY, max(bounds.minY, p.y)))
            // Never round a stationary target through screen coordinates on
            // each decoded frame. Only an explicit pan can push it offscreen.
            if p != aim.center { self.cursor = layout.normalized(aim.center, clamped: true) ?? cursor }
            if directTouch, visibleZoom < 2.5, mode == .pointing || mode == .dragging {
                // Reuse the current, already cropped frame. No second decode
                // or request for desktop pixels is needed while adjusting.
                loupe.frame = layout.loupeFrame(in: bounds, at: aim.center)
                reticle.center = CGPoint(x: loupe.bounds.midX, y: loupe.bounds.midY)
                let scale = max(2, 3.5 / visibleZoom)
                let w = layout.frame.width * scale, h = layout.frame.height * scale
                detail.frame = CGRect(x: reticle.center.x - cursor.x * w, y: reticle.center.y - cursor.y * h,
                                      width: w, height: h)
                detail.image = surface.image
                loupe.isHidden = false
            }
        }
    }

    func beginLocate(key: CGRect) {
        guard fingers.isEmpty, mode == .idle || mode == .armed,
              let preview = DesktopLocator(area: bounds, image: surface.image.size, key: key,
                                           zoom: zoom, reading: surface.isReading) else { return }
        cancelGesture()
        locator = preview
        scrollArea.isHidden = true
        aim.isHidden = true
        addSubview(preview)
        placePicture()
    }

    func moveLocator(to point: CGPoint) {
        guard let locator else { return }
        locator.select(at: point)
        placePicture()
    }

    func finishLocate(commit: Bool) {
        guard let preview = locator else { return }
        locator = nil
        preview.removeFromSuperview()
        aim.isHidden = cursor == nil
        if commit, let point = preview.target { commitLocation(point, scale: preview.scale) }
        placePicture()
    }

    func stepView(dx: CGFloat, dy: CGFloat) -> Bool {
        guard !locating, fingers.isEmpty, mode == .idle || mode == .armed else { return false }
        cancelGesture()
        let center = cursor ?? focus
        let point = CGPoint(x: min(1, max(0, center.x + dx)), y: min(1, max(0, center.y + dy)))
        commitLocation(point, scale: zoom > 1 ? zoom : 2.5)
        placePicture()
        return true
    }

    private func commitLocation(_ point: CGPoint, scale: CGFloat) {
        resizeCenter = nil
        focus = point
        if cursor != nil { cursor = point }
        if fillCenter != nil { fillCenter = point }
        if zoom != scale {
            zoom = scale
            surface.zoom = zoom
        }
    }

    /// Keep the chosen desktop pixel under a moving fingertip or pinch midpoint.
    private func keep(_ anchor: CGPoint, at point: CGPoint) {
        let frame = viewport.frame
        guard !frame.isEmpty else { return }
        resizeCenter = nil
        focus = CGPoint(x: anchor.x + (bounds.midX - point.x) / frame.width,
                        y: anchor.y + (bounds.midY - point.y) / frame.height)
        placePicture()
        // A rotation can fit either axis in full. Retain the reader's
        // position along it until a new pan is possible on that axis.
        if frame.width > bounds.width + 0.01 { fillCenter?.x = focus.x }
        if frame.height > bounds.height + 0.01 { fillCenter?.y = focus.y }
    }

    @objc private func deactivate(_ notification: Notification) {
        fingers.removeAll()
        cancelGesture()
    }

    func cancelGesture() {
        finishLocate(commit: false)
        padOrigin = nil
        loupe.isHidden = true
        detail.image = nil
        hold?.cancel()
        hold = nil
        pendingMove = nil
        cancelledTap = false
        readingTapUntil = nil
        stroke = ScrollStroke()
        pairGesture = nil
        swipeOrigins.removeAll()
        swipeChoice = nil
        swipePreview.isHidden = true
        canAddFinger = false
        let dragging = mode == .dragging
        mode = .idle
        if dragging { surface.send(.release) }
    }

    fileprivate func perform(_ command: TrackpadController.Command) {
        guard !locating, !surface.isReading, !panOnly, !viewport.frame.isEmpty else { return }
        if command == .drag && dragArmed { return cancelGesture() }
        guard fingers.isEmpty, mode == .idle || mode == .armed else { return }
        if command == .drag {
            mode = .armed
            return
        }
        guard let cursor else { return }
        mode = .idle
        target = cursor
        let x = Double(cursor.x), y = Double(cursor.y)
        switch command {
        case .drag: break
        case .left: click(.tap(x: x, y: y))
        case .double: click(.double(x: x, y: y))
        case .right: click(.right(x: x, y: y))
        case .scrollUp: surface.send(.scroll(x: x, y: y, dy: -1))
        case .scrollDown: surface.send(.scroll(x: x, y: y, dy: 1))
        }
    }

    private func click(_ action: RemoteInput) {
        lastTarget = (target, CACurrentMediaTime())
        keyboardView?.target = target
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
        if locating { return cancelGesture() }
        let fresh = fingers.isEmpty
        // Preserve the correspondence between current and initial points.
        fingers.append(contentsOf: touches)
        // Once any finger leaves a pinch, ignore the rest until all lift.
        if !fresh && mode == .idle { return }
        if fingers.count >= 3 { return beginSwipe(at: locations) }
        if fingers.count == 2 { return beginPair(pair) }
        guard fingers.count == 1, let touch = touches.first else { return cancelGesture() }
        beginFinger(at: touch.location(in: self), directTouch: touch.type == .direct)
    }

    func beginFinger(at location: CGPoint, directTouch: Bool = true) {
        start = location
        padOrigin = directTouch && cursor != nil ? location : nil
        self.directTouch = directTouch || surface.isReading
        if surface.isReading { readingTapUntil = CACurrentMediaTime() + 0.55 }
        if directTouch, allowsThumbScroll, !scrollArea.isHidden,
           scrollArea.frame.contains(start), let point = viewport.normalized(start, reading: true) {
            // A contact starting here can never arm a click or long press,
            // even if the user slides onto the image before lifting.
            target = point
            mode = .scrolling
            return
        }
        guard !panOnly, let point = cursor ?? viewport.normalized(start, reading: surface.isReading) else {
            mode = .panning
            target = focus
            return
        }
        target = point
        // Arming is local. A stationary contact cancels without pressing
        // either button, even when held beyond the long-press threshold.
        if mode == .armed { return }
        mode = .pressing
        settleUntil = CACurrentMediaTime() + 0.045
        if surface.isReading { return }
        hold = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(550)) } catch { return }
            guard let self, !Task.isCancelled, self.mode == .pressing else { return }
            self.mode = .idle
            self.click(.right(x: Double(self.target.x), y: Double(self.target.y)))
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard mode != .idle else { return }
        if mode == .swiping { return moveSwipe(to: locations) }
        if mode == .pair { return movePair(to: pair) }
        guard let touch = fingers.first else { return }
        moveFinger(to: touch.location(in: self))
    }

    // Apply the same curve as the browser to the total displacement.
    // Ordinary strokes pass through unchanged after the first 16 points.
    private func padPosition(_ point: CGPoint) -> CGPoint {
        guard let origin = padOrigin else { return point }
        let dx = point.x - origin.x, dy = point.y - origin.y
        let distance = hypot(dx, dy)
        guard distance < 16 else { padOrigin = nil; return point }
        let t = max(0, (distance - 6) / 10)
        let gain = 0.25 + 0.75 * t * t * (3 - 2 * t)
        return CGPoint(x: origin.x + dx * gain, y: origin.y + dy * gain)
    }

    func moveFinger(to p: CGPoint, settled: Bool = false) {
        let dx = p.x - start.x, dy = p.y - start.y
        if readingTapUntil != nil {
            guard hypot(dx, dy) >= 8 else { return }
            readingTapUntil = nil
            surface.reading?(.hideTools)
        }
        if mode == .panning && panOnly {
            keep(target, at: CGPoint(x: bounds.midX + dx, y: bounds.midY + dy))
        }
        if mode == .pressing || mode == .armed {
            let distance = hypot(dx, dy)
            guard distance >= tapRadius else {
                if pendingMove != nil {
                    hold?.cancel()
                    pendingMove = nil
                    cancelledTap = true
                }
                return
            }
            hold?.cancel()
            // A second finger can land just after a small initial move.
            // Defer only that move, and flush it immediately on lift.
            let remaining = settleUntil - CACurrentMediaTime()
            if !settled, mode == .pressing, distance < 16, remaining > 0 {
                pendingMove = p
                hold = Task { [weak self] in
                    do { try await Task.sleep(for: .seconds(remaining)) } catch { return }
                    guard let self, !Task.isCancelled, self.mode == .pressing else { return }
                    self.moveFinger(to: p, settled: true)
                }
                return
            }
            pendingMove = nil
            if mode == .armed || (cursor == nil && !directTouch) {
                mode = .dragging
                surface.send(.down(x: Double(target.x), y: Double(target.y)))
            } else {
                mode = cursor == nil ? .scrolling : .pointing
            }
        }
        if mode == .scrolling {
            stroke.move(dx: -dx, dy: -dy, at: target, horizontal: surface.horizontalScroll).forEach(surface.send)
        } else if mode == .dragging, cursor == nil, let point = viewport.normalized(p, clamped: true) {
            surface.send(.move(x: Double(point.x), y: Double(point.y)))
        } else if let cursor, mode == .pointing || mode == .dragging {
            let frame = viewport.frame
            guard !frame.isEmpty else { return }
            let next = padPosition(p)
            let dx = next.x - start.x, dy = next.y - start.y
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
            start = next
            surface.send(.move(x: Double(point.x), y: Double(point.y)))
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        if mode == .pair { movePair(to: pair) }
        if mode == .swiping { moveSwipe(to: locations) }
        fingers.removeAll { touches.contains($0) }
        guard let touch = touches.first else { return cancelGesture() }
        endFinger(at: touch.location(in: self))
    }

    func endFinger(at p: CGPoint) {
        if let pendingMove {
            // A lift back at the start cancels the stroke. Otherwise use
            // the buffered motion, so lift jitter cannot add wheel ticks.
            guard hypot(p.x - start.x, p.y - start.y) >= tapRadius else { return cancelGesture() }
            moveFinger(to: pendingMove, settled: true)
        }
        if let reading = surface.reading {
            if let readingTapUntil, CACurrentMediaTime() < readingTapUntil,
               hypot(p.x - start.x, p.y - start.y) < 8 { reading(.toggleTools) }
        } else if mode == .swiping, let choice = swipeChoice, surface.control {
            surface.send(.jwm(choice.action))
        } else if mode == .pressing && !cancelledTap && (cursor != nil || viewport.normalized(p) != nil) {
            click(.tap(x: Double(target.x), y: Double(target.y)))
        } else if mode == .dragging, let point = cursor ?? viewport.normalized(p, clamped: true) {
            mode = .idle
            surface.send(.up(x: Double(point.x), y: Double(point.y)))
        }
        cancelGesture()
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        fingers.removeAll { touches.contains($0) }
        cancelGesture()
    }

    private var locations: [CGPoint] { fingers.map { $0.location(in: self) } }
    private var pair: TouchPair {
        TouchPair(a: fingers[0].location(in: self), b: fingers[1].location(in: self))
    }

    func beginPair(_ pair: TouchPair) {
        let layout = viewport
        let eligible = !panOnly && (mode == .idle || mode == .pressing || mode == .pointing || mode == .scrolling) &&
            (surface.isReading || cursor != nil || (layout.normalized(pair.a) != nil && layout.normalized(pair.b) != nil))
        cancelGesture()
        surface.reading?(.hideTools)
        mode = .pair
        canAddFinger = eligible && !surface.isReading
        start = pair.center
        initialZoom = visibleZoom
        let scrollTarget = cursor ?? layout.normalized(start, reading: surface.isReading)
        pairGesture = TwoFingerGesture(initial: pair, scrollTarget: eligible ? scrollTarget : nil,
                                       horizontalScroll: surface.horizontalScroll)
        // A pinch in the letterbox magnifies the cursor or the nearest
        // edge. Preserve its distance to the midpoint to avoid a jump.
        target = layout.normalized(start) ?? cursor ?? layout.normalized(start, clamped: true) ?? focus
        let anchor = layout.position(target)
        anchorOffset = CGPoint(x: anchor.x - start.x, y: anchor.y - start.y)
    }

    func movePair(to pair: TouchPair) {
        guard let actions = pairGesture?.move(pair), let gesture = pairGesture else { return }
        let p = pair.center
        if gesture.mode != .pending ||
            hypot(pair.a.x - gesture.initial.a.x, pair.a.y - gesture.initial.a.y) >= ScrollStroke.firstStep ||
            hypot(pair.b.x - gesture.initial.b.x, pair.b.y - gesture.initial.b.y) >= ScrollStroke.firstStep {
            canAddFinger = false
        }
        if gesture.mode == .pinching {
            keyboardView = nil
            let scale = min(5, initialZoom * pair.distance / max(1, gesture.initial.distance))
            let next: CGFloat = scale < 1.005 ? 1 : scale
            if zoom != next {
                zoom = next
                surface.zoom = next
            }
        } else if gesture.scrollTarget != nil {
            actions.forEach(surface.send)
            return
        } else if !panOnly || zoom == 1 { return }
        keep(target, at: CGPoint(x: p.x + anchorOffset.x, y: p.y + anchorOffset.y))
    }

    func beginSwipe(at points: [CGPoint]) {
        guard !surface.isReading, !panOnly, surface.swipes != nil, (3...5).contains(points.count),
              mode == .idle || mode == .pressing || canAddFinger,
              cursor != nil || points.allSatisfy({ viewport.normalized($0) != nil })
        else { return cancelGesture() }
        cancelGesture()
        mode = .swiping
        swipeOrigins = points
        canAddFinger = true
    }

    func moveSwipe(to points: [CGPoint]) {
        guard mode == .swiping, points.count == swipeOrigins.count else { return }
        let deltas = zip(points, swipeOrigins).map { CGPoint(x: $0.x - $1.x, y: $0.y - $1.y) }
        if deltas.contains(where: { hypot($0.x, $0.y) >= ScrollStroke.firstStep }) { canAddFinger = false }
        let choice = surface.swipes?.choice(for: deltas)
        guard choice != swipeChoice else { return }
        swipeChoice = choice
        swipePreview.isHidden = choice == nil
        guard let choice else { return }
        swipePreview.text = "松手执行 · " + choice.label
        swipePreview.sizeToFit()
        swipePreview.bounds.size.width = min(bounds.width, swipePreview.bounds.width + 28)
        swipePreview.bounds.size.height += 16
        swipePreview.center = CGPoint(x: bounds.midX, y: 12 + swipePreview.bounds.midY)
        UISelectionFeedbackGenerator().selectionChanged()
    }
}
#endif
