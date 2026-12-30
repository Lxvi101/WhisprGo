import Foundation

/// The dictation modes, applied to sections of a file instead of a live
/// recording. Each section goes through exactly the path a dictation of the
/// same audio would take, minus Accessibility context (there is no focused
/// text field for a file).
final class FileTranscriptionEngine: @unchecked Sendable {
    struct Configuration: Sendable {
        let mode: DictationMode
        let proEngine: ProModeEngine
        let model: TranscriptionModel
        let profile: ProProfile
        /// Set by `--download`. Without it a missing model is an error.
        var allowsModelDownload = false
    }

    struct SectionResult: Sendable {
        let text: String
        let warning: String?
    }

    let configuration: Configuration
    private let runtime = TranscriptionRuntime()
    private var chatGPTClient: ChatGPTTranscriptionClient?
    private var geminiClient: GeminiTranscriptionClient?
    private var instructClient: OpenAITextClient?

    init(configuration: Configuration) {
        self.configuration = configuration
    }

    /// A short label such as "ChatGPT" or "Pro · Instruct · Phonon 2.5".
    var summary: String {
        switch configuration.mode {
        case .chatGPT:
            return "ChatGPT (\(ChatGPTTranscriptionClient.displayName))"
        case .fast:
            return "Fast · \(configuration.model.name)"
        case .pro:
            switch configuration.proEngine {
            case .instruct:
                return "Pro · Instruct (\(configuration.model.name) + \(OpenAITextClient.model)) · profile \(configuration.profile.name)"
            case .geminiTranscribe:
                return "Pro · \(configuration.proEngine.title) · profile \(configuration.profile.name)"
            }
        }
    }

    /// Sections sent concurrently when the caller does not choose.
    var defaultJobs: Int {
        switch configuration.mode {
        case .chatGPT: return 4
        case .fast: return configuration.model.isLocal ? 1 : 4
        case .pro: return 3
        }
    }

    /// Checks credentials and loads any local model before the first file,
    /// so a missing sign-in fails once instead of on every section.
    func prepare(progress: @escaping @Sendable (String) -> Void) async throws {
        switch configuration.mode {
        case .chatGPT:
            _ = try await ChatGPTAuth.shared.validCredentials()
            chatGPTClient = ChatGPTTranscriptionClient(auth: .shared)

        case .fast:
            try await prepareRuntime(progress: progress)

        case .pro:
            switch configuration.proEngine {
            case .instruct:
                guard let apiKey = KeychainStore.openAIAPIKey(), !apiKey.isEmpty else {
                    throw ProTranscriptionError.missingAPIKey
                }
                instructClient = OpenAITextClient(apiKey: apiKey)
                try await prepareRuntime(progress: progress)
            case .geminiTranscribe:
                guard let apiKey = KeychainStore.googleAPIKey(), !apiKey.isEmpty else {
                    throw GeminiTranscriptionError.missingAPIKey
                }
                geminiClient = GeminiTranscriptionClient(apiKey: apiKey)
            }
        }
    }

    private func prepareRuntime(progress: @escaping @Sendable (String) -> Void) async throws {
        let model = configuration.model
        let name = model.name
        if model.isLocal, !ModelCache.isDownloaded(model.id) {
            guard configuration.allowsModelDownload else {
                throw CommandLineUsageError(
                    message: "\(name) is not downloaded. Add --download to download it (\(model.sizeLabel ?? "")), or download it in WhisprGo Settings → Models."
                )
            }
            try await ModelInstaller.install(model) { fraction in
                if fraction < 1 {
                    progress("Downloading \(name)… \(Int(fraction * 100))%")
                }
            }
        }
        progress(model.isLocal ? "Loading \(name)…" : "Preparing \(name)…")
        try await runtime.prepare(model: model)
    }

    func transcribe(section samples: [Float]) async throws -> SectionResult {
        switch configuration.mode {
        case .chatGPT:
            guard let chatGPTClient else { throw TranscriptionError.modelNotReady }
            return SectionResult(text: try await chatGPTClient.transcribe(samples: samples), warning: nil)

        case .fast:
            let text = try await runtime.transcribe(samples: samples, modelID: configuration.model.id)
            return SectionResult(text: text, warning: nil)

        case .pro:
            switch configuration.proEngine {
            case .instruct:
                guard let instructClient else { throw TranscriptionError.modelNotReady }
                let raw = try await runtime.transcribe(samples: samples, modelID: configuration.model.id)
                do {
                    let polished = try await instructClient.polish(
                        raw,
                        context: nil,
                        profilePrompt: configuration.profile.prompt
                    )
                    return SectionResult(text: polished, warning: nil)
                } catch {
                    if Task.isCancelled { throw CancellationError() }
                    return SectionResult(
                        text: raw,
                        warning: "Instruct cleanup failed, kept the Fast transcript: \(error.localizedDescription)"
                    )
                }

            case .geminiTranscribe:
                guard let geminiClient else { throw TranscriptionError.modelNotReady }
                let text = try await geminiClient.transcribe(
                    samples: samples,
                    customVocabulary: GeminiVocabulary.terms(
                        profileText: configuration.profile.prompt,
                        context: nil
                    )
                )
                return SectionResult(text: text, warning: nil)
            }
        }
    }

    /// Rate limits, server errors, and dropped connections are worth another
    /// try. Sign-in, key, and request-shape errors are not.
    static func isRetryable(_ error: Error) -> Bool {
        if error is CancellationError { return false }
        if let error = error as? ChatGPTError {
            switch error {
            case .unreachable, .invalidResponse: return true
            case let .service(code): return code == 429 || code == 408 || code >= 500
            default: return false
            }
        }
        if let error = error as? GeminiTranscriptionError {
            switch error {
            case let .http(status, _): return status == 429 || status == 408 || status >= 500
            case .invalidResponse, .invalidUploadResponse, .emptyOutput: return true
            default: return false
            }
        }
        if error is URLError { return true }
        if let error = error as? TranscriptionError {
            switch error {
            case .remote, .invalidResponse: return true
            default: return false
            }
        }
        return false
    }
}
