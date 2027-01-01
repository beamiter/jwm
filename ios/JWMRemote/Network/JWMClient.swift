#if os(iOS)
import Foundation

/// One instance per connection. Caller owns the decoded-frame barrier and
/// serializes input. Never retry a pairing proof, input or clipboard write.
@MainActor
final class JWMClient {
    private let origin: URL
    private let reconnect: Bool
    private let identity: JWMIdentity
    private let trustedFingerprint: String?
    private var invitation: String?
    private var transport: JWMTransport?
    private var grant: JWMGrant?
    private var closed = false

    init(address: PhoneAddress, trustedFingerprint: String? = nil) {
        origin = address.origin
        reconnect = address.reconnect
        invitation = address.invitation
        identity = JWMIdentity(origin: address.origin)
        self.trustedFingerprint = trustedFingerprint
    }

    func pair(pin: String) async throws -> JWMGrant {
        guard !closed else { throw CancellationError() }
        guard transport == nil else { throw JWMError.http(409) }
        guard pin.isEmpty || PhoneAddress.validPIN(pin) else { throw JWMError.needsPIN }
        let saved = try reconnect ? identity.trustedFingerprint() : nil
        let connection = JWMTransport(trustedFingerprint: trustedFingerprint ?? saved)
        transport = connection
        defer { invitation = nil }
        do {
            let proof = try await pairingBody(connection, pin: pin)
            try Task.checkCancellation()
            guard transport === connection else { throw CancellationError() }
            let request = try JWMTransport.request(origin: origin, path: "/pair", body: proof)
            let (data, _) = try await connection.send(request)
            guard transport === connection else { throw CancellationError() }
            let result = try JWMGrant.decode(data)
            grant = result
            if proof["challenge"] != nil {
                guard result.remembered?.isEmpty == false else { throw JWMError.invalidResponse }
                if let trustedFingerprint { try identity.rememberFingerprint(trustedFingerprint) }
            }
            return result
        } catch {
            await disconnect()
            throw error
        }
    }

    private func pairingBody(_ connection: JWMTransport, pin: String) async throws -> [String: Any] {
        if !reconnect {
            guard !pin.isEmpty else { throw JWMError.needsPIN }
            return ["pin": pin]
        }
        let request = try JWMTransport.request(origin: origin, path: "/challenge")
        let (data, _) = try await connection.send(request)
        guard !closed else { throw CancellationError() }
        let challenge = try JWMChallenge.decode(data)
        if !challenge.enrolled && invitation == nil {
            // A manually entered PIN on a fresh relay is a one-time grant.
            guard !pin.isEmpty else { throw JWMError.needsPIN }
            return ["pin": pin]
        }
        let ticket = !challenge.enrolled || challenge.addingBrowser ? invitation : nil
        let addingByCode = ticket == nil && !pin.isEmpty
        if addingByCode && !(challenge.addingBrowser && challenge.browserCodes) {
            throw JWMError.needsPIN
        }
        var proof = try identity.proof(for: challenge, enrolling: ticket != nil || addingByCode)
        if let ticket { proof["invitation"] = ticket }
        if addingByCode { proof["browser_code"] = pin }
        return proof
    }

    private func session() throws -> (JWMTransport, JWMGrant) {
        guard let transport, let grant else { throw JWMError.http(401) }
        return (transport, grant)
    }

    /// Acknowledge only revisions the UI successfully decoded. 0 requests a
    /// full image, and 204 never authorizes gestures after a lost connection.
    func frame(revision: UInt32, detail: Bool = false, dataSaver: Bool = false,
               checkLayout: Bool = true, reading: Bool = false) async throws -> JWMFrame? {
        let (connection, grant) = try session()
        let request = try grant.frameRequest(origin: origin, revision: revision, detail: detail,
                                             dataSaver: dataSaver, checkLayout: checkLayout, reading: reading)
        let (data, response) = try await connection.send(request, limit: 16 * 1024 * 1024)
        if response.statusCode == 204 { return nil }
        guard response.mimeType == "image/jpeg", !data.isEmpty else { throw JWMError.invalidResponse }
        let id = response.value(forHTTPHeaderField: "X-JWM-Frame") ?? ""
        return JWMFrame(data: data, revision: UInt32(id) ?? 0)
    }

    func input(_ action: RemoteInput, monitor: JWMMonitor? = nil) async throws {
        let (connection, grant) = try session()
        let request = try grant.inputRequest(origin: origin, action: action, monitor: monitor)
        let (_, response) = try await connection.send(request)
        guard response.statusCode == 204 else { throw JWMError.invalidResponse }
    }

    func openStream(_ kind: StreamKind, checkLayout: Bool) throws -> MediaStream {
        let (connection, grant) = try session()
        let request = try grant.streamRequest(origin: origin, kind: kind, checkLayout: checkLayout)
        return connection.stream(request, kind: kind)
    }

