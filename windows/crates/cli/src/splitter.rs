//! Splits a long recording into sections of about `target_seconds`, cutting
//! at the quietest 100 ms near each boundary so words are not split in half.

use std::ops::Range;

const SAMPLE_RATE: usize = whisprgo_audio::SAMPLE_RATE as usize;
/// 20 ms at 16 kHz.
const FRAME_LENGTH: usize = 320;
/// Frames averaged when looking for a pause (100 ms).
const PAUSE_FRAMES: usize = 5;

pub fn ranges(samples: &[f32], target_seconds: f64) -> Vec<Range<usize>> {
    let count = samples.len();
    if count == 0 {
        return Vec::new();
    }
    let target =
        (FRAME_LENGTH * PAUSE_FRAMES * 2).max((target_seconds * SAMPLE_RATE as f64) as usize);
    // Look back up to a quarter of the section (at most 20 s) for a pause.
    let search_window = (target / 4).min(20 * SAMPLE_RATE);
    // A short tail is folded into the previous section.
    let tail_allowance = target / 4;

    let mut result = Vec::new();
    let mut start = 0;
    while start < count {
        if count - start <= target + tail_allowance {
            result.push(start..count);
            break;
        }
        let ideal_end = start + target;
        let cut = quietest_point(samples, ideal_end - search_window, ideal_end);
        result.push(start..cut);
        start = cut;
    }
    result
}

/// The centre of the quietest `PAUSE_FRAMES` run within `from..to`.
pub fn quietest_point(samples: &[f32], from: usize, to: usize) -> usize {
    let frame_count = (to - from) / FRAME_LENGTH;
    if frame_count <= PAUSE_FRAMES {
        return to;
    }
    let energies: Vec<f32> = (0..frame_count)
        .map(|frame| {
            let base = from + frame * FRAME_LENGTH;
            samples[base..base + FRAME_LENGTH]
                .iter()
                .map(|s| s * s)
                .sum()
        })
        .collect();

    let mut window: f32 = energies[..PAUSE_FRAMES].iter().sum();
    let mut best = window;
    let mut best_start = 0;
    for frame in PAUSE_FRAMES..frame_count {
        window += energies[frame] - energies[frame - PAUSE_FRAMES];
        // Prefer later pauses on ties so sections stay close to the target.
        if window <= best {
            best = window;
            best_start = frame - PAUSE_FRAMES + 1;
        }
    }
    from + best_start * FRAME_LENGTH + (PAUSE_FRAMES * FRAME_LENGTH) / 2
}

/// True when no 20 ms frame rises above room noise, so there is nothing to
/// send. Silent sections would only invite hallucinated text.
pub fn is_silent(samples: &[f32]) -> bool {
    const THRESHOLD: f32 = 0.004;
    let limit = THRESHOLD * THRESHOLD * FRAME_LENGTH as f32;
    samples
        .chunks_exact(FRAME_LENGTH)
        .all(|frame| frame.iter().map(|s| s * s).sum::<f32>() <= limit)
}

pub fn format_timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        total % 3600 / 60,
        total % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_audio_is_one_section() {
        let samples = vec![0.1; SAMPLE_RATE * 10];
        assert_eq!(ranges(&samples, 120.0), vec![0..samples.len()]);
    }

    #[test]
    fn cuts_at_the_quiet_point() {
        // 300 s of tone with a pause around 110 s.
        let mut samples = vec![0.2f32; SAMPLE_RATE * 300];
        let pause = SAMPLE_RATE * 110;
        samples[pause..pause + SAMPLE_RATE / 2].fill(0.0);
        let sections = ranges(&samples, 120.0);
        assert!(sections.len() >= 2);
        let cut = sections[0].end;
        assert!(cut > pause && cut < pause + SAMPLE_RATE / 2, "cut at {cut}");
        assert_eq!(sections.last().unwrap().end, samples.len());
        for pair in sections.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
    }

    #[test]
    fn silence_detection() {
        assert!(is_silent(&vec![0.001; 3200]));
        assert!(!is_silent(&vec![0.1; 3200]));
        assert_eq!(format_timestamp(3725.9), "01:02:05");
    }
}
