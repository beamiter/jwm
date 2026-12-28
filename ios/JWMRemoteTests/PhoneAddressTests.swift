import XCTest
@testable import JWMRemote

final class PhoneAddressTests: XCTestCase {
    private let ticket = String(repeating: "0123456789abcdef", count: 4)

    func testTemporaryLANAddress() throws {
        let address = try PhoneAddress.parse("  https://192.168.1.25:7044/\n")
        XCTAssertEqual(address.origin.absoluteString, "https://192.168.1.25:7044")
        XCTAssertFalse(address.reconnect)
        XCTAssertNil(address.invitation)
        XCTAssertEqual(try PhoneAddress.parse("https://[::1]:7044").origin.port, 7044)
    }

    func testRememberedLinkDropsInvitationAndDefaultPort() throws {
        let address = try PhoneAddress.parse("https://Relay.example.org:443/connect/#pair=\(ticket)")
        XCTAssertEqual(address.invitation, ticket)
        XCTAssertTrue(address.reconnect)
        XCTAssertEqual(address.origin.absoluteString, "https://relay.example.org")
        XCTAssertEqual(address.link, "https://relay.example.org/connect")
        let saved = try PhoneAddress.parse(address.link)
        XCTAssertNil(saved.invitation)
        XCTAssertTrue(saved.reconnect)
    }

    func testRejectsCredentialsMalformedAuthoritiesAndUnsupportedRoutes() {
        for input in [
            "http://host", "https://user:password@host", "https://host:0", "https://host:65536",
            "https://host:", "https://127.1", "https://127.0.0.999", "https://010.0.0.1",
            "https://host/terminal", "https://host/connect?pin=01234567", "https://host/%63onnect",
            "https://host/#pair=\(ticket)", "https://host/connect#pair=\(ticket.uppercased())",
            "https://host/connect#pair=\(ticket.dropLast())", "https://host/connect#pair=\(ticket)&x=y"
        ] {
            XCTAssertThrowsError(try PhoneAddress.parse(input), input)
        }
    }

    func testPINIsExactlyEightASCIIDigits() {
        XCTAssertTrue(PhoneAddress.validPIN("01234567"))
        for code in ["1234567", "012345678", "1234567 ", "12-34567", "１２３４５６７８"] {
            XCTAssertFalse(PhoneAddress.validPIN(code))
        }
    }
}
