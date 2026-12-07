import AVFoundation
import CoreMedia
import Foundation

/// Decodes the first audio track of any media file to 16 kHz mono Float32,
/// the format every WhisprGo transcription path takes. AVFoundation covers
/// MP4, MOV, M4A, MP3, WAV, AIFF, and CAF; anything else (AVI, MKV, WebM,
/// FLAC in some containers) goes through ffmpeg when it is installed.
enum MediaAudioDecoder {
    static let sampleRate = WAVEncoder.sampleRate

    static let mediaExtensions: Set<String> = [
        "mp3", "m4a", "m4b", "aac", "wav", "aif", "aiff", "caf", "flac", "ogg", "oga",
        "opus", "wma", "amr", "mp4", "m4v", "mov", "avi", "mkv", "webm", "wmv", "flv",
        "mpg", "mpeg", "3gp", "ts", "mts",
    ]

    enum DecodeError: LocalizedError {
        case noAudio
        case unreadable(String)

        var errorDescription: String? {
            switch self {
            case .noAudio:
                return "The file has no audio."
            case let .unreadable(reason):
                return reason
            }
        }
    }

    static func decode(_ url: URL) async throws -> [Float] {
        do {
            return try await decodeWithAVFoundation(url)
        } catch DecodeError.noAudio where !isLikelyUnsupportedByAVFoundation(url) {
            throw DecodeError.noAudio
        } catch {
            guard let ffmpeg = locateFFmpeg() else {
                throw DecodeError.unreadable(
                    "macOS cannot read this file (\(error.localizedDescription)). Install ffmpeg (brew install ffmpeg) to transcribe it."
                )
            }
            return try decodeWithFFmpeg(url, ffmpeg: ffmpeg)
        }
    }

    private static func isLikelyUnsupportedByAVFoundation(_ url: URL) -> Bool {
        ["avi", "mkv", "webm", "wmv", "flv", "ogg", "oga", "opus", "wma", "mpg", "mpeg", "ts", "mts"]
            .contains(url.pathExtension.lowercased())
    }

    private static func decodeWithAVFoundation(_ url: URL) async throws -> [Float] {
        let asset = AVURLAsset(url: url)
        let tracks = try await asset.loadTracks(withMediaType: .audio)
        guard let track = tracks.first else { throw DecodeError.noAudio }

        let reader = try AVAssetReader(asset: asset)
        let output = AVAssetReaderTrackOutput(track: track, outputSettings: [
            AVFormatIDKey: kAudioFormatLinearPCM,
            AVLinearPCMBitDepthKey: 32,
            AVLinearPCMIsFloatKey: true,
            AVLinearPCMIsBigEndianKey: false,
            AVLinearPCMIsNonInterleaved: false,
            AVSampleRateKey: Double(sampleRate),
            AVNumberOfChannelsKey: 1,
        ])
        output.alwaysCopiesSampleData = false
        guard reader.canAdd(output) else {
            throw DecodeError.unreadable("The audio track cannot be decoded.")
        }
        reader.add(output)
        guard reader.startReading() else {
            throw reader.error ?? DecodeError.unreadable("The audio track cannot be decoded.")
        }

        var samples: [Float] = []
        if let duration = try? await asset.load(.duration), duration.seconds.isFinite, duration.seconds > 0 {
            samples.reserveCapacity(Int(duration.seconds * Double(sampleRate)) + sampleRate)
        }

        while let buffer = output.copyNextSampleBuffer() {
            guard let block = CMSampleBufferGetDataBuffer(buffer) else { continue }
            let count = CMBlockBufferGetDataLength(block) / MemoryLayout<Float>.size
            guard count > 0 else { continue }
            let start = samples.count
            samples.append(contentsOf: repeatElement(0, count: count))
            let status = samples.withUnsafeMutableBufferPointer { destination in
                CMBlockBufferCopyDataBytes(
                    block,
                    atOffset: 0,
                    dataLength: count * MemoryLayout<Float>.size,
                    destination: destination.baseAddress! + start
                )
            }
            guard status == kCMBlockBufferNoErr else {
                reader.cancelReading()
                throw DecodeError.unreadable("Decoding failed (CoreMedia error \(status)).")
            }
        }

        if reader.status == .failed {
            throw reader.error ?? DecodeError.unreadable("Decoding failed.")
        }
        guard !samples.isEmpty else { throw DecodeError.noAudio }
        return samples
    }

    private static func decodeWithFFmpeg(_ url: URL, ffmpeg: URL) throws -> [Float] {
        let process = Process()
        process.executableURL = ffmpeg
        process.arguments = [
            "-nostdin", "-hide_banner", "-loglevel", "error",
            "-i", url.path,
            "-vn", "-ac", "1", "-ar", String(sampleRate),
            "-f", "f32le", "pipe:1",
        ]
        let stdout = Pipe()
        let stderr = Pipe()
        process.standardOutput = stdout
        process.standardError = stderr
        process.standardInput = FileHandle.nullDevice
        try process.run()

        // Drain stderr concurrently so a chatty ffmpeg cannot block on a full pipe.
        let errorOutput = ErrorOutputBox()
        let drained = DispatchGroup()
        drained.enter()
        DispatchQueue.global(qos: .utility).async {
            errorOutput.data = stderr.fileHandleForReading.readDataToEndOfFile()
            drained.leave()
        }

        let data = stdout.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        drained.wait()

        guard process.terminationStatus == 0 else {
            let message = String(data: errorOutput.data ?? Data(), encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            throw DecodeError.unreadable(
                "ffmpeg could not decode the file\(message.map { ": \($0)" } ?? ".")"
            )
        }
        let count = data.count / MemoryLayout<Float>.size
        guard count > 0 else { throw DecodeError.noAudio }
        return data.withUnsafeBytes { raw in
            Array(raw.bindMemory(to: Float.self).prefix(count))
        }
    }

    static func locateFFmpeg() -> URL? {
        let pathDirectories = (ProcessInfo.processInfo.environment["PATH"] ?? "")
            .split(separator: ":")
            .map(String.init)
        let candidates = pathDirectories + ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"]
        for directory in candidates {
            let url = URL(fileURLWithPath: directory).appendingPathComponent("ffmpeg")
            if FileManager.default.isExecutableFile(atPath: url.path) { return url }
        }
        return nil
    }
}

private final class ErrorOutputBox: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: Data?

    var data: Data? {
        get { lock.lock(); defer { lock.unlock() }; return stored }
        set { lock.lock(); stored = newValue; lock.unlock() }
    }
}
