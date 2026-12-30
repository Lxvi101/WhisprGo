import Foundation
import TinyASR

/// Telegram's TinyASR, a small CPU model for one language at a time.
/// Calls must not overlap; `TranscriptionRuntime` serializes them.
final class TinyASRTranscriber: @unchecked Sendable {
    enum TinyASRError: LocalizedError {
        case load(String)
        case recognition(String)

        var errorDescription: String? {
            switch self {
            case let .load(detail): return "TinyASR could not be loaded: \(detail)"
            case let .recognition(detail): return "TinyASR could not transcribe: \(detail)"
            }
        }
    }

    private struct Word: Decodable {
        let text: String
        /// True when the word is written without a space before it.
        let join: Bool?
    }

    private static let errorCapacity = 512
    /// Handing audio over in pieces lets a cancelled draft stop early.
    private static let pieceSamples = 16_000 * 10

    private let models: OpaquePointer
    private let language: TinyASRLanguage

    init(files: TinyASRInstaller.InstalledFiles, language: TinyASRLanguage) throws {
        var error = [CChar](repeating: 0, count: Self.errorCapacity)
        guard let models = tinyasr_load_file(
            files.pack.path,
            files.voiceActivity.path,
            &error,
            error.count
        ) else {
            throw TinyASRError.load(String(cString: error))
        }
        tinyasr_set_threads(models, Self.performanceCoreCount)
        self.models = models
        self.language = language
    }

    deinit {
        tinyasr_free(models)
    }

    func transcribe(_ samples: [Float]) throws -> String {
        var error = [CChar](repeating: 0, count: Self.errorCapacity)
        // Beam 0 is the library's default accuracy.
        guard let file = tinyasr_file_new(models, language.code, 0, &error, error.count) else {
            throw TinyASRError.recognition(String(cString: error))
        }
        defer { tinyasr_file_free(file) }

        var transcript = ""
        for start in stride(from: 0, to: samples.count, by: Self.pieceSamples) {
            let piece = samples[start..<min(start + Self.pieceSamples, samples.count)]
            piece.withUnsafeBufferPointer { tinyasr_file_push(file, $0.baseAddress, $0.count) }
            try drain(file, into: &transcript)
        }
        tinyasr_file_finish(file)
        try drain(file, into: &transcript)
        return transcript
    }

    private func drain(_ file: OpaquePointer, into transcript: inout String) throws {
        while let json = tinyasr_file_next(file) {
            try Task.checkCancellation()
            let words = try JSONDecoder().decode([Word].self, from: Data(String(cString: json).utf8))
            for word in words {
                if !transcript.isEmpty, word.join != true { transcript.append(" ") }
                transcript.append(word.text)
            }
        }
    }

    /// Efficiency cores only slow the shared steps down, and the library
    /// stops scaling at about four threads.
    private static var performanceCoreCount: UInt32 {
        var count: Int32 = 0
        var size = MemoryLayout<Int32>.size
        guard sysctlbyname("hw.perflevel0.physicalcpu", &count, &size, nil, 0) == 0 else { return 1 }
        return UInt32(max(1, min(4, count)))
    }
}
