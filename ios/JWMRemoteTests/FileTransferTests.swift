#if os(iOS)
import Foundation
import XCTest
@testable import JWMRemote

/// Script the JSON boundary of DesktopChannel.files. Never contact a host
/// or require the user to interact with the Files picker.
@MainActor
private final class FileServer {
    var allowed = true
    var requests: [[String: Any]] = []
    var operations: [String] { requests.compactMap { $0["op"] as? String } }
    var respond: ([String: Any]) throws -> Data = { _ in Data() }

    var files: PhoneFiles {
        PhoneFiles(authorized: { self.allowed }, request: { body in
            self.requests.append(body)
            return try self.respond(body)
        })
    }
}

final class FileTransferTests: XCTestCase {
    private let chunk = 128 * 1024

    func testNameAndSizeBoundaries() {
        for name in ["", ".", "..", ".hidden", "../test", "a/b", "a\\b", " leading", "trailing ",
                     "x\n.txt", "image\u{202e}exe", "a\u{2069}b", String(repeating: "字", count: 81)] {
            XCTAssertFalse(OutboxFile.safeName(name), name)
        }
        XCTAssertTrue(OutboxFile.safeName(String(repeating: "字", count: 80)))
        XCTAssertTrue(OutboxFile(name: "手机 笔记.txt", size: 64 * 1024 * 1024, version: "a-b").valid)
        XCTAssertFalse(OutboxFile(name: "test", size: 64 * 1024 * 1024 + 1, version: "x").valid)
        XCTAssertFalse(OutboxFile(name: "test", size: -1, version: "x").valid)
        XCTAssertFalse(OutboxFile(name: "test", size: 0, version: "").valid)
    }

    @MainActor
    func testOnlyAnAuthorizedActionCanListOrDownload() async throws {
        let server = FileServer()
        server.allowed = false
        do {
            _ = try await server.files.list()
            XCTFail("Missing permission")
        } catch is CancellationError {}
        server.allowed = true
        do {
            _ = try await server.files.download(OutboxFile(name: "../x", size: 1, version: "a")) { _, _ in }
            XCTFail("Unsafe basename")
        } catch JWMError.invalidResponse {}
        XCTAssertTrue(server.requests.isEmpty)
    }

    @MainActor
    func testListRejectsOversizedDuplicateAndUnsafeEntries() async throws {
        let server = FileServer()
        for names in [["a", "a"], ["x", ".secret"], (1...65).map { String($0) }] {
            server.respond = { _ in
                let rows: [[String: Any]] = names.map { ["name": $0, "size": 1, "version": "a-b"] }
                return try JSONSerialization.data(withJSONObject: ["files": rows])
            }
            do {
                _ = try await server.files.list()
                XCTFail("Invalid listing must not become selectable")
            } catch JWMError.invalidResponse {}
        }
    }

    @MainActor
    func testVersionedDownloadAndTemporaryFileCleanup() async throws {
        let server = FileServer()
        let first = Data(repeating: 0xff, count: chunk)
        let tail = Data([1, 2, 3])
        let total = first.count + tail.count
        let name = "手机 笔记 #1.txt"
        server.respond = { body in
            if body["op"] as? String == "list" {
                XCTAssertEqual(body.count, 1)
                return try JSONSerialization.data(withJSONObject: [
                    "files": [["name": name, "size": total, "version": "1-a-20003-f-9"]]
                ])
            }
            XCTAssertEqual(body["name"] as? String, name)
            XCTAssertEqual(body["version"] as? String, "1-a-20003-f-9")
            let offset = try XCTUnwrap(body["offset"] as? Int)
            let bytes = offset == 0 ? first : tail
            return try JSONSerialization.data(withJSONObject: ["size": total, "data": bytes.base64EncodedString()])
        }
        let items = try await server.files.list()
        let file = try XCTUnwrap(items.first)
        var progress: [Int] = []
        let staged = try await server.files.download(file) { received, size in
            XCTAssertEqual(size, total)
            progress.append(received)
        }
        XCTAssertEqual(server.operations, ["list", "download", "download"])
        XCTAssertEqual(server.requests.compactMap { $0["offset"] as? Int }, [0, chunk])
        XCTAssertEqual(progress, [0, chunk, total])
        XCTAssertEqual(staged.url.lastPathComponent, name)
        XCTAssertEqual(try Data(contentsOf: staged.url), first + tail)
        staged.remove()
        XCTAssertFalse(FileManager.default.fileExists(atPath: staged.url.path))
    }

