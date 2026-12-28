import SwiftUI

enum Ink {
    static let background = Color(red: 0.039, green: 0.070, blue: 0.105)
    static let panel = Color(red: 0.080, green: 0.125, blue: 0.166)
    static let edge = Color(red: 0.153, green: 0.206, blue: 0.246)
    static let accent = Color(red: 0.447, green: 0.875, blue: 0.800)
    static let muted = Color(red: 0.65, green: 0.72, blue: 0.765)
    static let secondary = Color(red: 0.53, green: 0.61, blue: 0.67)
    static let warning = Color(red: 1.0, green: 0.68, blue: 0.52)
}

/// Same tile geometry and colors as tools/phone/icon.svg.
struct JWMMark: View {
    var body: some View {
        HStack(spacing: 2) {
            ZStack {
                Rectangle().fill(Ink.accent)
                Path { p in
                    p.move(to: CGPoint(x: 10.5, y: 6))
                    p.addLine(to: CGPoint(x: 10.5, y: 14))
                    p.addCurve(to: CGPoint(x: 4.4, y: 14), control1: CGPoint(x: 10.5, y: 18.4),
                               control2: CGPoint(x: 4.4, y: 18.4))
                }.stroke(Ink.background, lineWidth: 3)
            }.frame(width: 15, height: 24)
            VStack(spacing: 2) {
                Rectangle().fill(Ink.accent)
                Rectangle().fill(Ink.accent)
            }.frame(width: 10, height: 24)
        }.frame(width: 27, height: 24)
    }
}

private struct Landscape: View {
    let width: CGFloat
    let height: CGFloat
    let phone: Bool

    var body: some View {
        ZStack {
            LinearGradient(colors: [Color(red: 0.04, green: 0.22, blue: 0.29),
                                    Color(red: 0.20, green: 0.68, blue: 0.66), Ink.accent],
                           startPoint: .top, endPoint: .bottom)
            Circle().fill(Color(red: 0.82, green: 1, blue: 0.92))
                .frame(width: height * 0.245, height: height * 0.245)
                .offset(x: width * (phone ? 0.06 : 0.13), y: -height * 0.12)
            ForEach(0..<4, id: \.self) { layer in
                ridge(layer).fill(shade(layer))
            }
        }
        .frame(width: width, height: height)
        .clipShape(RoundedRectangle(cornerRadius: phone ? 8 : 4))
    }

    private func shade(_ index: Int) -> Color {
        [Color(red: 0.15, green: 0.56, blue: 0.55),
         Color(red: 0.06, green: 0.41, blue: 0.45),
         Color(red: 0.025, green: 0.26, blue: 0.33),
         Color(red: 0.025, green: 0.14, blue: 0.22)][index]
    }

    private func ridge(_ index: Int) -> Path {
        let heights: [[CGFloat]] = [
            [52, 39, 46, 37, 43, 56, 52, 46, 54, 48, 41, 50, 56],
            [57, 44, 49, 61, 55, 54, 62, 67, 60, 49, 57, 44, 40],
            [50, 56, 61, 66, 71, 74, 69, 64, 66, 62, 53, 58, 48],
            [63, 71, 76, 78, 85, 83, 78, 79, 73, 72, 67, 69, 63]
        ]
        return Path { path in
            path.move(to: CGPoint(x: 0, y: height))
            for i in 0...12 {
                let fraction = CGFloat(i) / 12
                let j = phone ? 3 + i / 2 : i
                let value = heights[index][j] + (phone && i % 2 == 1 ? 2 : 0)
                path.addLine(to: CGPoint(x: width * fraction, y: height * value / 100))
            }
            path.addLine(to: CGPoint(x: width, y: height))
            path.closeSubpath()
        }
    }
}