    func feedback(_ receipt: VideoReceipt) async throws {
        let (connection, grant) = try session()
        guard grant.video else { throw JWMError.http(403) }
        let request = try JWMTransport.request(origin: origin, path: "/feedback", token: grant.token,
                                               body: receipt.body)
        let (_, response) = try await connection.send(request)
        guard response.statusCode == 204 else { throw JWMError.invalidResponse }
    }

    func files(_ body: [String: Any]) async throws -> Data {
        let (connection, grant) = try session()
        guard grant.files else { throw JWMError.http(403) }
        let request = try JWMTransport.request(origin: origin, path: "/files", token: grant.token, body: body)
        guard let length = request.httpBody?.count, length <= 200 * 1024 else { throw JWMError.http(413) }
        let (data, response) = try await connection.send(request)
        let expectsJSON = ["list", "begin", "download"].contains(body["op"] as? String ?? "")
        guard response.statusCode == (expectsJSON ? 200 : 204) else { throw JWMError.invalidResponse }
        return data
    }

    func readClipboard() async throws -> String {
        struct Clipboard: Decodable { let text: String }
        let (connection, grant) = try session()
        guard grant.clipboard else { throw JWMError.http(403) }
        let request = try JWMTransport.request(origin: origin, path: "/clipboard", token: grant.token,
                                               body: ["op": "read"])
        let (data, response) = try await connection.send(request)
        if response.statusCode == 204 { return "" }
        guard let value = try? JSONDecoder().decode(Clipboard.self, from: data),
              value.text.utf8.count <= 32 * 1024 else { throw JWMError.invalidResponse }
        return value.text
    }

    func writeClipboard(_ text: String) async throws {
        let (connection, grant) = try session()
        guard grant.clipboard else { throw JWMError.http(403) }
        guard !text.isEmpty, !text.utf8.contains(0) else { throw JWMError.http(422) }
        guard text.utf8.count <= 32 * 1024 else { throw JWMError.http(413) }
        let request = try JWMTransport.request(origin: origin, path: "/clipboard", token: grant.token,
                                               body: ["op": "write", "text": text])
        let (_, response) = try await connection.send(request)
        guard response.statusCode == 204 else { throw JWMError.invalidResponse }
    }

    func disconnect() async {
        guard let connection = transport, let token = grant?.token else { return invalidate() }
        grant = nil
        defer { invalidate() }
        if var request = try? JWMTransport.request(origin: origin, path: "/disconnect", token: token) {
            request.timeoutInterval = 2
            _ = try? await connection.send(request)
        }
    }

    func invalidate() {
        closed = true
        transport?.invalidate()
        transport = nil
        grant = nil
        invitation = nil
    }

    func forget() throws { try identity.forget() }
}

extension JWMGrant {
    func streamRequest(origin: URL, kind: StreamKind, checkLayout: Bool) throws -> URLRequest {
        guard kind == .audio ? audio : video else { throw JWMError.http(403) }
        var request = try JWMTransport.request(origin: origin, path: kind == .audio ? "/audio" : "/stream",
                                               token: token)
        request.timeoutInterval = 4.5
        if kind == .video && checkLayout && !monitors.isEmpty {
            request.setValue("1", forHTTPHeaderField: "X-JWM-Layout")
        }
        return request
    }

    func frameRequest(origin: URL, revision: UInt32, detail: Bool, dataSaver: Bool,
                      checkLayout: Bool, reading: Bool = false) throws -> URLRequest {
        var request = try JWMTransport.request(origin: origin, path: "/frame", token: token)
        request.setValue(String(revision), forHTTPHeaderField: "X-JWM-Frame")
        if reading && cursorlessReading {
            request.setValue("1", forHTTPHeaderField: "X-JWM-Reading")
        }
        if dataSaver {
            request.setValue("1", forHTTPHeaderField: "X-JWM-Data-Saver")
        } else if detail && zoomDetail {
            request.setValue("1", forHTTPHeaderField: "X-JWM-Detail")
        }
        if checkLayout && !monitors.isEmpty {
            request.setValue("1", forHTTPHeaderField: "X-JWM-Layout")
        }
        return request
    }

    func inputRequest(origin: URL, action: RemoteInput, monitor: JWMMonitor?) throws -> URLRequest {
        guard allowInput else { throw JWMError.http(403) }
        switch action {
        case .text(let text):
            guard textProblem(text) == nil else { throw JWMError.http(422) }
        case .jwm(let id):
            guard shortcuts.contains(where: { $0.items.contains { $0.id == id } })
            else { throw JWMError.http(422) }
        case .scroll(_, _, let dx, _) where dx != 0 && !horizontalScroll:
            throw JWMError.http(422)
        default: break
        }
        // A release must always get through, including during a layout change.
        let target = action == .release ? nil : monitor
        if let target, !monitors.contains(target) { throw JWMError.http(409) }
        var request = try JWMTransport.request(origin: origin, path: "/input", token: token,
                                               body: action.payload(monitor: target))
        if target != nil { request.setValue("1", forHTTPHeaderField: "X-JWM-Layout") }
        return request
    }
}
#endif
