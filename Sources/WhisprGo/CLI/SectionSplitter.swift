import Foundation

/// Splits a long recording into sections of about `targetSeconds`, cutting at
/// the quietest 100 ms near each boundary so words are not split in half.
enum SectionSplitter {
    static let frameLength = 320 // 20 ms at 16 kHz
    /// Frames averaged when looking for a pause (100 ms).
    static let pauseFrames = 5

    static func ranges(
        for samples: [Float],
        targetSeconds: Double,
        sampleRate: Int = WAVEncoder.sampleRate
    ) -> [Range<Int>] {
        let count = samples.count
        guard count > 0 else { return [] }
        let target = max(frameLength * pauseFrames * 2, Int(targetSeconds * Double(sampleRate)))
        // Look back up to a quarter of the section (at most 20 s) for a pause.
        let searchWindow = min(target / 4, 20 * sampleRate)
        // A short tail is folded into the previous section.
        let tailAllowance = target / 4

        var result: [Range<Int>] = []
        var start = 0
        while start < count {
            if count - start <= target + tailAllowance {
                result.append(start..<count)
                break
            }
            let idealEnd = start + target
            let cut = quietestPoint(
                in: samples,
                from: idealEnd - searchWindow,
                to: idealEnd
            )
            result.append(start..<cut)
            start = cut
        }
        return result
    }

    /// The centre of the quietest `pauseFrames` run within `from..<to`.
    static func quietestPoint(in samples: [Float], from: Int, to: Int) -> Int {
        let frameCount = (to - from) / frameLength
        guard frameCount > pauseFrames else { return to }

        var energies = [Float](repeating: 0, count: frameCount)
        samples.withUnsafeBufferPointer { buffer in
            for frame in 0..<frameCount {
                let base = from + frame * frameLength
                var sum: Float = 0
                for index in base..<(base + frameLength) {
                    sum += buffer[index] * buffer[index]
                }
                energies[frame] = sum
            }
        }

        var window = energies[0..<pauseFrames].reduce(0, +)
        var best = window
        var bestStart = 0
        for frame in pauseFrames..<frameCount {
            window += energies[frame] - energies[frame - pauseFrames]
            // Prefer later pauses on ties so sections stay close to the target.
            if window <= best {
                best = window
                bestStart = frame - pauseFrames + 1
            }
        }
        return from + (bestStart * frameLength) + (pauseFrames * frameLength) / 2
    }

    /// True when no 20 ms frame rises above room noise, so there is nothing
    /// to send. Silent sections would only invite hallucinated text.
    static func isSilent(_ samples: ArraySlice<Float>, threshold: Float = 0.004) -> Bool {
        var index = samples.startIndex
        let limit = threshold * threshold * Float(frameLength)
        while index + frameLength <= samples.endIndex {
            var sum: Float = 0
            for sample in samples[index..<(index + frameLength)] {
                sum += sample * sample
            }
            if sum > limit { return false }
            index += frameLength
        }
        return true
    }
}
