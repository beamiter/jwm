#if os(iOS)
import CoreGraphics
import Foundation

enum JWMError: LocalizedError {
    case certificate(String)
    case needsPIN
    case invalidResponse
    case keychain
    case locked
    case http(Int)

    var errorDescription: String? {
        switch self {
        case .certificate: return "请在电脑上核对证书的 SHA-256 指纹。"
        case .needsPIN: return "请输入电脑上的 8 位配对码，或扫描新的配对二维码。"
        case .invalidResponse: return "无法识别电脑的响应，请检查 JWM 手机共享地址。"
        case .keychain: return "无法访问钥匙串，请解锁设备后重试。"
        case .locked: return "电脑已锁屏，请在电脑上解锁后重新连接。"
        case .http(401): return "配对码或授权无效，请重新配对。"
        case .http(403): return "电脑未授权此操作。"
        case .http(404): return "找不到此入口，请检查电脑的共享方式和地址。"
        case .http(409): return "电脑正在共享屏幕或已配对，请检查电脑后重试。"
        case .http(413): return "发送的内容太长，请分段发送。"
        case .http(422): return "电脑无法执行此操作，请检查输入内容。"
        case .http(423): return "电脑正在邀请其他设备，请稍后重试。"
        case .http(429): return "操作受限，请稍后重试。若配对码已停用，请重新生成。"
        case .http(let status): return "电脑未完成请求（HTTP \(status)）。"
        }
    }
}

struct JWMFrame {
    let data: Data
    let revision: UInt32
}

/// A local view of the already authorized desktop. The host always sends
/// the same root image and accepts coordinates relative to that root.
struct JWMMonitor: Identifiable, Hashable, Sendable {
    let id: Int
    let name: String
    let primary: Bool
    let x, y, width, height: Int
    private let desktopWidth, desktopHeight: Int

    var normalizedBounds: CGRect {
        CGRect(x: CGFloat(x) / CGFloat(desktopWidth), y: CGFloat(y) / CGFloat(desktopHeight),
               width: CGFloat(width) / CGFloat(desktopWidth), height: CGFloat(height) / CGFloat(desktopHeight))
    }

    func pixelRect(in size: CGSize) -> CGRect {
        guard size.width.isFinite, size.height.isFinite, size.width >= 1, size.height >= 1 else { return .zero }
        // Round shared edges identically in the overview and detail images.
        // A tiny output may be represented by just one pixel at low resolution.
        let w = size.width.rounded(.down), h = size.height.rounded(.down)
        let left = min(w - 1, (CGFloat(x) * w / CGFloat(desktopWidth)).rounded())
        let top = min(h - 1, (CGFloat(y) * h / CGFloat(desktopHeight)).rounded())
        let right = min(w, (CGFloat(x + width) * w / CGFloat(desktopWidth)).rounded())
        let bottom = min(h, (CGFloat(y + height) * h / CGFloat(desktopHeight)).rounded())
        return CGRect(x: left, y: top, width: max(1, right - left), height: max(1, bottom - top))
    }

    fileprivate func desktopPoint(_ u: Double, _ v: Double) -> (Double, Double) {
        // Pointer coordinates span the first through the last pixel inclusively.
        ((Double(x) + u * Double(width - 1)) / Double(desktopWidth - 1),
         (Double(y) + v * Double(height - 1)) / Double(desktopHeight - 1))
    }

    /// Layout is an optional capability. An unknown version or any invalid
    /// output disables cropping for the whole grant, even in view-only mode.
    fileprivate struct Layout: Decodable {
        private struct Source: Decodable {
            struct Output: Decodable {
                let name: String
                let primary: Bool?
                let origin, size: [UInt16]
            }
            let schemaVersion, width, height: UInt16
            let monitors: [Output]
        }

        let monitors: [JWMMonitor]

        init(from decoder: Decoder) {
            guard let source = try? Source(from: decoder), source.schemaVersion == 1,
                  source.width > 1, source.height > 1, (2...16).contains(source.monitors.count)
            else { monitors = []; return }
            let width = Int(source.width), height = Int(source.height)
            var outputs: [JWMMonitor] = []
            for (index, output) in source.monitors.enumerated() {
                guard !output.name.isEmpty, output.origin.count == 2, output.size.count == 2
                else { monitors = []; return }
                let x = Int(output.origin[0]), y = Int(output.origin[1])
                let w = Int(output.size[0]), h = Int(output.size[1])
                guard w > 1, h > 1, x + w <= width, y + h <= height
                else { monitors = []; return }
                outputs.append(JWMMonitor(id: index, name: output.name, primary: output.primary == true,
                                          x: x, y: y, width: w, height: h,
                                          desktopWidth: width, desktopHeight: height))
            }
            monitors = outputs
        }
    }
}

struct JWMShortcut: Decodable, Identifiable {
    let id: String
    let label: String
}

struct JWMShortcutGroup: Decodable {
    let title: String
    let items: [JWMShortcut]
}

struct JWMGrant {
    let token: String
    let allowInput: Bool
    let remembered: String?
    let browserID: String?
    let relayed: Bool
    let textLimit: Int
    let unicodeInput: Bool
    let zoomDetail: Bool
    let cursorlessReading: Bool
    let monitors: [JWMMonitor]
    let shortcuts: [JWMShortcutGroup]
    let horizontalScroll: Bool
    let swipes: DesktopSwipes?
    let clipboard: Bool
    let video: Bool
    let audio: Bool
    let files: Bool
    let sessionSeconds: Int
    let idleSeconds: Int

