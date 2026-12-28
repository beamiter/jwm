#if os(iOS)
import Foundation
import Network

/// Only accept links created by jwm-remote phone. The fragment is a one-time
/// capability. Never send it as part of a URL or store it with the bookmark.
struct PhoneAddress {
    let origin: URL
    let invitation: String?
    let reconnect: Bool

    var link: String { origin.absoluteString + (reconnect ? "/connect" : "") }

    enum Failure: LocalizedError {
        case invalid
        var errorDescription: String? { "请输入电脑上显示的完整 HTTPS 地址，保留端口和 /connect 路径。" }
    }

    static func parse(_ raw: String) throws -> Self {
        let input = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard input.utf8.count <= 512, input.lowercased().hasPrefix("https://"),
              input.utf8.allSatisfy({ (33...126).contains($0) }),
              !input.contains("%"), !input.contains("\\"),
              let parts = URLComponents(string: input, encodingInvalidCharacters: false),
              parts.user == nil, parts.password == nil, parts.query == nil,
              ["", "/", "/connect", "/connect/"].contains(parts.path)
        else { throw Failure.invalid }

        // Inspect the original authority before Foundation can normalize
        // shorthand IPv4 literals or an empty port.
        let authority = input.dropFirst(8).prefix { $0 != "/" && $0 != "#" }.lowercased()
        guard let rawHost = parts.host?.lowercased(), !rawHost.isEmpty else { throw Failure.invalid }
        let host: String
        if rawHost.contains(":") {
            let ip = rawHost.trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
            guard IPv6Address(ip) != nil else { throw Failure.invalid }
            host = "[\(ip)]"
        } else {
            guard validHost(rawHost) else { throw Failure.invalid }
            host = rawHost
        }
        let port = parts.port.map { ":\($0)" } ?? ""
        guard authority == host + port, (1...65535).contains(parts.port ?? 443),
              let origin = URL(string: "https://" + host + (parts.port == 443 ? "" : port))
        else { throw Failure.invalid }

        let reconnect = parts.path.hasPrefix("/connect")
        var invitation: String?
        if let fragment = parts.fragment {
            let ticket = fragment.dropFirst(5)
            guard reconnect, fragment.hasPrefix("pair="), ticket.utf8.count == 64,
                  ticket.allSatisfy({ $0.isHexDigit && !$0.isUppercase })
            else { throw Failure.invalid }
            invitation = String(ticket)
        }
        return Self(origin: origin, invitation: invitation, reconnect: reconnect)
    }

    private static func validHost(_ host: String) -> Bool {
        let labels = host.split(separator: ".", omittingEmptySubsequences: false)
        guard host.count <= 253, let last = labels.last, labels.allSatisfy({ label in
            (1...63).contains(label.count) && label.first != "-" && label.last != "-" &&
                label.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" }
        }) else { return false }
        if last.allSatisfy(\.isNumber) {
            return labels.count == 4 && labels.allSatisfy { part in
                guard let byte = UInt8(part) else { return false }
                return String(byte) == part
            }
        }
        return !(last.hasPrefix("0x") && last.dropFirst(2).allSatisfy(\.isHexDigit))
    }

    static func validPIN(_ value: String) -> Bool {
        value.utf8.count == 8 && value.utf8.allSatisfy { (48...57).contains($0) }
    }
}
#endif
