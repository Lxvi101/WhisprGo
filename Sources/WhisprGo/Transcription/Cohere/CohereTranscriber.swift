import FluidAudio
import Foundation

/// Cohere Transcribe 2.0 on Core ML. It detects the spoken language itself.
struct CohereTranscriber: Sendable {
    private let pipeline = CoherePipeline()
    private let models: CoherePipeline.LoadedModels

    init(directory: URL, variant: CohereVariant) async throws {
        models = try await CoherePipeline.loadModels(
            encoderDir: directory,
            decoderDir: directory,
            vocabDir: directory,
            model: variant.model,
            // Core ML compiles this encoder for the Neural Engine again in
            // every process, about a minute on an M1 Pro. The GPU is ready in
            // about five seconds and still takes well under a second per clip.
            encoderComputeUnits: .cpuAndGPU,
            wordTimestamps: false
        )
    }

    /// The first prediction is slower than the rest, so spend it on silence.
    func warmUp() async throws {
        _ = try await transcribe([Float](repeating: 0, count: CohereAsrConfig.sampleRate))
    }

    func transcribe(_ samples: [Float]) async throws -> String {
        try await pipeline.transcribeLong(
            audio: samples,
            models: models,
            language: nil,
            // Drops "um" and repeated words, as dictation should.
            transcriptMode: .clean
        ).text
    }
}
