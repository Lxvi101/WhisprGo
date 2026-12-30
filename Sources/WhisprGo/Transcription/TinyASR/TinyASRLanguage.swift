import Foundation

/// A language Telegram's TinyASR can recognize. Every recognition uses exactly
/// one, and languages share downloadable packs of about 35 MB.
struct TinyASRLanguage: Hashable, Identifiable, Sendable {
    /// The code the pack itself uses.
    let code: String
    let name: String
    let pack: String

    var id: String { code }

    private static let defaultsKey = "tinyASRLanguage"

    /// The language chosen in the app, or the Mac's preferred one.
    static var selected: TinyASRLanguage {
        get {
            UserDefaults.standard.string(forKey: defaultsKey).flatMap(language(code:))
                ?? preferred(from: Locale.preferredLanguages)
        }
        set { UserDefaults.standard.set(newValue.code, forKey: defaultsKey) }
    }

    static func language(code: String) -> TinyASRLanguage? {
        all.first { $0.code == code }
    }

    static func preferred(from identifiers: [String]) -> TinyASRLanguage {
        for identifier in identifiers {
            let language = Locale.Language(identifier: identifier)
            guard let code = language.languageCode?.identifier else { continue }
            // languageCode alone does not say which script or variant a
            // user writes, so try the pack's variant codes first.
            let candidates: [String]
            switch code {
            case "zh": candidates = [language.script == .hanTraditional ? "zh-Hant" : "zh-Hans"]
            case "sr": candidates = [language.script == .latin ? "sr_latn" : "sr"]
            case "uz": candidates = [language.script == .cyrillic ? "uz-Cyrl" : "uz-Latn"]
            case "nb", "no": candidates = ["no-Bokmål"]
            case "nn": candidates = ["no-Nynorsk"]
            case "ku", "kmr": candidates = ["ku-Kurmanji"]
            case "ckb": candidates = ["ku-Sorani"]
            default: candidates = [code]
            }
            if let match = candidates.lazy.compactMap(Self.language(code:)).first { return match }
        }
        return language(code: "en")!
    }