    // Match the host's printable-text contract. Count Unicode scalars, not
    // Swift graphemes or the UTF-16 offsets used by the phone keyboard.
    func textProblem(_ text: String) -> String? {
        guard !text.isEmpty else { return "请输入文字。" }
        guard text.unicodeScalars.count <= textLimit else { return "一次最多发送 \(textLimit) 个字符。" }
        for scalar in text.unicodeScalars {
            switch scalar.value {
            case 0...31, 127...159, 0x061c, 0x200b...0x200f, 0x2028...0x202e, 0x2060...0x206f, 0xfeff, 0xfffd:
                return "请移除换行、制表符或不可见字符。"
            default:
                if !unicodeInput && !scalar.isASCII {
                    return "电脑仅支持英文输入，请更新电脑端或切换电脑输入法。"
                }
            }
        }
        return nil
    }

    private struct Response: Decodable {
        struct Services: Decodable { let clipboard, audio, files: Bool? }
        let video: String?
        let token, remembered, browserId, lockKeyboard: String?
        let allowInput, relayed, unicodeInput, zoomDetail, cursorlessReading, horizontalScroll: Bool?
        let textLimit, sessionSeconds, idleSeconds: Int?
        let layout: JWMMonitor.Layout?
        let jwmShortcuts: [JWMShortcutGroup]?
        let jwmSwipes: DesktopSwipes.Configuration?
        let services: Services?
    }

    static func decode(_ data: Data) throws -> Self {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let body = try? decoder.decode(Response.self, from: data) else {
            throw JWMError.invalidResponse
        }
        if body.lockKeyboard != nil { throw JWMError.locked }
        // Match the bearer grammar in tools/phone/http.rs before building any headers.
        guard let token = body.token, (1...256).contains(token.utf8.count),
              token.utf8.allSatisfy({ byte in
                  (65...90).contains(byte) || (97...122).contains(byte)
                      || (48...57).contains(byte) || "-._~+/=".utf8.contains(byte)
              }), let control = body.allowInput else {
            throw JWMError.invalidResponse
        }
        let shortcuts = control ? (body.jwmShortcuts ?? []) : []
        let labels = Dictionary(shortcuts.flatMap(\.items).map { ($0.id, $0.label) },
                                uniquingKeysWith: { first, _ in first })
        return Self(
            token: token, allowInput: control, remembered: body.remembered, browserID: body.browserId,
            relayed: body.relayed == true, textLimit: body.textLimit == 128 ? 128 : 32,
            unicodeInput: control && body.unicodeInput == true, zoomDetail: body.zoomDetail == true,
            cursorlessReading: body.cursorlessReading == true,
            monitors: body.layout?.monitors ?? [],
            shortcuts: shortcuts, horizontalScroll: control && body.horizontalScroll == true,
            swipes: DesktopSwipes(body.jwmSwipes, labels: labels),
            clipboard: control && body.services?.clipboard == true,
            video: body.video == "avc1.42C02A",
            audio: control && body.services?.audio == true,
            files: control && body.services?.files == true,
            sessionSeconds: body.sessionSeconds ?? 1800, idleSeconds: body.idleSeconds ?? 90
        )
    }
}

struct JWMChallenge {
    let challenge: String
    let machine: String
    let enrolled: Bool
    let addingBrowser: Bool
    let browserCodes: Bool

    private struct Response: Decodable {
        let challenge, machine: String
        let enrolled: Bool
        let adding, browser_codes: Bool?
    }

    static func decode(_ data: Data) throws -> Self {
        func hexDigest(_ value: Substring) -> Bool {
            value.utf8.count == 64 && value.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
        }
        // Only sign a domain-separated desktop challenge bound to the advertised machine.
        guard let result = try? JSONDecoder().decode(Response.self, from: data),
              hexDigest(result.machine[...]),
              hexDigest(result.challenge.suffix(64)),
              result.challenge.dropLast(64) == "jwm-phone-v1:" + result.machine + ":" else {
            throw JWMError.invalidResponse
        }
        return Self(challenge: result.challenge, machine: result.machine, enrolled: result.enrolled,
                    addingBrowser: result.adding == true, browserCodes: result.browser_codes == true)
    }
}

extension RemoteInput {
    func payload(monitor: JWMMonitor? = nil) throws -> [String: Any] {
        func point(_ type: String, _ x: Double, _ y: Double) throws -> [String: Any] {
            guard (0...1).contains(x), (0...1).contains(y) else { throw JWMError.http(422) }
            let (u, v) = monitor?.desktopPoint(x, y) ?? (x, y)
            return ["type": type, "x": u, "y": v]
        }
        switch self {
        case let .tap(x, y): return try point("tap", x, y)
        case let .double(x, y): return try point("double", x, y)
        case let .right(x, y): return try point("right", x, y)
        case let .down(x, y): return try point("down", x, y)
        case let .move(x, y): return try point("move", x, y)
        case let .up(x, y): return try point("up", x, y)
        case let .scroll(x, y, dx, dy):
            guard (dx == 0) != (dy == 0), dx.magnitude <= Self.maxScroll,
                  dy.magnitude <= Self.maxScroll else { throw JWMError.http(422) }
            var action = try point("scroll", x, y)
            if dx != 0 { action["dx"] = dx } else { action["dy"] = dy }
            return action
        case let .key(key): return ["type": "key", "key": key]
        case let .text(text): return ["type": "text", "text": text]
        case let .jwm(id): return ["type": "jwm", "action": id]
        case .release: return ["type": "release"]
        }
    }
}
#endif
