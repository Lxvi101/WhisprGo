import XCTest
@testable import WhisprGo

final class ModelDownloadTests: XCTestCase {
    private var root: URL!

    override func setUpWithError() throws {
        root = FileManager.default.temporaryDirectory
            .appendingPathComponent("model-download-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    }

    override func tearDown() {
        try? FileManager.default.removeItem(at: root)
    }

    // MARK: Nothing downloads on its own

    func testPreparingAMissingModelThrowsInsteadOfDownloading() async throws {
        let missing = ModelCatalog.local.filter { !ModelCache.isDownloaded($0.id) }
        try XCTSkipIf(missing.isEmpty, "Every model is downloaded on this Mac.")
        for model in missing {
            do {
                try await TranscriptionRuntime().prepare(model: model)
                XCTFail("\(model.name) must not load")
            } catch let TranscriptionError.modelNotDownloaded(name) {
                XCTAssertEqual(name, model.name)
            }
            XCTAssertFalse(ModelCache.isDownloaded(model.id))
        }
    }

    // MARK: File sets

    func testFileSetVerifiesAndKeepsIntactFiles() async throws {
        let source = root.appendingPathComponent("source.bin")
        try Data("hello".utf8).write(to: source)
        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        let file = RemoteModelFile(url: source, path: "nested/hello.bin", bytes: 5, sha256: digest)
        let target = root.appendingPathComponent("target")

        try await ModelFileSet.download([file], into: target) { _ in }
        let installed = target.appendingPathComponent("nested/hello.bin")
        XCTAssertEqual(try Data(contentsOf: installed), Data("hello".utf8))

        // With the source gone, only the kept copy can satisfy a second run.
        try FileManager.default.removeItem(at: source)
        try await ModelFileSet.download([file], into: target) { _ in }

        // A damaged copy is fetched again, which now fails.
        try Data("jello".utf8).write(to: installed)
        do {
            try await ModelFileSet.download([file], into: target) { _ in }
            XCTFail("a damaged file must not be kept")
        } catch {}
    }

    func testFileSetRejectsWrongDigest() async throws {
        let source = root.appendingPathComponent("source.bin")
        try Data("jello".utf8).write(to: source)
        let file = RemoteModelFile(url: source, path: "a.bin", bytes: 5, sha256: String(repeating: "0", count: 64))
        do {
            try await ModelFileSet.download([file], into: root) { _ in }
            XCTFail("expected a checksum error")
        } catch {
            XCTAssertEqual(error as? ModelDownloadError, .checksum("a.bin"))
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: root.appendingPathComponent("a.bin").path))
    }

    func testGzip() throws {
        // printf 'TinyASR TinyASR TinyASR' | gzip -n, and with a stored name.
        let plain = try XCTUnwrap(Data(base64Encoded: Self.gzip))
        XCTAssertEqual(Gzip.decompress(plain), Data("TinyASR TinyASR TinyASR".utf8))
        let named = try XCTUnwrap(Data(base64Encoded: Self.namedGzip))
        XCTAssertEqual(Gzip.decompress(named), Data("TinyASR TinyASR TinyASR".utf8))
        XCTAssertNil(Gzip.decompress(plain.dropLast(3)))
        XCTAssertNil(Gzip.decompress(Data("not gzip, but long enough".utf8)))
    }

    // MARK: Catalogs

    func testTinyASRLanguagesHavePinnedPacks() throws {
        XCTAssertEqual(Set(TinyASRLanguage.all.map(\.code)).count, TinyASRLanguage.all.count)
        for language in TinyASRLanguage.all {
            let files = try TinyASRInstaller.files(for: language)
            XCTAssertEqual(files.count, 2)
            for file in files { XCTAssertEqual(file.sha256.count, 64) }
        }
    }

    func testTinyASRFollowsTheMacsLanguage() {
        func code(_ identifiers: String...) -> String { TinyASRLanguage.preferred(from: identifiers).code }
        XCTAssertEqual(code("de-DE", "en-US"), "de")
        XCTAssertEqual(code("zh-Hant-TW"), "zh-Hant")
        XCTAssertEqual(code("zh-Hans-CN"), "zh-Hans")
        XCTAssertEqual(code("nb-NO"), "no-Bokmål")
        XCTAssertEqual(code("sr-Latn-RS"), "sr_latn")
        XCTAssertEqual(code("tlh", "fr-CA"), "fr")
        XCTAssertEqual(code(), "en")
    }

    func testTinyASRInstalledOnlyWithBothFiles() throws {
        let german = try XCTUnwrap(TinyASRLanguage.language(code: "de"))
        let french = try XCTUnwrap(TinyASRLanguage.language(code: "fr"))
        let english = try XCTUnwrap(TinyASRLanguage.language(code: "en"))
        let files = try TinyASRInstaller.files(for: german)
        try Data().write(to: root.appendingPathComponent(files[0].path))
        XCTAssertNil(TinyASRInstaller.installedFiles(for: german, in: root))
        try Data().write(to: root.appendingPathComponent(files[1].path))
        XCTAssertNotNil(TinyASRInstaller.installedFiles(for: german, in: root))
        XCTAssertNotNil(TinyASRInstaller.installedFiles(for: french, in: root), "French shares the pack")
        XCTAssertNil(TinyASRInstaller.installedFiles(for: english, in: root))
    }

    func testCohereListsACompleteModel() {
        let variant = CohereVariant.nano
        let folders = Set(variant.files.map { $0.path.split(separator: "/")[0] })
        XCTAssertEqual(folders.count, 4, "encoder, decoder, cross-attention and vocabulary")
        XCTAssertEqual(variant.files.filter { $0.path.hasSuffix("weights/weight.bin") }.count, 3)
        let megabytes = Int((Double(variant.files.reduce(0) { $0 + $1.bytes }) / 1_000_000).rounded())
        XCTAssertEqual(ModelCatalog.model(id: "local.cohere.transcribe.2.nano").downloadMegabytes, megabytes)
    }

    private static let gzip = "H4sIAAAAAAAAAwvJzKt0DA5SCEGlAaaxYFYXAAAA"
    private static let namedGzip = "H4sICDXGNGsAA3RpbnkudHh0AAvJzKt0DA5SCEGlAaaxYFYXAAAA"

    // MARK: Real models

    /// Installs and runs the real models. Set `MODEL_TEST_IDS` to a comma
    /// separated list of model IDs and `MODEL_TEST_AUDIO` to a folder with
    /// `<name>.wav` (16 kHz mono) next to `<name>.txt`. Set
    /// `MODEL_TEST_ROOT` to keep downloads between runs.
    func testRealModelsTranscribeSpeech() async throws {
        let environment = ProcessInfo.processInfo.environment
        guard let ids = environment["MODEL_TEST_IDS"], let audio = environment["MODEL_TEST_AUDIO"] else {
            throw XCTSkip("Set MODEL_TEST_IDS and MODEL_TEST_AUDIO to run real models.")
        }
        let folder = environment["MODEL_TEST_ROOT"].map { URL(fileURLWithPath: $0) } ?? root!
        let names = try FileManager.default.contentsOfDirectory(atPath: audio).filter { $0.hasSuffix(".wav") }.sorted()

        for id in ids.split(separator: ",").map(String.init) {
            var transcribers: [String: ([Float]) async throws -> String] = [:]
            func seconds(_ start: Date) -> String { String(format: "%.2f s", Date().timeIntervalSince(start)) }
            var started = Date()
            switch ModelCatalog.model(id: id).backend {
            case let .localCohere(variant, _):
                let directory = try await CohereInstaller.install(variant, into: folder.appendingPathComponent(id)) { _ in }
                print("[\(id)] install: \(seconds(started))")
                started = Date()
                let transcriber = try await CohereTranscriber(directory: directory, variant: variant)
                try await transcriber.warmUp()
                transcribers["de"] = { try await transcriber.transcribe($0) }
                transcribers["en"] = transcribers["de"]
            case .localTinyASR:
                for code in ["de", "en"] {
                    let language = try XCTUnwrap(TinyASRLanguage.language(code: code))
                    let directory = folder.appendingPathComponent(id)
                    try await TinyASRInstaller.install(language, into: directory) { _ in }
                    let files = try XCTUnwrap(TinyASRInstaller.installedFiles(for: language, in: directory))
                    let transcriber = try TinyASRTranscriber(files: files, language: language)
                    transcribers[code] = { try transcriber.transcribe($0) }
                }
            default:
                XCTFail("no real-model test for \(id)")
            }
            print("[\(id)] load + warm-up: \(seconds(started))")

            for name in names {
                let url = URL(fileURLWithPath: audio).appendingPathComponent(name)
                let expected = try String(contentsOf: url.deletingPathExtension().appendingPathExtension("txt"), encoding: .utf8)
                let samples = try await MediaAudioDecoder.decode(url)
                let transcribe = try XCTUnwrap(transcribers[String(name.prefix(2))])
                started = Date()
                let text = try await transcribe(samples)
                print("[\(id)] \(name) \(String(format: "%.1f", Double(samples.count) / 16_000)) s audio in \(seconds(started)): \(text)")
                let wanted = Self.words(expected)
                let found = Set(Self.words(text))
                let hits = wanted.filter(found.contains).count
                XCTAssertGreaterThanOrEqual(Double(hits) / Double(wanted.count), 0.8, "\(id) \(name): \(text)")
            }
        }
    }

    private static func words(_ text: String) -> [String] {
        text.lowercased().components(separatedBy: CharacterSet.alphanumerics.inverted).filter { !$0.isEmpty }
    }
}
