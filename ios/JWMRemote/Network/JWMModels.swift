#if os(iOS)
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
    let shortcuts: [JWMShortcutGroup]
    let clipboard: Bool
    let sessionSeconds: Int
    let idleSeconds: Int

    private struct Response: Decodable {
        struct Services: Decodable { let clipboard: Bool? }
        let token, remembered, browserId, lockKeyboard: String?
        let allowInput, relayed, unicodeInput, zoomDetail: Bool?
        let textLimit, sessionSeconds, idleSeconds: Int?
        let jwmShortcuts: [JWMShortcutGroup]?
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
        return Self(
            token: token, allowInput: control, remembered: body.remembered, browserID: body.browserId,
            relayed: body.relayed == true, textLimit: body.textLimit == 128 ? 128 : 32,
            unicodeInput: control && body.unicodeInput == true, zoomDetail: body.zoomDetail == true,
            shortcuts: control ? (body.jwmShortcuts ?? []) : [],
            clipboard: control && body.services?.clipboard == true,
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
    func payload() throws -> [String: Any] {
        func point(_ type: String, _ x: Double, _ y: Double) throws -> [String: Any] {
            guard (0...1).contains(x), (0...1).contains(y) else { throw JWMError.http(422) }
            return ["type": type, "x": x, "y": y]
        }
        switch self {
        case let .tap(x, y): return try point("tap", x, y)
        case let .double(x, y): return try point("double", x, y)
        case let .right(x, y): return try point("right", x, y)
        case let .down(x, y): return try point("down", x, y)
        case let .move(x, y): return try point("move", x, y)
        case let .up(x, y): return try point("up", x, y)
        case let .scroll(x, y, dy):
            guard (-5...5).contains(dy), dy != 0 else { throw JWMError.http(422) }
            var action = try point("scroll", x, y)
            action["dy"] = dy
            return action
        case let .key(key): return ["type": "key", "key": key]
        case let .text(text): return ["type": "text", "text": text]
        case let .jwm(id): return ["type": "jwm", "action": id]
        case .release: return ["type": "release"]
        }
    }
}
#endif
