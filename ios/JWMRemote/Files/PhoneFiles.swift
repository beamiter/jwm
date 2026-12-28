#if os(iOS)
import Foundation

/// Only the basename is exchanged with the desktop. List identities use UTF-8
/// bytes because Linux can distinguish canonically equivalent Unicode names.
struct OutboxFile: Decodable, Identifiable {
    static let limit = 64 * 1024 * 1024
    let name: String
    let size: Int
    let version: String
    var id: Data { Data(name.utf8) }

    static func safeName(_ name: String) -> Bool {
        guard (1...240).contains(name.utf8.count), name.utf8.first != 46,
              name == name.trimmingCharacters(in: .whitespacesAndNewlines) else { return false }
        return !name.unicodeScalars.contains { scalar in
            switch scalar.value {
            case 0...31, 47, 92, 127...159, 0x202a...0x202e, 0x2066...0x2069: return true
            default: return false
            }
        }
    }

    var valid: Bool {
        Self.safeName(name) && (0...Self.limit).contains(size)
            && (1...128).contains(version.utf8.count)
            && version.utf8.allSatisfy { (33...126).contains($0) }
    }
}

/// Isolate each transfer so exporting a file never replaces a local file.
/// Keep this object alive until the system export sheet has closed.
final class TransferFile: Identifiable {
    let url: URL
    private let directory: URL

    init(name: String) throws {
        guard OutboxFile.safeName(name) else { throw JWMError.http(422) }
        directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        url = directory.appendingPathComponent(name, isDirectory: false)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        do {
            try Data().write(to: url, options: [.withoutOverwriting, .completeFileProtection])
        } catch {
            remove()
            throw error
        }
    }

    func remove() { try? FileManager.default.removeItem(at: directory) }
    deinit { remove() }

    /// Read a file provider's URL under coordination, off the main actor.
    /// Release the security scope before any network waits. A local snapshot
    /// also prevents an edited source file from changing between appends.
    static func snapshot(_ source: URL) async throws -> (TransferFile, Int) {
        guard source.isFileURL else { throw JWMError.http(422) }
        let scoped = source.startAccessingSecurityScopedResource()
        defer { if scoped { source.stopAccessingSecurityScopedResource() } }
        let file = try TransferFile(name: source.lastPathComponent)
        var failure: NSError?
        var result: Result<Int, Error>?
        NSFileCoordinator(filePresenter: nil).coordinate(readingItemAt: source, options: .withoutChanges, error: &failure) { url in
            result = Result {
                let info = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey])
                guard info.isRegularFile == true, info.isSymbolicLink != true,
                      let size = info.fileSize, size >= 0 else { throw JWMError.http(422) }
                guard size <= OutboxFile.limit else { throw JWMError.http(413) }
                let input = try FileHandle(forReadingFrom: url)
                defer { try? input.close() }
                let output = try FileHandle(forWritingTo: file.url)
                defer { try? output.close() }
                var copied = 0
                while let bytes = try input.read(upToCount: 128 * 1024), !bytes.isEmpty {
                    try Task.checkCancellation()
                    copied += bytes.count
                    guard copied <= size else { throw JWMError.http(409) }
                    try output.write(contentsOf: bytes)
                }
                guard copied == size else { throw JWMError.http(409) }
                return copied
            }
        }
        if let failure { throw failure }
        guard let result else { throw JWMError.invalidResponse }
        return (file, try result.get())
    }
}

@MainActor
struct PhoneFiles {
    private static let chunkLimit = 128 * 1024
    let authorized: @MainActor () -> Bool
    let request: @MainActor ([String: Any]) async throws -> Data

    private func check() throws {
        try Task.checkCancellation()
        guard authorized() else { throw CancellationError() }
    }

    func list() async throws -> [OutboxFile] {
        struct Listing: Decodable { let files: [OutboxFile] }
        try check()
        let response = try await request(["op": "list"])
        try check()
        let files = try JSONDecoder().decode(Listing.self, from: response).files
        guard files.count <= 64, files.allSatisfy(\.valid),
              Set(files.map(\.id)).count == files.count else { throw JWMError.invalidResponse }
        return files
    }

    func upload(_ source: URL, progress: (Int, Int) -> Void) async throws {
        struct Upload: Decodable { let id: UInt32; let chunk: Int }
        try check()
        let (snapshot, size) = try await TransferFile.snapshot(source)
        defer { snapshot.remove() }
        let input = try FileHandle(forReadingFrom: snapshot.url)
        defer { try? input.close() }
        progress(0, size)
        try check()
        let reply = try await request(["op": "begin", "name": snapshot.url.lastPathComponent, "size": size])
        let upload = try JSONDecoder().decode(Upload.self, from: reply)
        guard upload.id != 0 else { throw JWMError.invalidResponse }
        do {
            guard (1024...Self.chunkLimit).contains(upload.chunk) else { throw JWMError.invalidResponse }
            var offset = 0
            while offset < size {
                try check()
                let count = min(upload.chunk, size - offset)
                guard let part = try input.read(upToCount: count), part.count == count else {
                    throw JWMError.invalidResponse
                }
                let response = try await request([
                    "op": "append", "id": upload.id, "offset": offset, "data": part.base64EncodedString()
                ])
                try check()
                guard response.isEmpty else { throw JWMError.invalidResponse }
                offset += part.count
                progress(offset, size)
            }
            try check()
            let response = try await request(["op": "finish", "id": upload.id])
            guard response.isEmpty else { throw JWMError.invalidResponse }
        } catch {
            // Cancellation of the transfer task must not also suppress the
            // best-effort cancellation of the unpublished file on the host.
            switch error {
            case JWMError.http(401), JWMError.http(403): break
            default:
                let cleanup = Task { @MainActor in
                    _ = try? await request(["op": "cancel", "id": upload.id])
                }
                await cleanup.value
            }
            throw error
        }
    }

    func download(_ item: OutboxFile, progress: (Int, Int) -> Void) async throws -> TransferFile {
        struct Part: Decodable { let size: Int; let data: String }
        try check()
        guard item.valid else { throw JWMError.invalidResponse }
        let file = try TransferFile(name: item.name)
        let output = try FileHandle(forWritingTo: file.url)
        defer { try? output.close() }
        var offset = 0
        progress(0, item.size)
        // A zero-byte file also requires a successful version check.
        repeat {
            try check()
            let response = try await request([
                "op": "download", "name": item.name, "version": item.version, "offset": offset
            ])
            try check()
            let part = try JSONDecoder().decode(Part.self, from: response)
            let expected = min(item.size - offset, Self.chunkLimit)
            guard part.size == item.size, part.data.utf8.count == ((expected + 2) / 3) * 4,
                  let bytes = Data(base64Encoded: part.data), bytes.count == expected
            else { throw JWMError.invalidResponse }
            try output.write(contentsOf: bytes)
            offset += bytes.count
            progress(offset, item.size)
        } while offset < item.size
        try check()
        return file
    }
}
#endif