    static let all: [TinyASRLanguage] = [
        .init(code: "af", name: "Afrikaans", pack: "nl-sv-no-da-is-af"),
        .init(code: "sq", name: "Albanian", pack: "ro-sq"),
        .init(code: "am", name: "Amharic", pack: "am"),
        .init(code: "ar", name: "Arabic", pack: "ar"),
        .init(code: "hy", name: "Armenian", pack: "ka-hy"),
        .init(code: "as", name: "Assamese", pack: "gu-bn-pa-si-or-as"),
        .init(code: "az", name: "Azerbaijani", pack: "tr-az"),
        .init(code: "ba", name: "Bashkir", pack: "tt-ba"),
        .init(code: "be", name: "Belarusian", pack: "be"),
        .init(code: "bn", name: "Bengali", pack: "bn"),
        .init(code: "bs", name: "Bosnian", pack: "bg-sr-hr-bs-sl-mk"),
        .init(code: "bg", name: "Bulgarian", pack: "bg-sr-hr-bs-sl-mk"),
        .init(code: "my", name: "Burmese", pack: "my"),
        .init(code: "yue", name: "Cantonese", pack: "yue"),
        .init(code: "zh-Hans", name: "Chinese (Simplified)", pack: "zh"),
        .init(code: "zh-Hant", name: "Chinese (Traditional)", pack: "zh"),
        .init(code: "hr", name: "Croatian", pack: "bg-sr-hr-bs-sl-mk"),
        .init(code: "cs", name: "Czech", pack: "pl-cs-sk"),
        .init(code: "da", name: "Danish", pack: "nl-sv-no-da-is-af"),
        .init(code: "nl", name: "Dutch", pack: "nl-sv-no-da-is-af"),
        .init(code: "en", name: "English", pack: "en-ru-uk"),
        .init(code: "et", name: "Estonian", pack: "hu-fi-et"),
        .init(code: "fi", name: "Finnish", pack: "hu-fi-et"),
        .init(code: "fr", name: "French", pack: "fr-de"),
        .init(code: "ka", name: "Georgian", pack: "ka-hy"),
        .init(code: "de", name: "German", pack: "fr-de"),
        .init(code: "el", name: "Greek", pack: "el"),
        .init(code: "gu", name: "Gujarati", pack: "gu-bn-pa-si-or-as"),
        .init(code: "he", name: "Hebrew", pack: "he"),
        .init(code: "hi", name: "Hindi", pack: "hi-mr-ur"),
        .init(code: "hu", name: "Hungarian", pack: "hu-fi-et"),
        .init(code: "is", name: "Icelandic", pack: "nl-sv-no-da-is-af"),
        .init(code: "id", name: "Indonesian", pack: "id-ms"),
        .init(code: "it", name: "Italian", pack: "en-es-it-pt"),
        .init(code: "ja", name: "Japanese", pack: "ja"),
        .init(code: "kn", name: "Kannada", pack: "ta-te-kn-ml"),
        .init(code: "kk", name: "Kazakh", pack: "kk-ky"),
        .init(code: "km", name: "Khmer", pack: "en-km"),
        .init(code: "ko", name: "Korean", pack: "ko"),
        .init(code: "ku-Kurmanji", name: "Kurdish (Kurmanji)", pack: "ku"),
        .init(code: "ku-Sorani", name: "Kurdish (Sorani)", pack: "ku"),
        .init(code: "ky", name: "Kyrgyz", pack: "kk-ky"),
        .init(code: "lo", name: "Lao", pack: "th-lo"),
        .init(code: "lv", name: "Latvian", pack: "lt-lv"),
        .init(code: "lt", name: "Lithuanian", pack: "lt-lv"),
        .init(code: "mk", name: "Macedonian", pack: "bg-sr-hr-bs-sl-mk"),
        .init(code: "ms", name: "Malay", pack: "id-ms"),
        .init(code: "ml", name: "Malayalam", pack: "ta-te-kn-ml"),
        .init(code: "mr", name: "Marathi", pack: "hi-mr-ur"),
        .init(code: "mn", name: "Mongolian", pack: "mn"),
        .init(code: "no-Bokmål", name: "Norwegian (Bokmål)", pack: "nl-sv-no-da-is-af"),
        .init(code: "no-Nynorsk", name: "Norwegian (Nynorsk)", pack: "nl-sv-no-da-is-af"),
        .init(code: "or", name: "Odia", pack: "gu-bn-pa-si-or-as"),
        .init(code: "fa", name: "Persian", pack: "fa"),
        .init(code: "pl", name: "Polish", pack: "pl-cs-sk"),
        .init(code: "pt", name: "Portuguese", pack: "en-es-it-pt"),
        .init(code: "pa", name: "Punjabi", pack: "gu-bn-pa-si-or-as"),
        .init(code: "ro", name: "Romanian", pack: "ro-sq"),
        .init(code: "ru", name: "Russian", pack: "en-ru-uk"),
        .init(code: "sr", name: "Serbian (Cyrillic)", pack: "bg-sr-hr-bs-sl-mk"),
        .init(code: "sr_latn", name: "Serbian (Latin)", pack: "bg-sr-hr-bs-sl-mk"),
        .init(code: "si", name: "Sinhala", pack: "gu-bn-pa-si-or-as"),
        .init(code: "sk", name: "Slovak", pack: "pl-cs-sk"),
        .init(code: "sl", name: "Slovenian", pack: "bg-sr-hr-bs-sl-mk"),
        .init(code: "es", name: "Spanish", pack: "en-es-it-pt"),
        .init(code: "sv", name: "Swedish", pack: "nl-sv-no-da-is-af"),
        .init(code: "tg", name: "Tajik", pack: "tg"),
        .init(code: "ta", name: "Tamil", pack: "ta-te-kn-ml"),
        .init(code: "tt", name: "Tatar", pack: "tt-ba"),
        .init(code: "te", name: "Telugu", pack: "ta-te-kn-ml"),
        .init(code: "th", name: "Thai", pack: "th-lo"),
        .init(code: "tr", name: "Turkish", pack: "tr-az"),
        .init(code: "tk", name: "Turkmen", pack: "tk"),
        .init(code: "uk", name: "Ukrainian", pack: "en-ru-uk"),
        .init(code: "ur", name: "Urdu", pack: "hi-mr-ur"),
        .init(code: "uz-Cyrl", name: "Uzbek (Cyrillic)", pack: "uz"),
        .init(code: "uz-Latn", name: "Uzbek (Latin)", pack: "uz"),
        .init(code: "vi", name: "Vietnamese", pack: "vi"),
    ]
}

