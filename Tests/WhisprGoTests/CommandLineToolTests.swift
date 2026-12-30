import XCTest
@testable import WhisprGo

final class CommandLineToolTests: XCTestCase {
    // MARK: Routing

    func testOnlyKnownSubcommandsStartTheCommandLineTool() {
        XCTAssertTrue(CommandLineTool.handles(["transcribe", "a.mp3"]))
        XCTAssertTrue(CommandLineTool.handles(["--help"]))
        XCTAssertFalse(CommandLineTool.handles([]))
        // Launch Services and Xcode pass arguments like these to the app.
        XCTAssertFalse(CommandLineTool.handles(["-psn_0_12345"]))
        XCTAssertFalse(CommandLineTool.handles(["-NSDocumentRevisionsDebugMode", "YES"]))
    }

    // MARK: Arguments

    func testTranscribeParsesEveryOption() throws {
        let request = try CommandLineArguments.parse([
            "transcribe", "-m", "chatgpt", "--model=local.phonon.2.5.en", "-p", "Paperize",
            "-o", "out", "-t", "--download", "--chunk", "90", "-j", "6", "-f", "-q", "a.mp4", "--", "-odd.mp3",
        ])
        var expected = TranscribeOptions()
        expected.inputs = ["a.mp4", "-odd.mp3"]
        expected.mode = .chatGPT
        expected.modelID = "local.phonon.2.5.en"
        expected.profileName = "Paperize"
        expected.outputDirectory = "out"
        expected.timestamps = true
        expected.downloadsModel = true
        expected.chunkSeconds = 90
        expected.jobs = 6
        expected.overwrite = true
        expected.quiet = true
        XCTAssertEqual(request, .transcribe(expected))
    }

    func testEngineShortcutsSelectProWithThatEngine() throws {
        guard case let .transcribe(gemini) = try CommandLineArguments.parse(["transcribe", "--mode", "gemini", "x"]) else {
            return XCTFail("expected transcribe")
        }
        XCTAssertEqual(gemini.mode, .pro)
        XCTAssertEqual(gemini.proEngine, .geminiTranscribe)

        guard case let .transcribe(defaults) = try CommandLineArguments.parse(["transcribe", "x"]) else {
            return XCTFail("expected transcribe")
        }
        XCTAssertNil(defaults.mode, "no --mode follows the app's current mode")
        XCTAssertNil(defaults.proEngine)
    }

    func testInvalidArgumentsAreRejected() {
        for arguments in [
            ["transcribe"],
            ["transcribe", "--mode", "loud", "x"],
            ["transcribe", "--model", "not-a-model", "x"],
            ["transcribe", "--chunk", "5", "x"],
            ["transcribe", "--jobs", "0", "x"],
            ["transcribe", "--bogus", "x"],
            ["transcribe", "x", "-o"],
            ["modes", "extra"],
        ] {
            XCTAssertThrowsError(try CommandLineArguments.parse(arguments), "\(arguments)")
        }
    }

    // MARK: Sections

    func testShortAudioIsOneSection() {
        let samples = [Float](repeating: 0.1, count: 16_000 * 30)
        XCTAssertEqual(SectionSplitter.ranges(for: samples, targetSeconds: 120), [0..<samples.count])
    }

    func testSectionsCoverTheRecordingAndCutAtPauses() {
        // 5 minutes of tone with a 300 ms pause every 7 seconds.
        let rate = 16_000
        var samples = [Float](repeating: 0, count: rate * 300)
        for index in samples.indices {
            let second = Double(index) / Double(rate)
            let inPause = second.truncatingRemainder(dividingBy: 7) >= 6.7
            samples[index] = inPause ? 0 : Float(sin(second * 2 * .pi * 220) * 0.3)
        }

        let ranges = SectionSplitter.ranges(for: samples, targetSeconds: 60)
        XCTAssertEqual(ranges.first?.lowerBound, 0)
        XCTAssertEqual(ranges.last?.upperBound, samples.count)
        for (previous, next) in zip(ranges, ranges.dropFirst()) {
            XCTAssertEqual(previous.upperBound, next.lowerBound, "sections must be contiguous")
        }
        for range in ranges.dropLast() {
            let seconds = Double(range.count) / Double(rate)
            XCTAssertGreaterThanOrEqual(seconds, 45)
            XCTAssertLessThanOrEqual(seconds, 60)
            // Every cut lands inside a pause.
            let cutSecond = Double(range.upperBound) / Double(rate)
            XCTAssertGreaterThanOrEqual(cutSecond.truncatingRemainder(dividingBy: 7), 6.7)
        }
    }

    func testSilenceIsDetected() {
        XCTAssertTrue(SectionSplitter.isSilent([Float](repeating: 0.0005, count: 16_000)[...]))
        var speech = [Float](repeating: 0, count: 16_000)
        speech[8_000..<8_640] = ArraySlice(repeating: 0.2, count: 640)
        XCTAssertFalse(SectionSplitter.isSilent(speech[...]))
    }

    func testTimestampFormatting() {
        XCTAssertEqual(formatTimestamp(0), "00:00:00")
        XCTAssertEqual(formatTimestamp(3_725.9), "01:02:05")
    }
}
