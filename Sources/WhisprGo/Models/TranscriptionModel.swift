import Foundation

enum TranscriptionBackend: Hashable, Sendable {
    case localPhonon(PhononVariant, sizeMB: Int)
    /// One language pack at a time; the size is that of a typical pack.
    case localTinyASR(sizeMB: Int)
    case localCohere(CohereVariant, sizeMB: Int)
    case localParakeet(sizeMB: Int)
    case localWhisper(variant: String, sizeMB: Int)
    case openAI(model: String)
}

enum ModelTier: Hashable, Sendable {
    /// The current on-device generation, shown first.
    case featured
    /// Older on-device engines, still supported for existing setups.
    case legacy
    case cloud
}

struct TranscriptionModel: Identifiable, Hashable, Sendable {
    /// Benchmark facts shown on featured model cards.
    struct Highlights: Hashable, Sendable {
        let languageCount: Int
        /// Average word error rate on the Open ASR Leaderboard's seven
        /// English test sets, in percent (lower is better). nil when the
        /// model has no published result there.
        let englishWordErrorRate: Double?
        let tagline: String
    }

    let id: String
    let name: String
    let detail: String
    let backend: TranscriptionBackend
    let languages: String
    let speed: String
    let tier: ModelTier
    var highlights: Highlights? = nil

    var isLocal: Bool {
        switch backend {
        case .localPhonon, .localTinyASR, .localCohere, .localParakeet, .localWhisper:
            return true
        case .openAI:
            return false
        }
    }

    var providerName: String {
        isLocal ? "On device" : "OpenAI"
    }

    /// Download size in megabytes; nil for cloud models.
    var downloadMegabytes: Int? {
        switch backend {
        case let .localPhonon(_, size),
             let .localTinyASR(size),
             let .localCohere(_, size),
             let .localParakeet(size),
             let .localWhisper(_, size):
            return size
        case .openAI:
            return nil
        }
    }

    var sizeLabel: String? {
        downloadMegabytes.map { size in
            size >= 1_000
                ? String(format: "%.1f GB", Double(size) / 1_000)
                : "\(size) MB"
        }
    }
}

enum ModelCatalog {
    /// Selected on a new installation. It still waits for a download click.
    static let defaultModelID = "local.phonon.2.5"
    static let tinyASRModelID = "local.tinyasr"

    static let all: [TranscriptionModel] = [
        TranscriptionModel(
            id: "local.phonon.2.5",
            name: "Phonon 2.5",
            detail: "Accurate dictation in 25 languages, on device",
            backend: .localPhonon(.multilingual, sizeMB: 163),
            languages: "25 European languages",
            speed: "Very fast",
            tier: .featured,
            highlights: .init(
                languageCount: 25,
                englishWordErrorRate: 5.06,
                tagline: "Best all-rounder"
            )
        ),
        TranscriptionModel(
            id: "local.phonon.2.5.en",
            name: "Phonon 2.5 English",
            detail: "The most accurate on-device model for English",
            backend: .localPhonon(.english, sizeMB: 164),
            languages: "English",
            speed: "Very fast",
            tier: .featured,
            highlights: .init(
                languageCount: 1,
                englishWordErrorRate: 4.82,
                tagline: "Sharpest English"
            )
        ),
        TranscriptionModel(
            id: "local.cohere.transcribe.2.nano",
            name: "Cohere Transcribe 2 Nano",
            detail: "Accurate in 14 languages, including Arabic, Chinese, Japanese, Korean and Vietnamese",
            backend: .localCohere(.nano, sizeMB: 454),
            languages: "14 languages",
            speed: "Fast",
            tier: .featured,
            highlights: .init(
                languageCount: 14,
                englishWordErrorRate: 5.22,
                tagline: "Europe and Asia"
            )
        ),
        TranscriptionModel(
            id: ModelCatalog.tinyASRModelID,
            name: "TinyASR",
            detail: "Telegram's small model. Transcribes one language at a time, chosen by you",
            backend: .localTinyASR(sizeMB: 35),
            languages: "75 languages",
            speed: "Very fast",
            tier: .featured,
            highlights: .init(
                languageCount: 75,
                englishWordErrorRate: nil,
                tagline: "Tiny, by Telegram"
            )
        ),
        TranscriptionModel(
            id: "local.parakeet.v3",
            name: "Parakeet TDT 0.6B v3",
            detail: "The previous default, on Core ML",
            backend: .localParakeet(sizeMB: 483),
            languages: "25 European languages",
            speed: "Ultra fast",
            tier: .legacy
        ),
        TranscriptionModel(
            id: "local.tiny.en",
            name: "Whisper Tiny English",
            detail: "Smallest footprint and fastest response",
            backend: .localWhisper(variant: "openai_whisper-tiny.en", sizeMB: 75),
            languages: "English",
            speed: "Fastest",
            tier: .legacy
        ),
        TranscriptionModel(
            id: "local.base.en",
            name: "Whisper Base English",
            detail: "The best everyday speed and memory balance",
            backend: .localWhisper(variant: "openai_whisper-base.en", sizeMB: 145),
            languages: "English",
            speed: "Very fast",
            tier: .legacy
        ),
        TranscriptionModel(
            id: "local.small",
            name: "Whisper Small",
            detail: "More accurate multilingual dictation",
            backend: .localWhisper(variant: "openai_whisper-small", sizeMB: 488),
            languages: "Multilingual",
            speed: "Fast",
            tier: .legacy
        ),
        TranscriptionModel(
            id: "local.large.turbo",
            name: "Whisper Large v3 Turbo",
            detail: "Highest Whisper accuracy with a larger memory cost",
            backend: .localWhisper(
                variant: "openai_whisper-large-v3-v20240930_turbo_632MB",
                sizeMB: 632
            ),
            languages: "Multilingual",
            speed: "Balanced",
            tier: .legacy
        ),
        TranscriptionModel(
            id: "openai.gpt-transcribe",
            name: "GPT Transcribe",
            detail: "OpenAI's recommended file transcription model",
            backend: .openAI(model: "gpt-transcribe"),
            languages: "Multilingual",
            speed: "Cloud",
            tier: .cloud
        ),
        TranscriptionModel(
            id: "openai.gpt-4o-mini-transcribe",
            name: "GPT-4o Mini Transcribe",
            detail: "A compact API-backed transcription option",
            backend: .openAI(model: "gpt-4o-mini-transcribe"),
            languages: "Multilingual",
            speed: "Cloud",
            tier: .cloud
        ),
        TranscriptionModel(
            id: "openai.whisper-1",
            name: "Whisper API",
            detail: "Compatibility model for existing OpenAI accounts",
            backend: .openAI(model: "whisper-1"),
            languages: "Multilingual",
            speed: "Cloud",
            tier: .cloud
        ),
    ]

    static let featured = all.filter { $0.tier == .featured }
    static let legacy = all.filter { $0.tier == .legacy }
    static let local = all.filter(\.isLocal)
    static let cloud = all.filter { $0.tier == .cloud }

    static func model(id: String) -> TranscriptionModel {
        all.first { $0.id == id }
            ?? all.first { $0.id == defaultModelID }
            ?? all[0]
    }
}
