#if os(iOS)
import SwiftUI
import UIKit

/// Keep taps, keyboard activation and VoiceOver on the standard button.
/// A stroke that leaves it is tracked in the canvas's coordinate space.
struct DesktopZoomKey: UIViewRepresentable {
    let pointer: TrackpadController
    let zoom: CGFloat
    let toggle: () -> Void

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeUIView(context: Context) -> UIButton {
        let button = UIButton(type: .system)
        button.titleLabel?.font = UIFontMetrics(forTextStyle: .subheadline).scaledFont(
            for: .monospacedDigitSystemFont(ofSize: 15, weight: .semibold))
        button.titleLabel?.adjustsFontForContentSizeCategory = true
        button.titleLabel?.adjustsFontSizeToFitWidth = true
        button.titleLabel?.minimumScaleFactor = 0.7
        button.tintColor = UIColor(Ink.accent)
        button.accessibilityHint = "按住滑进定位图，松手查看选区。滑回按钮取消。"
        let handler = context.coordinator
        let steps: [(String, CGFloat, CGFloat)] = [
            ("向左查看", -0.1, 0), ("向右查看", 0.1, 0),
            ("向上查看", 0, -0.1), ("向下查看", 0, 0.1)
        ]
        button.accessibilityCustomActions = steps.map { name, dx, dy in
            UIAccessibilityCustomAction(name: name) { [weak handler] _ in
                handler?.key.pointer.canvas?.stepView(dx: dx, dy: dy) ?? false
            }
        }
        button.addTarget(handler, action: #selector(Coordinator.tap), for: .primaryActionTriggered)
        let hold = UILongPressGestureRecognizer(target: handler, action: #selector(Coordinator.locate(_:)))
        hold.minimumPressDuration = 0.28
        let slide = UIPanGestureRecognizer(target: handler, action: #selector(Coordinator.locate(_:)))
        slide.maximumNumberOfTouches = 1
        button.addGestureRecognizer(hold)
        button.addGestureRecognizer(slide)
        return button
    }

    func updateUIView(_ button: UIButton, context: Context) {
        context.coordinator.key = self
        button.isEnabled = context.environment.isEnabled
        let percent = "\(Int((zoom * 100).rounded()))%"
        if button.currentTitle != percent {
            button.setTitle(percent, for: .normal)
            button.accessibilityLabel = zoom > 1 ? "还原画面" : "放大至 250%"
            button.accessibilityValue = percent
        }
    }

    static func dismantleUIView(_ button: UIButton, coordinator: Coordinator) {
        coordinator.finish(false)
    }

    @MainActor
    final class Coordinator: NSObject {
        var key: DesktopZoomKey
        weak var canvas: DesktopCanvas?
        weak var activeGesture: UIGestureRecognizer?

        init(_ key: DesktopZoomKey) { self.key = key }

        @objc func tap() { key.toggle() }

        @objc func locate(_ gesture: UIGestureRecognizer) {
            switch gesture.state {
            case .began:
                guard let button = gesture.view, let view = key.pointer.canvas else { return }
                activeGesture = gesture
                canvas = view
                view.beginLocate(key: view.convert(button.bounds, from: button))
            case .changed, .ended: break
            case .cancelled, .failed:
                if gesture === activeGesture { finish(false) }
                return
            default: return
            }
            guard let canvas else { return }
            canvas.moveLocator(to: gesture.location(in: canvas))
            if gesture.state == .ended { finish(true) }
        }

        func finish(_ commit: Bool) {
            canvas?.finishLocate(commit: commit)
            canvas = nil
            activeGesture = nil
        }
    }
}

/// A temporary overview of the image already authorized for this display.
/// The outlined window and the full-size preview share the final crop math.
final class DesktopLocator: UIView {
    let scale: CGFloat
    private let map: CGRect
    private let thumbnail = UIImageView()
    private let title = UILabel()
    private let windowOutline = UIView()
    private(set) var target: CGPoint?

    init?(area: CGRect, image: CGSize, key: CGRect, zoom: CGFloat, reading: Bool) {
        guard image.width > 0, image.height > 0 else { return nil }
        let ratio = image.width / image.height
        let bottom = reading ? key.minY - 38 : area.maxY
        let width = min(264, area.width - 32, min(172, bottom - area.minY - 58) * ratio)
        guard width >= 24 else { return nil }
        let height = width / ratio
        let center = area.width < 520 && key.minX >= area.minX ? area.midX : key.midX
        let x = max(area.minX + 14, min(area.maxX - width - 14, center - width / 2))
        let y = key.minY < area.minY && key.midX >= area.minX ? area.minY + 41 : bottom - height - 14
        map = CGRect(x: x, y: y, width: width, height: height)
        scale = zoom > 1 ? zoom : 2.5
        super.init(frame: CGRect(x: x - 6, y: y - 33, width: width + 12, height: height + 39))
        isUserInteractionEnabled = false
        backgroundColor = UIColor(Ink.panel)
        layer.cornerRadius = 14
        layer.borderWidth = 1
        layer.borderColor = UIColor(Ink.accent).cgColor
        title.frame = CGRect(x: 6, y: 4, width: width, height: 25)
        title.textAlignment = .center
        title.font = .preferredFont(forTextStyle: .footnote)
        title.adjustsFontSizeToFitWidth = true
        thumbnail.frame = CGRect(x: 6, y: 33, width: width, height: height)
        thumbnail.clipsToBounds = true
        thumbnail.layer.cornerRadius = 8
        windowOutline.layer.borderWidth = 2
        windowOutline.layer.borderColor = UIColor.systemMint.cgColor
        windowOutline.backgroundColor = UIColor.systemMint.withAlphaComponent(0.13)
        thumbnail.addSubview(windowOutline)
        addSubview(title)
        addSubview(thumbnail)
    }

    required init?(coder: NSCoder) { return nil }

    func select(at point: CGPoint) {
        guard map.contains(point) else { target = nil; return }
        target = CGPoint(x: (point.x - map.minX) / map.width, y: (point.y - map.minY) / map.height)
    }

    func preview(_ image: UIImage, in area: CGRect, center: CGPoint) -> CGRect {
        let percent = "\(Int((scale * 100).rounded()))%"
        let hint = target == nil ? "滑入定位图" : "松手定位"
        title.text = map.width < 150 ? percent : "\(hint) · \(percent)"
        title.textColor = target == nil ? .white : UIColor(Ink.accent)
        thumbnail.image = image
        let frame = DesktopViewport(bounds: area, image: image.size, zoom: scale, center: target ?? center).frame
        let visible = area.intersection(frame)
        if !visible.isEmpty {
            windowOutline.frame = CGRect(x: (visible.minX - frame.minX) * map.width / frame.width,
                                         y: (visible.minY - frame.minY) * map.height / frame.height,
                                         width: visible.width * map.width / frame.width,
                                         height: visible.height * map.height / frame.height)
        }
        return frame
    }
}
#endif
