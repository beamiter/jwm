#if os(iOS)
import CryptoKit
import Foundation
import Security

/// One Keychain service per HTTPS origin. Machine identifiers additionally
/// bind a device proof to the relay route and its certificate.
struct JWMIdentity {
    private let service: String

    init(origin: URL) {
        service = "jwm-phone-v1/" + origin.absoluteString
    }

    private var query: [String: Any] {
        [kSecClass as String: kSecClassGenericPassword, kSecAttrService as String: service]
    }

    func forget() throws {
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else { throw JWMError.keychain }
    }

    private func read(_ account: String) throws -> Data? {
        var attributes = query
        attributes[kSecAttrAccount as String] = account
        attributes[kSecReturnData as String] = true
        var item: CFTypeRef?
        let status = SecItemCopyMatching(attributes as CFDictionary, &item)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let data = item as? Data else { throw JWMError.keychain }
        return data
    }

    private func add(_ data: Data, account: String) throws {
        var attributes = query
        attributes[kSecAttrAccount as String] = account
        attributes[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
        attributes[kSecValueData as String] = data
        let status = SecItemAdd(attributes as CFDictionary, nil)
        guard status == errSecSuccess || status == errSecDuplicateItem else { throw JWMError.keychain }
    }

    func trustedFingerprint() throws -> String? {
        try read("tls").map { String(decoding: $0, as: UTF8.self) }
    }

    func rememberFingerprint(_ fingerprint: String) throws {
        let data = Data(fingerprint.utf8)
        var lookup = query
        lookup[kSecAttrAccount as String] = "tls"
        let attributes = [kSecValueData as String: data]
        let status = SecItemUpdate(lookup as CFDictionary, attributes as CFDictionary)
        if status == errSecItemNotFound { try add(data, account: "tls") }
        else if status != errSecSuccess { throw JWMError.keychain }
    }

    private enum Key: Codable {
        case enclave(Data)
        case software(Data)

        static func create() throws -> Key {
            if SecureEnclave.isAvailable {
                return try .enclave(SecureEnclave.P256.Signing.PrivateKey().dataRepresentation)
            }
            // The simulator lacks Secure Enclave hardware.
            return .software(P256.Signing.PrivateKey().rawRepresentation)
        }

        func sign(_ bytes: Data) throws -> (publicKey: Data, signature: Data) {
            switch self {
            case .enclave(let data):
                let key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: data)
                return try (key.publicKey.x963Representation, key.signature(for: bytes).rawRepresentation)
            case .software(let data):
                let key = try P256.Signing.PrivateKey(rawRepresentation: data)
                return try (key.publicKey.x963Representation, key.signature(for: bytes).rawRepresentation)
            }
        }
    }

    func proof(for challenge: JWMChallenge, enrolling: Bool) throws -> [String: Any] {
        let account = challenge.machine
        do {
            var saved = try read(account)
            if saved == nil {
                guard enrolling else { throw JWMError.needsPIN }
                // Store and reopen the signing key before consuming a single-use invitation.
                try add(JSONEncoder().encode(Key.create()), account: account)
                saved = try read(account)
            }
            guard let saved else { throw JWMError.keychain }
            let key = try JSONDecoder().decode(Key.self, from: saved)
            let proof = try key.sign(Data(challenge.challenge.utf8))
            // ring::ECDSA_P256_SHA256_FIXED uses an uncompressed 65-byte point
            // and a fixed-width 64-byte signature. JSON byte arrays, not Base64.
            return [
                "challenge": challenge.challenge,
                "public_key": Array(proof.publicKey),
                "signature": Array(proof.signature)
            ]
        } catch let error as JWMError {
            throw error
        } catch {
            throw JWMError.keychain
        }
    }
}
#endif
