import Foundation

/// Downloads one TinyASR language pack, plus the voice activity model every
/// pack needs. Packs for other languages stay until the model is removed.
enum TinyASRInstaller {
    enum InstallError: LocalizedError {
        case unsupportedLanguage(String)
        case archive(String)

        var errorDescription: String? {
            switch self {
            case let .unsupportedLanguage(name):
                return "TinyASR has no model for \(name)."
            case let .archive(file):
                return "The downloaded \(file) could not be unpacked. Try again."
            }
        }
    }

    struct InstalledFiles: Equatable, Sendable {
        let pack: URL
        let voiceActivity: URL
    }

    static func files(for language: TinyASRLanguage) throws -> [RemoteModelFile] {
        guard let pack = TinyASRFiles.pack(language.pack) else {
            throw InstallError.unsupportedLanguage(language.name)
        }
        return [TinyASRFiles.voiceActivity, pack]
    }

    /// nil until everything `language` needs has been downloaded.
    static func installedFiles(for language: TinyASRLanguage, in root: URL) -> InstalledFiles? {
        guard let files = try? files(for: language) else { return nil }
        let urls = files.map { root.appendingPathComponent($0.path) }
        guard urls.allSatisfy({ FileManager.default.fileExists(atPath: $0.path) }) else { return nil }
        return InstalledFiles(pack: urls[1], voiceActivity: urls[0])
    }

    static func install(
        _ language: TinyASRLanguage,
        into root: URL,
        progress: @escaping @Sendable (Double) -> Void
    ) async throws {
        let fileManager = FileManager.default
        let missing = try files(for: language).filter {
            !fileManager.fileExists(atPath: root.appendingPathComponent($0.path).path)
        }
        guard !missing.isEmpty else { return }

        let staging = root.appendingPathComponent("staging-\(UUID().uuidString)", isDirectory: true)
        defer { try? fileManager.removeItem(at: staging) }
        try await ModelFileSet.download(missing, into: staging, progress: progress)
        for file in missing {
            try Task.checkCancellation()
            let archive = try Data(
                contentsOf: staging.appendingPathComponent(file.path),
                options: .mappedIfSafe
            )
            guard let contents = Gzip.decompress(archive) else {
                throw InstallError.archive(file.path)
            }
            // An atomic write: the file's presence marks it as complete.
            try contents.write(to: root.appendingPathComponent(file.path), options: .atomic)
        }
    }
}

/// Unpacks a single-member gzip file (RFC 1952).
enum Gzip {
    static func decompress(_ archive: Data) -> Data? {
        let bytes = Data(archive)
        // 10-byte header, deflate method, and an 8-byte checksum/size trailer.
        guard bytes.count > 18, bytes[0] == 0x1F, bytes[1] == 0x8B, bytes[2] == 8 else { return nil }
        let flags = bytes[3]
        var offset = 10
        if flags & 0x04 != 0 {
            offset += 2 + Int(bytes[offset]) + Int(bytes[offset + 1]) << 8
        }
        // Optional zero-terminated file name and comment.
        for flag in [UInt8(0x08), 0x10] where flags & flag != 0 {
            guard offset < bytes.count, let end = bytes[offset...].firstIndex(of: 0) else { return nil }
            offset = end + 1
        }
        if flags & 0x02 != 0 { offset += 2 }
        guard offset < bytes.count - 8 else { return nil }

        let deflated = bytes[offset..<(bytes.count - 8)]
        let expectedSize = bytes.suffix(4).reversed().reduce(0) { $0 << 8 | Int($1) }
        guard let output = try? (Data(deflated) as NSData).decompressed(using: .zlib) as Data,
              output.count == expectedSize
        else { return nil }
        return output
    }
}