/// Published TinyASR files, pinned to one Hugging Face revision.
enum TinyASRFiles {
    struct Digest: Hashable, Sendable {
        let bytes: Int64
        let sha256: String
    }

    private static let repository = "TelegramMessenger/TinyASR"
    private static let revision = "0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239"

    /// Silero VAD, which finds the speech in a recording.
    static let voiceActivity = remoteFile(
        "silero_vad.onnx",
        digest: .init(bytes: 1_936_861, sha256: "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13")
    )

    static func pack(_ name: String) -> RemoteModelFile? {
        packs[name].map { remoteFile("\(name).tzf", digest: $0) }
    }

    private static func remoteFile(_ name: String, digest: Digest) -> RemoteModelFile {
        .huggingFace(
            repository,
            revision: revision,
            source: "models/\(name).gz",
            // The digest names the version, so an updated pack never
            // mistakes an older download for itself.
            path: "\(digest.sha256.prefix(8))-\(name)",
            bytes: digest.bytes,
            sha256: digest.sha256
        )
    }

    static let packs: [String: Digest] = [
        "am": .init(bytes: 36_730_123, sha256: "51a75b6df8bdc1b1d220015c5a9849499dfe63b8e1c59b7e9d4fa5777f6bb827"),
        "ar": .init(bytes: 31_288_180, sha256: "ab77dcb6a17fd2b4b0d0ecf1534f6b1147ab28dbabcd6e5a4c4340bdd5eeb4e3"),
        "be": .init(bytes: 36_771_925, sha256: "550c75a2e67f7d9a8f9a294a30d174ea3d4e6823035ce7905581f034c406f744"),
        "bg-sr-hr-bs-sl-mk": .init(bytes: 36_792_910, sha256: "5a0818f88129b4ca15a6e5684901329a056661d9b8b8025d69ac8bb242d9d189"),
        "bn": .init(bytes: 35_834_382, sha256: "acf676cdf33b97072f83224a5af7af105f1a4d86d7e448b6a4afc5d387cba791"),
        "el": .init(bytes: 35_845_004, sha256: "d3f8672c1908d2bcc34c92ee33b32ea89deea0c0e94559b923d5b4a7f3cc2361"),
        "en-es-it-pt": .init(bytes: 32_201_841, sha256: "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20"),
        "en-km": .init(bytes: 30_127_841, sha256: "3c967ecf85208ef859f8610084df306b844f01a82f072aeda1413f960774d590"),
        "en-ru-uk": .init(bytes: 33_400_935, sha256: "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53"),
        "fa": .init(bytes: 35_815_690, sha256: "88dce8f9af55e337f325834222808017fe5764a35e5a8ac52375b4779808e71f"),
        "fr-de": .init(bytes: 32_274_593, sha256: "bad824503ae2250abab9004e36e863746e540209e01200a2294314e185a6b226"),
        "gu-bn-pa-si-or-as": .init(bytes: 38_290_793, sha256: "5199fb8981ed019731d7baa1b078043607814b9c10ee76f0ef741a4583d9c83d"),
        "he": .init(bytes: 37_799_563, sha256: "dcda824d137c690816796803af6dfccaab82beb3a1d9387e446803b12aa2d365"),
        "hi-mr-ur": .init(bytes: 31_845_582, sha256: "e3e961db0dfb0fc7508b70015280a1e7aae97d5a458840ca08b7d475e59a94ed"),
        "hu-fi-et": .init(bytes: 37_774_766, sha256: "1a9748a89206e1dd0d34111d36e9c26e6ce81118da9258287601adcaaebca353"),
        "id-ms": .init(bytes: 31_307_736, sha256: "5f4dc3a9a59b4ffbac3dfcef3cbd487c1859cb3967f38c1400e7a85230ae7eac"),
        "ja": .init(bytes: 38_764_152, sha256: "a45ae9ceefd835f445129186d305162ee40a2c7603b2c8bd762e4a51cbb303d7"),
        "ka-hy": .init(bytes: 36_813_389, sha256: "28977ea8f4dae34968e1bc8f717dc8c34773fdbad97e5991c4fa369e22e5d73b"),
        "kk-ky": .init(bytes: 37_766_858, sha256: "9af0bc3bb49824d7c5e02a9f81118b19d5d8984af75479a8ab18e8e0ccc7bd12"),
        "ko": .init(bytes: 37_771_646, sha256: "90628502ceb88b0d06f7d47a0d01f2a2c5be7ff5df940050c8a58837396a24f0"),
        "ku": .init(bytes: 36_787_158, sha256: "142e1985f19571e75761fecd7d40d27d67f6c21090e4245cdebbb28205b08ae8"),
        "lt-lv": .init(bytes: 36_807_639, sha256: "908d833e27a77289c20ff114b9567e45836d33eb7b79af037df649906b7d6991"),
        "mn": .init(bytes: 36_715_471, sha256: "4ad0c074a4996f2e7de27a96504b5967fb53dc218b1c701c7c7b34d87f50f295"),
        "my": .init(bytes: 35_838_550, sha256: "d0deec7b8c745e5f66424c3b98e745d300b0c5f881372a040216dfcbdffda7ce"),
        "nl-sv-no-da-is-af": .init(bytes: 38_278_216, sha256: "f3953e13b986071c11fc333ae6d9ca973fc0a67e9364fb5203e4ac7082e8d234"),
        "pl-cs-sk": .init(bytes: 31_813_763, sha256: "66ecf9a7b787e9dc77e8b1eb56357e38f309101ea8c531825b34961f8da891fd"),
        "ro-sq": .init(bytes: 36_809_390, sha256: "3ded1e7a2330cf38ebabbf1521d90f91ab6f3c32fbf01be009910fc190546d91"),
        "ta-te-kn-ml": .init(bytes: 38_749_394, sha256: "650a602c38c3472f0edc7aed79419fa059dc1b8887dc2e49e2333503add04853"),
        "tg": .init(bytes: 36_742_394, sha256: "362f72d70df36b7c7dfeb78b440165d2c3035468dcb39eed0997aa371ebe2f69"),
        "th-lo": .init(bytes: 36_804_870, sha256: "0293cfe94a3a344c308365e348570427d6436f7bcc737da961d69eedc4c2b7d8"),
        "tk": .init(bytes: 36_778_359, sha256: "17c8a03f92f6a80f3d20536fea81b685b8fe801f7b2226c767cf0f27fb27c967"),
        "tr-az": .init(bytes: 31_313_496, sha256: "8c24de3262e4615cb0734a32be7ebf9e48eaddf60d9a9bfd4f95d16bb0691a78"),
        "tt-ba": .init(bytes: 37_754_681, sha256: "3417ec872ce7cd9fff0935534a01d788d05b66d5c3e1b6c84f2b46d020442052"),
        "uz": .init(bytes: 34_192_838, sha256: "28593eb4d94907077162a508c3953913e25ee1ae7e1c49888812e86e4a955546"),
        "vi": .init(bytes: 36_794_068, sha256: "57435cb0ccc03aabd571b15fe550dcb5474f7abc75d4e7f541aaa7d5cf6d25fe"),
        "yue": .init(bytes: 39_728_127, sha256: "8e7cce5aed5c546930259bb7f0eb5073b72194c2a403775b5b30e00c32fec29e"),
        "zh": .init(bytes: 37_248_428, sha256: "533cd1ccf30fc6f4e0308dfa81f80f0323bacc51a927c1850a24e7a8e176bb59"),
    ]
}
