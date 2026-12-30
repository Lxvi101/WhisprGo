import CryptoKit
import Foundation

/// One published model file, pinned by revision (in the URL), size and digest.
struct RemoteModelFile: Hashable, Sendable {
    let url: URL
    /// Where the file belongs inside the installed model directory.
    let path: String
    let bytes: Int64
    let sha256: String

    static func huggingFace(
        _ repository: String,
        revision: String,
        source: String,
        path: String,
        bytes: Int64,
        sha256: String
    ) -> RemoteModelFile {
        RemoteModelFile(
            url: URL(string: "https://huggingface.co/\(repository)/resolve/\(revision)/\(source)")!,
            path: path,
            bytes: bytes,
            sha256: sha256
        )
    }
}

enum ModelDownloadError: LocalizedError, Equatable {
    case download(String)
    case checksum(String)
    case insufficientSpace(neededBytes: Int64)

    var errorDescription: String? {
        switch self {
        case let .download(detail):
            return "The model could not be downloaded: \(detail)"
        case let .checksum(file):
            return "The downloaded \(file) did not match its published checksum. Try again."
        case let .insufficientSpace(bytes):
            let size = ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
            return "There is not enough free space for this model. It needs \(size)."
        }
    }
}

/// Downloads a list of files into a directory, verifying each one. Files that
/// are already there and intact are kept, so a failed download continues with
/// the first missing file.
enum ModelFileSet {
    static func download(
        _ files: [RemoteModelFile],
        into directory: URL,
        progress: @escaping @Sendable (Double) -> Void
    ) async throws {
        let fileManager = FileManager.default
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        let total = Double(max(1, files.reduce(0) { $0 + $1.bytes }))
        var finished: Int64 = 0

        for file in files {
            try Task.checkCancellation()
            let destination = directory.appendingPathComponent(file.path)
            if !isIntact(file, at: destination) {
                try fileManager.createDirectory(
                    at: destination.deletingLastPathComponent(),
                    withIntermediateDirectories: true
                )
                let base = Double(finished)
                try await ModelFileDownloader.download(
                    file.url,
                    to: destination,
                    expectedBytes: file.bytes
                ) { fraction in
                    progress((base + fraction * Double(file.bytes)) / total)
                }
                try Task.checkCancellation()
                guard try ModelFileDownloader.sha256(of: destination) == file.sha256 else {
                    try? fileManager.removeItem(at: destination)
                    throw ModelDownloadError.checksum(destination.lastPathComponent)
                }
            }
            finished += file.bytes
            progress(Double(finished) / total)
        }
    }

    private static func isIntact(_ file: RemoteModelFile, at url: URL) -> Bool {
        let size = (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? NSNumber)?
            .int64Value
        return size == file.bytes && (try? ModelFileDownloader.sha256(of: url)) == file.sha256
    }
}

/// A file download with progress, cooperative cancellation, and automatic
/// resumption when the connection drops.
final class ModelFileDownloader: NSObject, URLSessionDownloadDelegate, @unchecked Sendable {
    private static let maximumAttempts = 5

    private let destination: URL
    private let expectedBytes: Int64
    private let progress: @Sendable (Double) -> Void
    private var continuation: CheckedContinuation<Void, Error>?
    private let lock = NSLock()

    /// A dropped connection, with the bytes received so far.
    private struct Interruption: Error {
        let resumeData: Data
        let underlying: Error
    }

    private init(destination: URL, expectedBytes: Int64, progress: @escaping @Sendable (Double) -> Void) {
        self.destination = destination
        self.expectedBytes = expectedBytes
        self.progress = progress
    }

    static func download(
        _ url: URL,
        to destination: URL,
        expectedBytes: Int64,
        progress: @escaping @Sendable (Double) -> Void
    ) async throws {
        var resumeData: Data?
        for attempt in 1...maximumAttempts {
            do {
                try await run(
                    url,
                    resumeData: resumeData,
                    delegate: ModelFileDownloader(
                        destination: destination,
                        expectedBytes: expectedBytes,
                        progress: progress
                    )
                )
                return
            } catch let interruption as Interruption {
                guard attempt < maximumAttempts else {
                    throw ModelDownloadError.download(interruption.underlying.localizedDescription)
                }
                resumeData = interruption.resumeData
                try await Task.sleep(for: .seconds(attempt * 2))
            }
        }
    }

    static func sha256(of url: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        var hasher = SHA256()
        while try autoreleasepool(invoking: {
            guard let chunk = try handle.read(upToCount: 4 << 20), !chunk.isEmpty else { return false }
            hasher.update(data: chunk)
            return true
        }) {}
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    private static func run(_ url: URL, resumeData: Data?, delegate: ModelFileDownloader) async throws {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.timeoutIntervalForRequest = 60
        let session = URLSession(configuration: configuration, delegate: delegate, delegateQueue: nil)
        defer { session.finishTasksAndInvalidate() }

        let task = resumeData.map(session.downloadTask(withResumeData:)) ?? session.downloadTask(with: url)
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                delegate.lock.withLock { delegate.continuation = continuation }
                task.resume()
            }
        } onCancel: {
            task.cancel()
        }
    }

    private func resume(with result: Result<Void, Error>) {
        let continuation = lock.withLock { () -> CheckedContinuation<Void, Error>? in
            defer { self.continuation = nil }
            return self.continuation
        }
        continuation?.resume(with: result)
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didWriteData bytesWritten: Int64,
        totalBytesWritten: Int64,
        totalBytesExpectedToWrite: Int64
    ) {
        progress(min(1, Double(totalBytesWritten) / Double(max(expectedBytes, 1))))
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didFinishDownloadingTo location: URL
    ) {
        do {
            if let response = downloadTask.response as? HTTPURLResponse,
               !(200..<300).contains(response.statusCode)
            {
                throw ModelDownloadError.download("HTTP \(response.statusCode)")
            }
            let size = (try FileManager.default.attributesOfItem(atPath: location.path)[.size] as? NSNumber)?
                .int64Value ?? 0
            guard size == expectedBytes else {
                throw ModelDownloadError.download("received \(size) of \(expectedBytes) bytes")
            }
            try? FileManager.default.removeItem(at: destination)
            try FileManager.default.moveItem(at: location, to: destination)
            resume(with: .success(()))
        } catch {
            resume(with: .failure(error))
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        guard let error else { return }
        if (error as? URLError)?.code == .cancelled {
            resume(with: .failure(CancellationError()))
        } else if let resumeData = (error as? URLError)?.downloadTaskResumeData {
            resume(with: .failure(Interruption(resumeData: resumeData, underlying: error)))
        } else {
            resume(with: .failure(ModelDownloadError.download(error.localizedDescription)))
        }
    }
}
