import Foundation

enum CohereInstaller {
    static func installedDirectory(for variant: CohereVariant, in root: URL) -> URL {
        // Named after the revision, so an app update that pins a newer
        // conversion never loads an older one.
        root.appendingPathComponent("cohere-\(variant.revision.prefix(8))", isDirectory: true)
    }

    static func isInstalled(_ variant: CohereVariant, in root: URL) -> Bool {
        FileManager.default.fileExists(atPath: installedDirectory(for: variant, in: root).path)
    }

    /// Downloads into a staging folder that becomes the model only once every
    /// file is verified. A failed download keeps its finished files, so trying
    /// again continues; a cancelled one leaves nothing behind.
    static func install(
        _ variant: CohereVariant,
        into root: URL,
        progress: @escaping @Sendable (Double) -> Void
    ) async throws -> URL {
        let destination = installedDirectory(for: variant, in: root)
        guard !isInstalled(variant, in: root) else { return destination }
        let staging = root.appendingPathComponent(
            "partial-\(destination.lastPathComponent)",
            isDirectory: true
        )
        do {
            try await ModelFileSet.download(variant.files, into: staging, progress: progress)
            try Task.checkCancellation()
        } catch is CancellationError {
            try? FileManager.default.removeItem(at: staging)
            throw CancellationError()
        }
        try FileManager.default.moveItem(at: staging, to: destination)
        return destination
    }
}
