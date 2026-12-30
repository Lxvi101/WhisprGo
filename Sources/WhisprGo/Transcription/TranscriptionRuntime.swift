import Foundation
import FluidAudio
import MLX
import WhisperKit

actor TranscriptionRuntime {
    private enum PreparedBackend {
        case phonon(PhononTranscriber)
        case tinyASR(TinyASRTranscriber)
        case cohere(CohereTranscriber)
        case parakeet(AsrManager)
        case whisper(WhisperKit)
        case openAI(RemoteTranscriptionClient, model: String)
    }

    private var desiredModelID: String?
    private var preparedModelID: String?
    private var backend: PreparedBackend?
    private var isTranscribing = false
    private var transcriptionWaiters: [CheckedContinuation<Void, Never>] = []

    /// Loads a model that is already on this Mac. Throws `modelNotDownloaded`
    /// instead of fetching anything; downloads belong to `ModelInstaller`.
    func prepare(model: TranscriptionModel) async throws {
        desiredModelID = model.id
        preparedModelID = nil
        backend = nil

        let folder = ModelCache.cachedFolder(for: model.id)
        if model.isLocal {
            guard folder != nil, ModelCache.isDownloaded(model.id) else {
                throw TranscriptionError.modelNotDownloaded(model.name)
            }
        }
        Memory.clearCache()

        let prepared: PreparedBackend
        switch model.backend {
        case let .localPhonon(variant, _):
            guard let folder else { throw TranscriptionError.modelNotDownloaded(model.name) }
            let transcriber = try PhononTranscriber(directory: folder, variant: variant)
            transcriber.warmUp()
            prepared = .phonon(transcriber)

        case .localTinyASR:
            let language = TinyASRLanguage.selected
            guard let folder,
                  let files = TinyASRInstaller.installedFiles(for: language, in: folder)
            else { throw TranscriptionError.modelNotDownloaded(model.name) }
            prepared = .tinyASR(try TinyASRTranscriber(files: files, language: language))

        case let .localCohere(variant, _):
            guard let folder else { throw TranscriptionError.modelNotDownloaded(model.name) }
            let transcriber = try await CohereTranscriber(directory: folder, variant: variant)
            guard desiredModelID == model.id, !Task.isCancelled else {
                throw CancellationError()
            }
            try await transcriber.warmUp()
            prepared = .cohere(transcriber)

        case .localParakeet:
            guard let folder else { throw TranscriptionError.modelNotDownloaded(model.name) }
            prepared = .parakeet(AsrManager(
                config: ASRConfig(
                    parallelChunkConcurrency: 1,
                    // FluidAudio documents an encoder-context drift on v3
                    // multilingual audio longer than one model window.
                    melChunkContext: false
                ),
                models: try AsrModels.loadLocal(
                    from: folder,
                    version: .v3,
                    encoderPrecision: .int8
                )
            ))

        case .localWhisper:
            guard let folder else { throw TranscriptionError.modelNotDownloaded(model.name) }
            let configuration = WhisperKitConfig(
                modelFolder: folder.path,
                computeOptions: ModelComputeOptions(),
                verbose: false,
                prewarm: true,
                load: true,
                download: false
            )
            prepared = .whisper(try await WhisperKit(configuration))

        case let .openAI(remoteModel):
            guard let apiKey = KeychainStore.openAIAPIKey(), !apiKey.isEmpty else {
                throw TranscriptionError.missingAPIKey
            }
            prepared = .openAI(RemoteTranscriptionClient(apiKey: apiKey), model: remoteModel)
        }

        guard desiredModelID == model.id, !Task.isCancelled else {
            throw CancellationError()
        }
        backend = prepared
        preparedModelID = model.id
    }

    func transcribe(samples: [Float], modelID: String) async throws -> String {
        // Actors are reentrant across the Core ML awaits. A canceled draft
        // must finish using the backend before another recording can use it.
        if isTranscribing {
            await withCheckedContinuation { transcriptionWaiters.append($0) }
        } else {
            isTranscribing = true
        }
        defer {
            if transcriptionWaiters.isEmpty {
                isTranscribing = false
            } else {
                transcriptionWaiters.removeFirst().resume()
            }
        }
        try Task.checkCancellation()
        guard modelID == preparedModelID, let backend else {
            throw TranscriptionError.modelNotReady
        }

        switch backend {
        case let .phonon(transcriber):
            let transcript = transcriber.transcribe(samples)
            try Task.checkCancellation()
            return TextSanitizer.sanitize(transcript)

        case let .tinyASR(transcriber):
            return TextSanitizer.sanitize(try transcriber.transcribe(samples))

        case let .cohere(transcriber):
            let transcript = try await transcriber.transcribe(samples)
            try Task.checkCancellation()
            return TextSanitizer.sanitize(transcript)

        case let .parakeet(pipeline):
            let decoderLayers = await pipeline.decoderLayerCount
            var decoderState = try TdtDecoderState(decoderLayers: decoderLayers)
            let result = try await pipeline.transcribe(
                samples,
                decoderState: &decoderState,
                language: Self.preferredParakeetLanguage
            )
            return TextSanitizer.sanitize(result.text)

        case let .whisper(pipeline):
            let options = DecodingOptions(
                verbose: false,
                temperature: 0,
                temperatureFallbackCount: 2,
                skipSpecialTokens: true,
                withoutTimestamps: true,
                wordTimestamps: false,
                concurrentWorkerCount: 1
            )
            let results = try await pipeline.transcribe(
                audioArray: samples,
                decodeOptions: options
            )
            return TextSanitizer.sanitize(results.map(\.text).joined(separator: " "))

        case let .openAI(client, remoteModel):
            return try await client.transcribe(samples: samples, model: remoteModel)
        }
    }

    /// Opens the cloud model's connection while the user speaks. Local models
    /// need nothing.
    func prewarm() {
        if case let .openAI(client, _) = backend { client.prewarm() }
    }

    func release() {
        desiredModelID = nil
        preparedModelID = nil
        backend = nil
        Memory.clearCache()
    }

    /// Parakeet v3 still performs acoustic language recognition. This hint
    /// only rejects tokens from the wrong writing system, preventing a noisy
    /// input from sending the decoder into an unrelated Cyrillic/Greek path.
    private static var preferredParakeetLanguage: Language? {
        guard let preferred = Locale.preferredLanguages.first else { return nil }
        let code = preferred
            .split(separator: "-", maxSplits: 1)
            .first
            .map(String.init)
        return code.flatMap(Language.init(rawValue:))
    }
}
