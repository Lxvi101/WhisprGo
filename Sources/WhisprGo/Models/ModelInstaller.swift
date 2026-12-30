import FluidAudio
import Foundation
import WhisperKit

/// The only place that downloads speech models. It runs when someone asks for
/// a download (a Download button, or `--download` on the command line) and
/// never as a side effect of selecting or loading a model.
enum ModelInstaller {
    static func install(
        _ model: TranscriptionModel,
        progress: @escaping @Sendable (Double) -> Void
    ) async throws {
        guard model.isLocal, !ModelCache.isDownloaded(model.id) else { return }
        let relay = DownloadProgressRelay(output: progress)
        let root = try ModelCache.downloadRoot(for: model.id)
        try checkFreeSpace(for: model, at: root)

        switch model.backend {
        case let .localPhonon(variant, _):
            let folder = try await PhononInstaller.install(variant, into: root) { relay.send($0) }
            ModelCache.record(folder: folder, for: model.id)

        case .localTinyASR:
            try await TinyASRInstaller.install(TinyASRLanguage.selected, into: root) { relay.send($0) }
            ModelCache.record(folder: root, for: model.id)

        case let .localCohere(variant, _):
            let folder = try await CohereInstaller.install(variant, into: root) { relay.send($0) }
            ModelCache.record(folder: folder, for: model.id)

        case .localParakeet:
            let directory = try ModelCache.parakeetDirectory(for: model.id)
            let downloadProgress = SegmentedDownloadProgress(segmentCount: 4) { relay.send($0) }
            _ = try await AsrModels.download(
                to: directory,
                version: .v3,
                encoderPrecision: .int8,
                progressHandler: { downloadProgress.receive($0) }
            )
            try Task.checkCancellation()
            ModelCache.record(folder: directory, for: model.id)

        case let .localWhisper(variant, _):
            let folder = try await WhisperKit.download(
                variant: variant,
                downloadBase: root,
                useBackgroundSession: false,
                progressCallback: { relay.send($0.fractionCompleted) }
            )
            try Task.checkCancellation()
            ModelCache.record(folder: folder, for: model.id)

        case .openAI:
            return
        }
        relay.send(1)
    }

    /// Unpacking needs room next to the download, and macOS misbehaves on a
    /// completely full disk, so keep some space free.
    private static func checkFreeSpace(for model: TranscriptionModel, at root: URL) throws {
        let needed = Int64(model.downloadMegabytes ?? 0) * 1_000_000 + 500_000_000
        let values = try? root.resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
        guard let available = values?.volumeAvailableCapacityForImportantUsage, available > 0 else { return }
        guard available >= needed else {
            throw ModelDownloadError.insufficientSpace(neededBytes: needed)
        }
    }
}

/// FluidAudio reports progress independently for each of Parakeet's four
/// Core ML components. This turns those resets into one monotonic UI value.
private final class SegmentedDownloadProgress: @unchecked Sendable {
    private let lock = NSLock()
    private let segmentCount: Int
    private let output: @Sendable (Double) -> Void
    private var completedSegments = 0
    private var previousFraction = 0.0

    init(segmentCount: Int, output: @escaping @Sendable (Double) -> Void) {
        self.segmentCount = segmentCount
        self.output = output
    }

    func receive(_ progress: DownloadProgress) {
        lock.lock()
        if progress.fractionCompleted + 0.01 < previousFraction {
            completedSegments = min(completedSegments + 1, segmentCount - 1)
        }
        previousFraction = progress.fractionCompleted
        let combined = min(
            1,
            (Double(completedSegments) + progress.fractionCompleted) / Double(segmentCount)
        )
        lock.unlock()
        output(combined)
    }
}

/// Network progress can arrive for every response chunk. Publishing at display
/// rates only creates needless view work, so state is capped at ten updates per
/// second while completion is always delivered immediately.
private final class DownloadProgressRelay: @unchecked Sendable {
    private let lock = NSLock()
    private let output: @Sendable (Double) -> Void
    private var lastEmissionTime = 0.0
    private var didEmitCompletion = false

    init(output: @escaping @Sendable (Double) -> Void) {
        self.output = output
    }

    func send(_ value: Double) {
        let clamped = max(0, min(1, value))
        let now = ProcessInfo.processInfo.systemUptime

        lock.lock()
        let isNewCompletion = clamped >= 0.999 && !didEmitCompletion
        let shouldEmit = lastEmissionTime == 0
            || now - lastEmissionTime >= 0.1
            || isNewCompletion
        if shouldEmit {
            lastEmissionTime = now
        }
        if isNewCompletion {
            didEmitCompletion = true
        }
        lock.unlock()

        if shouldEmit {
            output(clamped)
        }
    }
}
