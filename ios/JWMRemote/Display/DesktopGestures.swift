import Foundation

/// Keep contact identity stable so one moving finger is distinguishable
/// from two fingers travelling together, even on a diagonal.
struct TouchPair {
    let a, b: CGPoint
    var center: CGPoint { CGPoint(x: (a.x + b.x) / 2, y: (a.y + b.y) / 2) }
    var distance: CGFloat { hypot(a.x - b.x, a.y - b.y) }
}

/// Only treat a pair as a wheel when both fingers agree on the axis.
struct TwoFingerGesture {
    enum Mode { case pending, pinching, vertical, horizontal }
    let initial: TouchPair
    let scrollTarget: CGPoint?
    let horizontalScroll: Bool
    private var pinching = false
    private var stroke = ScrollStroke()

    var mode: Mode {
        if pinching { return .pinching }
        guard let axis = stroke.axis else { return .pending }
        return axis == .horizontal ? .horizontal : .vertical
    }

    init(initial: TouchPair, scrollTarget: CGPoint?, horizontalScroll: Bool) {
        self.initial = initial
        self.scrollTarget = scrollTarget
        self.horizontalScroll = horizontalScroll
    }

    mutating func move(_ pair: TouchPair) -> [RemoteInput] {
        guard !pinching else { return [] }
        let dx = initial.center.x - pair.center.x
        let dy = initial.center.y - pair.center.y
        var horizontal = horizontalScroll, vertical = true
        if stroke.axis == nil {
            let span = abs(pair.distance - initial.distance)
            let ax = pair.a.x - initial.a.x, ay = pair.a.y - initial.a.y
            let bx = pair.b.x - initial.b.x, by = pair.b.y - initial.b.y
            // Fingers moving in parallel can change their separation
            // considerably when one leads. Allow an anchored pinch, too.
            let a = hypot(ax, ay), b = hypot(bx, by)
            let both = min(a, b) >= 2
            let parallel = both && ax * bx + ay * by >= 0.5 * a * b
            if !parallel && span >= max(both ? 10 : 28, hypot(dx, dy) * 1.2) {
                pinching = true
                return []
            }
            guard both else { return [] }
            horizontal = horizontalScroll && ax * bx > 0
            vertical = ay * by > 0
        }
        guard let point = scrollTarget else { return [] }
        return stroke.move(dx: dx, dy: dy, at: point, horizontal: horizontal, vertical: vertical)
    }
}

/// One or two fingers use the same thresholds and natural scrolling
/// direction. Keep targeting the initial touch, midpoint or crosshair.
struct ScrollStroke {
    enum Axis { case vertical, horizontal }
    static let firstStep: CGFloat = 12
    private static let wheelStep: CGFloat = 28
    private(set) var axis: Axis?
    private var sign: CGFloat = 0
    private var peak: CGFloat = 0
    private var next: CGFloat = 0

    mutating func move(dx: CGFloat, dy: CGFloat, at point: CGPoint,
                       horizontal: Bool, vertical: Bool = true) -> [RemoteInput] {
        if axis == nil {
            if vertical, abs(dy) >= max(Self.firstStep, abs(dx) * 1.25) {
                axis = .vertical
            } else if horizontal, abs(dx) >= max(Self.firstStep, abs(dy) * 1.25) {
                axis = .horizontal
            }
        }
        guard let axis else { return [] }
        let travel = axis == .horizontal ? dx : dy
        // Reverse from the furthest point. A partial wheel step in the old
        // direction should never eat the first step of a reversal.
        if sign == 0 || (peak - travel) * sign >= Self.firstStep {
            sign = travel > peak ? 1 : -1
            next = peak + sign * Self.firstStep
        }
        if (travel - peak) * sign > 0 { peak = travel }
        let past = (travel - next) * sign
        guard past >= 0 else { return [] }
        var ticks = 1 + Int(past / Self.wheelStep)
        next += sign * CGFloat(ticks) * Self.wheelStep
        var actions: [RemoteInput] = []
        while ticks > 0 {
            let batch = min(ticks, RemoteInput.maxScroll)
            let amount = Int(sign) * batch
            actions.append(.scroll(x: Double(point.x), y: Double(point.y),
                                   dx: axis == .horizontal ? amount : 0, dy: axis == .vertical ? amount : 0))
            ticks -= batch
        }
        return actions
    }
}

/// Swipe choices are a subset of the desktop's advertised shortcuts.
struct DesktopSwipes {
    struct Configuration: Decodable {
        struct Binding: Decodable {
            let fingers: Int
            let direction, action: String
        }
        let threshold: CGFloat
        let bindings: [Binding]
    }

    struct Choice: Equatable {
        let fingers: Int
        let direction, action, label: String
    }

    let threshold: CGFloat
    let choices: [Choice]

    init?(_ config: Configuration?, labels: [String: String]) {
        guard let config, config.threshold.isFinite, config.threshold > 0 else { return nil }
        threshold = config.threshold
        choices = config.bindings.compactMap { item in
            guard (3...5).contains(item.fingers), ["left", "right", "up", "down"].contains(item.direction),
                  let label = labels[item.action] else { return nil }
            return Choice(fingers: item.fingers, direction: item.direction, action: item.action, label: label)
        }
        if choices.isEmpty { return nil }
    }

    func choice(for deltas: [CGPoint]) -> Choice? {
        guard (3...5).contains(deltas.count) else { return nil }
        let dx = deltas.reduce(CGFloat.zero) { $0 + $1.x } / CGFloat(deltas.count)
        let dy = deltas.reduce(CGFloat.zero) { $0 + $1.y } / CGFloat(deltas.count)
        let horizontal = abs(dx) >= abs(dy)
        let travel = horizontal ? dx : dy
        guard abs(travel) >= max(threshold, 1.5 * abs(horizontal ? dy : dx)),
              deltas.allSatisfy({ (travel > 0 ? 1 : -1) * (horizontal ? $0.x : $0.y) >= threshold / 2 })
        else { return nil }
        let direction = horizontal ? (dx < 0 ? "left" : "right") : (dy < 0 ? "up" : "down")
        return choices.first { $0.fingers == deltas.count && $0.direction == direction }
    }
}