    @MainActor
    func testZeroLengthFileStillNeedsHostConfirmationInBothDirections() async throws {
        let server = FileServer()
        server.respond = { body in
            switch body["op"] as? String {
            case "begin": return Data(#"{"id":1,"chunk":131072}"#.utf8)
            case "download": return Data(#"{"size":0,"data":""}"#.utf8)
            default: return Data()
            }
        }
        let item = OutboxFile(name: "empty", size: 0, version: "a")
        let staged = try await server.files.download(item) { _, _ in }
        defer { staged.remove() }
        try await server.files.upload(staged.url) { _, _ in }
        XCTAssertEqual(server.operations, ["download", "begin", "finish"])
        XCTAssertEqual(server.requests.first?["offset"] as? Int, 0)
        XCTAssertEqual(server.requests.dropFirst().first?["size"] as? Int, 0)
    }

    @MainActor
    func testMalformedDownloadsNeverExport() async throws {
        let item = OutboxFile(name: "test", size: 2, version: "a")
        for reply in [#"{"size":3,"data":"YWI="}"#, #"{"size":2,"data":"!!!!"}"#,
                      #"{"size":2,"data":""}"#, #"{"size":2,"data":"YQ=="}"#,
                      #"{"size":2,"data":"YWJj"}"#] {
            let server = FileServer()
            server.respond = { _ in Data(reply.utf8) }
            do {
                _ = try await server.files.download(item) { _, _ in }
                XCTFail("Invalid or changed file")
            } catch JWMError.invalidResponse {}
            XCTAssertEqual(server.operations, ["download"])
        }
    }

    @MainActor
    func testRevocationDuringDownloadDiscardsResponse() async throws {
        let server = FileServer()
        server.respond = { [weak server] _ in
            server?.allowed = false
            return Data(#"{"size":1,"data":"YQ=="}"#.utf8)
        }
        let item = OutboxFile(name: "test", size: 1, version: "a")
        do {
            _ = try await server.files.download(item) { count, _ in XCTAssertEqual(count, 0) }
            XCTFail("Revoked download")
        } catch is CancellationError {}
    }

    @MainActor
    func testChunkedUploadUsesSnapshotAndOnlySendsBasename() async throws {
        let server = FileServer()
        let original = "手机 笔记.bin"
        let source = try TransferFile(name: original)
        defer { source.remove() }
        let contents = Data(repeating: 0xff, count: chunk + 3)
        try contents.write(to: source.url)
        var uploaded = Data()
        server.respond = { body in
            if body["op"] as? String == "begin" {
                XCTAssertEqual(body["name"] as? String, original)
                XCTAssertEqual(body["size"] as? Int, contents.count)
                try Data([0]).write(to: source.url)
                return Data(#"{"id":4294967295,"chunk":131072}"#.utf8)
            }
            XCTAssertEqual(body["id"] as? UInt32, UInt32.max)
            if body["op"] as? String == "append" {
                XCTAssertEqual(body["offset"] as? Int, uploaded.count)
                let origin = try XCTUnwrap(URL(string: "https://desktop.invalid"))
                let request = try JWMTransport.request(origin: origin, path: "/files", token: "test", body: body)
                XCTAssertLessThanOrEqual(try XCTUnwrap(request.httpBody).count, 200 * 1024)
                let encoded = try XCTUnwrap(body["data"] as? String)
                uploaded.append(try XCTUnwrap(Data(base64Encoded: encoded)))
            }
            return Data()
        }
        var progress: [Int] = []
        try await server.files.upload(source.url) { progress.append($0); XCTAssertEqual($1, contents.count) }
        XCTAssertEqual(server.operations, ["begin", "append", "append", "finish"])
        XCTAssertEqual(progress, [0, chunk, contents.count])
        XCTAssertEqual(uploaded, contents)
    }

    @MainActor
    func testUploadCancellationDropsPendingFileBeforeFinish() async throws {
        let source = try TransferFile(name: "test.bin")
        defer { source.remove() }
        try Data(repeating: 0, count: 1025).write(to: source.url)
        let server = FileServer()
        server.respond = { body in
            if body["op"] as? String == "begin" { return Data(#"{"id":42,"chunk":1024}"#.utf8) }
            try Task.checkCancellation()
            return Data()
        }
        let task = Task { @MainActor in
            try await server.files.upload(source.url) { count, _ in
                if count == 1024 { withUnsafeCurrentTask { $0?.cancel() } }
            }
        }
        do {
            try await task.value
            XCTFail("Canceled upload")
        } catch is CancellationError {}
        XCTAssertEqual(server.operations, ["begin", "append", "cancel"])
        XCTAssertEqual(server.requests.last?["id"] as? UInt32, 42)
    }

    @MainActor
    func testBadChunkOrFailedAppendCancelsWithoutRetry() async throws {
        let source = try TransferFile(name: "test.bin")
        defer { source.remove() }
        try Data([1]).write(to: source.url)
        for chunk in [0, 1024, 131073] {
            let server = FileServer()
            server.respond = { body in
                switch body["op"] as? String {
                case "begin": return try JSONSerialization.data(withJSONObject: ["id": 7, "chunk": chunk])
                case "append": throw JWMError.http(409)
                default: return Data()
                }
            }
            do {
                try await server.files.upload(source.url) { _, _ in }
                XCTFail("Invalid chunk or rejected append")
            } catch JWMError.invalidResponse {
                XCTAssertNotEqual(chunk, 1024)
            } catch JWMError.http(409) {
                XCTAssertEqual(chunk, 1024)
            }
            XCTAssertEqual(server.operations, chunk == 1024 ? ["begin", "append", "cancel"] : ["begin", "cancel"])
        }
    }

    @MainActor
    func testOversizedSourceDoesNotStartUpload() async throws {
        let source = try TransferFile(name: "oversize")
        defer { source.remove() }
        let handle = try FileHandle(forWritingTo: source.url)
        try handle.truncate(atOffset: UInt64(OutboxFile.limit + 1))
        try handle.close()
        let server = FileServer()
        do {
            try await server.files.upload(source.url) { _, _ in }
            XCTFail("Oversized file")
        } catch JWMError.http(413) {}
        XCTAssertTrue(server.requests.isEmpty)
    }
}
#endif