struct PairingArtwork: View {
    var body: some View {
        ZStack {
            Circle().fill(RadialGradient(colors: [Ink.accent.opacity(0.17), Ink.accent.opacity(0)],
                                         center: .center, startRadius: 14, endRadius: 151))
                .frame(width: 304, height: 304)
            // A dashed orbit links both pieces of hardware.
            Ellipse().stroke(Ink.accent.opacity(0.36), style: StrokeStyle(lineWidth: 1.2, dash: [4, 6]))
                .frame(width: 294, height: 117).rotationEffect(.degrees(-18))
            Ellipse().fill(Color.black.opacity(0.25)).frame(width: 226, height: 12).offset(y: 79)
            stars
            ZStack {
                Rectangle().fill(Ink.edge).frame(width: 27, height: 23).offset(y: 70)
                RoundedRectangle(cornerRadius: 3).fill(Ink.secondary).frame(width: 74, height: 5).offset(y: 80)
                RoundedRectangle(cornerRadius: 11).fill(Ink.panel)
                    .frame(width: 194, height: 126)
                    .overlay(RoundedRectangle(cornerRadius: 11).stroke(Ink.secondary, lineWidth: 1.5))
                Landscape(width: 180, height: 104, phone: false).offset(y: -4)
                Circle().fill(Ink.accent).frame(width: 3, height: 3).offset(y: 56)
            }.offset(x: -19, y: -12)
            ZStack {
                RoundedRectangle(cornerRadius: 13).fill(Ink.background)
                    .frame(width: 63, height: 118)
                    .overlay(RoundedRectangle(cornerRadius: 13).stroke(Ink.accent, lineWidth: 1.5))
                Landscape(width: 53, height: 108, phone: true)
                Capsule().fill(Ink.background).frame(width: 19, height: 5).offset(y: -49)
                Capsule().fill(Color.white).frame(width: 22, height: 2).offset(y: 49)
            }.offset(x: 82, y: 22)
            ZStack {
                Circle().fill(Ink.background).frame(width: 44, height: 44)
                Circle().fill(Ink.accent).frame(width: 36, height: 36)
                Path { p in
                    for i in 0..<3 {
                        let x = CGFloat(10 - 3 * i)
                        let y = CGFloat(4 + 4 * i)
                        p.move(to: CGPoint(x: 12 - x, y: y + 4))
                        p.addQuadCurve(to: CGPoint(x: 12 + x, y: y + 4), control: CGPoint(x: 12, y: y - x * 0.7))
                    }
                }.stroke(Ink.background, style: StrokeStyle(lineWidth: 2.3, lineCap: .round))
                    .frame(width: 24, height: 22)
                Circle().fill(Ink.background).frame(width: 3, height: 3).offset(y: 8)
            }.offset(x: 42, y: 29)
        }.frame(width: 300, height: 204)
            .allowsHitTesting(false).accessibilityHidden(true)
    }

    private var stars: some View {
        Path { p in
            for (x, y, n) in [(28, 60, 4), (61, 18, 2), (239, 35, 5), (280, 104, 3), (50, 167, 3), (192, 12, 2)] {
                p.move(to: CGPoint(x: x - n, y: y))
                p.addLine(to: CGPoint(x: x + n, y: y))
                p.move(to: CGPoint(x: x, y: y - n))
                p.addLine(to: CGPoint(x: x, y: y + n))
            }
        }.stroke(Ink.accent.opacity(0.8), lineWidth: 1.4)
            .frame(width: 300, height: 204)
    }
}

struct ScanMark: View {
    var body: some View {
        Path { p in
            for x in [0, 1] {
                for y in [0, 1] {
                    let a = CGFloat(x * 20 + 1), b = CGFloat(y * 20 + 1)
                    p.move(to: CGPoint(x: a, y: b + (y == 0 ? 5 : -5)))
                    p.addLine(to: CGPoint(x: a, y: b))
                    p.addLine(to: CGPoint(x: a + (x == 0 ? 5 : -5), y: b))
                    if x * y == 0 { p.addRect(CGRect(x: 5 + 7*x, y: 5 + 7*y, width: 4, height: 4)) }
                }
            }
            p.move(to: CGPoint(x: 12, y: 12))
            p.addLine(to: CGPoint(x: 16, y: 12))
            p.addLine(to: CGPoint(x: 16, y: 16))
            p.move(to: CGPoint(x: 12, y: 15))
            p.addLine(to: CGPoint(x: 12, y: 16))
        }.stroke(style: StrokeStyle(lineWidth: 1.8, lineCap: .round, lineJoin: .round))
            .frame(width: 22, height: 22).accessibilityHidden(true)
    }
}
