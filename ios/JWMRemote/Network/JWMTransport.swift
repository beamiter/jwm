#if os(iOS)
import CryptoKit
import Foundation
import Security

/// A dedicated session per pairing attempt. All paths are app constants;
/// credentials, QR fragments and PINs never form part of a request URL.
final class JWMTransport {
    private let trust: CertificatePolicy
    private let session: URLSession
    private let streams: URLSession

    init(trustedFingerprint: String?) {
        let policy = CertificatePolicy(trustedFingerprint: trustedFingerprint)
        let configuration = URLSessionConfiguration.ephemeral
        configuration.tlsMinimumSupportedProtocolVersion = .TLSv13
        configuration.httpCookieStorage = nil
        configuration.urlCredentialStorage = nil
        configuration.urlCache = nil
        configuration.timeoutIntervalForRequest = 6
        configuration.timeoutIntervalForResource = 12
        configuration.httpMaximumConnectionsPerHost = 3
        configuration.requestCachePolicy = .reloadIgnoringLocalCacheData
        trust = policy
        session = URLSession(configuration: configuration, delegate: policy, delegateQueue: nil)
        // Keep both long-lived responses off the input / receipt connection
        // pool. Use the same trust decision, including the pinned leaf.
        configuration.timeoutIntervalForResource = 31 * 60
        configuration.timeoutIntervalForRequest = 4.5
        configuration.httpMaximumConnectionsPerHost = 2
        streams = URLSession(configuration: configuration, delegate: policy, delegateQueue: nil)
    }

    func stream(_ request: URLRequest, kind: StreamKind) -> MediaStream {
        StreamReply.start(streams.dataTask(with: request), kind: kind)
    }

    func invalidate() {
        session.invalidateAndCancel()
        streams.invalidateAndCancel()
    }

    deinit { invalidate() }

    static func request(origin: URL, path: String, token: String? = nil,
                        body: [String: Any]? = nil) throws -> URLRequest {
        guard origin.scheme == "https", let url = URL(string: origin.absoluteString + path),
              path.hasPrefix("/"), !path.contains("?"), !path.contains("#") else {
            throw JWMError.invalidResponse
        }
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue(origin.absoluteString, forHTTPHeaderField: "Origin")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("no-store", forHTTPHeaderField: "Cache-Control")
        if let token { request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization") }
        if let body { request.httpBody = try JSONSerialization.data(withJSONObject: body, options: .withoutEscapingSlashes) }
        return request
    }

    @MainActor
    func send(_ request: URLRequest, limit: Int = 256 * 1024) async throws -> (Data, HTTPURLResponse) {
        do {
            try Task.checkCancellation()
            let task = session.dataTask(with: request)
            let reply = BoundedReply(limit: limit)
            defer { withExtendedLifetime(reply) {} }
            let (data, response) = try await reply.receive(task)
            guard response.statusCode == 200 || response.statusCode == 204 else {
                throw JWMError.http(response.statusCode)
            }
            return (data, response)
        } catch {
            if let fingerprint = trust.rejected { throw JWMError.certificate(fingerprint) }
            throw error
        }
    }
}

private final class CertificatePolicy: NSObject, URLSessionDelegate, @unchecked Sendable {
    private let trustedFingerprint: String?
    private let lock = NSLock()
    private var rejectedFingerprint: String?

    var rejected: String? { lock.withLock { rejectedFingerprint } }

    init(trustedFingerprint: String?) {
        self.trustedFingerprint = trustedFingerprint
    }

    func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        let space = challenge.protectionSpace
        guard space.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              let trust = space.serverTrust else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        let systemTrusted = SecTrustEvaluateWithError(trust, nil)
        if trustedFingerprint == nil && systemTrusted {
            completionHandler(.useCredential, URLCredential(trust: trust))
            return
        }
        guard let chain = SecTrustCopyCertificateChain(trust) as? [SecCertificate],
              let leaf = chain.first else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        let digest = SHA256.hash(data: SecCertificateCopyData(leaf) as Data)
            .map { String(format: "%02x", $0) }.joined()
        // Fail the first request before any credentials are sent. A new
        // session can retry after the user checks all 64 digits on the host.
        guard trustedFingerprint == digest else {
            lock.withLock { rejectedFingerprint = digest }
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        // Trust this exact leaf only, retaining the original TLS hostname and
        // validity policies. The exception does not affect other connections.
        guard SecTrustSetAnchorCertificates(trust, [leaf] as CFArray) == errSecSuccess,
              SecTrustSetAnchorCertificatesOnly(trust, true) == errSecSuccess,
              SecTrustEvaluateWithError(trust, nil) else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        completionHandler(.useCredential, URLCredential(trust: trust))
    }
}

/// Collect only bounded responses, including from an unpaired address. JWM
/// sends Content-Length on every non-empty response. Limit actual bytes too.
private final class BoundedReply: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let limit: Int
    private var data = Data()
    private var invalid = false
    private var completion: CheckedContinuation<(Data, HTTPURLResponse), Error>?

    init(limit: Int) { self.limit = limit }

    @MainActor
    func receive(_ task: URLSessionDataTask) async throws -> (Data, HTTPURLResponse) {
        task.delegate = self
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                completion = continuation
                task.resume()
                if Task.isCancelled { task.cancel() }
            }
        } onCancel: {
            // A suspended task has no continuation yet. The registration
            // above also checks cancellation immediately after resuming it.
            if task.state == .running { task.cancel() }
        }
    }

    // Task delegate callbacks are serialized by the session's delegate queue.
    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                    completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
        if (response as? HTTPURLResponse)?.statusCode == 200,
           !(0...Int64(limit)).contains(response.expectedContentLength) {
            invalid = true
        }
        completionHandler(invalid ? .cancel : .allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive chunk: Data) {
        if chunk.count > limit - data.count {
            invalid = true
            dataTask.cancel()
            return
        }
        data.append(chunk)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        defer { completion = nil }
        if invalid { completion?.resume(throwing: JWMError.invalidResponse) }
        else if let error { completion?.resume(throwing: error) }
        else if let response = task.response as? HTTPURLResponse {
            completion?.resume(returning: (data, response))
        } else {
            completion?.resume(throwing: JWMError.invalidResponse)
        }
    }
}
#endif
