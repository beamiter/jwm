#if targetEnvironment(simulator)
import CryptoKit
import Foundation
import XCTest
@testable import JWMRemote

final class PhoneIdentityTests: XCTestCase {
    func testPairingProofUsesDesktopWireFormatAndPerOriginIdentity() throws {
        // Never touch a real pairing, including when running against an existing simulator.
        let host = UUID().uuidString.lowercased() + ".invalid"
        let origin = try PhoneAddress.parse("https://\(host):8443").origin
        let identity = JWMIdentity(origin: origin)
        defer { try? identity.forget() }
        let machine = String(repeating: "1", count: 64)
        let nonce = String(repeating: "2", count: 64)
        let challenge = try JWMChallenge.decode(Data("""
            {"machine":"\(machine)","challenge":"jwm-phone-v1:\(machine):\(nonce)","enrolled":false}
            """.utf8))

        XCTAssertThrowsError(try identity.proof(for: challenge, enrolling: false))
        let proof = try identity.proof(for: challenge, enrolling: true)
        let point = try XCTUnwrap(proof["public_key"] as? [UInt8])
        let bytes = try XCTUnwrap(proof["signature"] as? [UInt8])
        XCTAssertEqual(point.count, 65)
        XCTAssertEqual(bytes.count, 64)
        let key = try P256.Signing.PublicKey(x963Representation: Data(point))
        let signature = try P256.Signing.ECDSASignature(rawRepresentation: Data(bytes))
        XCTAssertTrue(key.isValidSignature(signature, for: Data(challenge.challenge.utf8)))

        let reopened = try JWMIdentity(origin: origin).proof(for: challenge, enrolling: false)
        XCTAssertEqual(reopened["public_key"] as? [UInt8], point)
        let other = try PhoneAddress.parse("https://\(host):8444").origin
        XCTAssertThrowsError(try JWMIdentity(origin: other).proof(for: challenge, enrolling: false))
        let fingerprint = String(repeating: "3", count: 64)
        try identity.rememberFingerprint(fingerprint)
        XCTAssertEqual(try JWMIdentity(origin: origin).trustedFingerprint(), fingerprint)
        XCTAssertNil(try JWMIdentity(origin: other).trustedFingerprint())
        try identity.forget()
        XCTAssertThrowsError(try identity.proof(for: challenge, enrolling: false))
        XCTAssertNil(try identity.trustedFingerprint())
    }
}
#endif
