//! Long-audio window planning and silence handling.
//!
//! Short recordings are decoded in one pass. Longer ones are cut into windows
//! that end in the longest pause inside a band around the model's preferred
//! length (the Mac's `PhononWindowPlanner` rule), falling back to the quietest
//! 100 ms in that band (`SectionSplitter`) when nothing falls below the gate.

use std::ops::Range;

pub(crate) const SAMPLE_RATE: usize = 16_000;

/// 20 ms analysis frames for silence and quietest-point detection.
const FRAME: usize = 320;
/// Frames averaged when looking for the quietest point (100 ms).
const PAUSE_FRAMES: usize = 5;
/// 50 ms blocks for pause detection.
const BLOCK: usize = 800;
/// Room-noise level (RMS) under which audio counts as silent.
pub(crate) const NOISE_FLOOR: f32 = 0.004;
/// A block is part of a pause when its RMS is below this share of the peak.
const GATE_RATIO: f32 = 0.18;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowPolicy {
    /// Recordings up to this length are decoded in one pass.
    pub single_shot_seconds: f64,
    /// Cuts fall inside `band_start..=band_end` seconds after the window start.
    pub band_start_seconds: f64,
    pub band_end_seconds: f64,
    /// Among equally long pauses, the one closest to this length wins.
    pub target_seconds: f64,
    /// The final window is never shorter than this.
    pub min_tail_seconds: f64,
}

impl WindowPolicy {
    fn samples(seconds: f64) -> usize {
        (seconds * SAMPLE_RATE as f64) as usize
    }
}

/// Whisper's encoder sees 30 s; stay clear of it so the tail padding fits.
pub(crate) const WHISPER: WindowPolicy = WindowPolicy {
    single_shot_seconds: 28.0,
    band_start_seconds: 18.0,
    band_end_seconds: 28.0,
    target_seconds: 24.0,
    min_tail_seconds: 2.0,
};

/// Parakeet degrades and grows memory on long single passes; its sherpa-onnx
/// export recommends cutting at silences into 15-20 s chunks.
pub(crate) const PARAKEET: WindowPolicy = WindowPolicy {
    single_shot_seconds: 25.0,
    band_start_seconds: 12.0,
    band_end_seconds: 22.0,
    target_seconds: 18.0,
    min_tail_seconds: 2.0,
};

/// Splits `samples` into consecutive, gap-free windows covering all of it.
pub(crate) fn plan(samples: &[f32], policy: &WindowPolicy) -> Vec<Range<usize>> {
    let count = samples.len();
    if count == 0 {
        return Vec::new();
    }
    let single = WindowPolicy::samples(policy.single_shot_seconds);
    if count <= single {
        return vec![0..count];
    }
    let band_start = WindowPolicy::samples(policy.band_start_seconds);
    let band_end = WindowPolicy::samples(policy.band_end_seconds);
    let target = WindowPolicy::samples(policy.target_seconds);
    let min_tail = WindowPolicy::samples(policy.min_tail_seconds);
    debug_assert!(band_start < band_end && band_end <= single);
    debug_assert!(min_tail <= single - band_start);

    let rms = block_rms(samples);
    let mut windows = Vec::new();
    let mut start = 0;
    while count - start > single {
        let low = start + band_start;
        let high = (start + band_end).min(count - min_tail).max(low);
        let ideal = start + target;
        let cut = longest_pause(&rms, start, low, high, ideal)
            .unwrap_or_else(|| quietest_point(samples, low, high));
        let cut = cut.clamp(low, high);
        windows.push(start..cut);
        start = cut;
    }
    windows.push(start..count);
    windows
}

fn block_rms(samples: &[f32]) -> Vec<f32> {
    samples
        .chunks(BLOCK)
        .map(|block| (block.iter().map(|s| s * s).sum::<f32>() / BLOCK as f32).sqrt())
        .collect()
}

/// The middle of the longest run of quiet blocks fully inside `low..high`.
/// Ties go to the run closest to `ideal`, then to the later one.
fn longest_pause(
    rms: &[f32],
    start: usize,
    low: usize,
    high: usize,
    ideal: usize,
) -> Option<usize> {
    let first = low.div_ceil(BLOCK);
    let end = (high / BLOCK).min(rms.len());
    if first >= end {
        return None;
    }
    let peak = rms[start / BLOCK..end]
        .iter()
        .copied()
        .fold(0.0f32, f32::max);
    let gate = NOISE_FLOOR.max(GATE_RATIO * peak);

    let mut best: Option<(usize, i64, usize)> = None;
    let mut index = first;
    while index < end {
        if rms[index] > gate {
            index += 1;
            continue;
        }
        let mut run_end = index;
        while run_end < end && rms[run_end] <= gate {
            run_end += 1;
        }
        let middle = (index + run_end) * BLOCK / 2;
        let candidate = (run_end - index, -(middle.abs_diff(ideal) as i64), middle);
        if best.is_none_or(|current| candidate > current) {
            best = Some(candidate);
        }
        index = run_end;
    }
    best.map(|(_, _, middle)| middle)
}

/// The centre of the quietest 100 ms within `from..to` (`SectionSplitter`).
fn quietest_point(samples: &[f32], from: usize, to: usize) -> usize {
    let to = to.min(samples.len());
    let frame_count = to.saturating_sub(from) / FRAME;
    if frame_count <= PAUSE_FRAMES {
        return to;
    }
    let energies: Vec<f32> = (0..frame_count)
        .map(|frame| {
            let base = from + frame * FRAME;
            samples[base..base + FRAME].iter().map(|s| s * s).sum()
        })
        .collect();
    let mut window: f32 = energies[..PAUSE_FRAMES].iter().sum();
    let mut best = window;
    let mut best_start = 0;
    for frame in PAUSE_FRAMES..frame_count {
        window += energies[frame] - energies[frame - PAUSE_FRAMES];
        // Prefer later pauses on ties so windows stay close to the band end.
        if window <= best {
            best = window;
            best_start = frame - PAUSE_FRAMES + 1;
        }
    }
    from + best_start * FRAME + PAUSE_FRAMES * FRAME / 2
}

/// True when no 20 ms frame rises above room noise. Silent audio would only
/// invite hallucinated text.
pub(crate) fn is_silent(samples: &[f32]) -> bool {
    let limit = NOISE_FLOOR * NOISE_FLOOR * FRAME as f32;
    !samples.chunks(FRAME).any(|frame| {
        frame.iter().map(|s| s * s).sum::<f32>() * (FRAME as f32 / frame.len() as f32) > limit
    })
}

/// Gain that lifts quiet recordings towards a healthy level. Parakeet's
/// frontend handles very quiet input poorly; Whisper is indifferent. Never
/// attenuates and never boosts more than 8x (18 dB) so noise stays noise.
pub(crate) fn normalizing_gain(samples: &[f32]) -> f32 {
    const TARGET_PEAK: f32 = 0.7;
    const MAX_GAIN: f32 = 8.0;
    let peak = samples.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
    if peak <= f32::EPSILON {
        return 1.0;
    }
    (TARGET_PEAK / peak).clamp(1.0, MAX_GAIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: usize = SAMPLE_RATE;

    /// "Speech" (a loud tone) with silent gaps at the given second offsets.
    fn speech_with_pauses(total_seconds: f64, pauses: &[(f64, f64)]) -> Vec<f32> {
        let count = (total_seconds * SR as f64) as usize;
        (0..count)
            .map(|i| {
                let t = i as f64 / SR as f64;
                if pauses.iter().any(|&(a, b)| t >= a && t < b) {
                    0.0005 * ((i * 7919) % 13) as f32 / 13.0
                } else {
                    0.3 * (t * 2.0 * std::f64::consts::PI * 220.0).sin() as f32
                }
            })
            .collect()
    }

    fn assert_covers(windows: &[Range<usize>], count: usize) {
        assert_eq!(windows.first().unwrap().start, 0);
        assert_eq!(windows.last().unwrap().end, count);
        for pair in windows.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
    }

    #[test]
    fn short_audio_is_one_window() {
        let samples = vec![0.1; 10 * SR];
        assert_eq!(plan(&samples, &WHISPER), vec![0..samples.len()]);
        assert_eq!(plan(&samples, &PARAKEET), vec![0..samples.len()]);
        assert!(plan(&[], &WHISPER).is_empty());
    }

    #[test]
    fn whisper_windows_stay_below_thirty_seconds() {
        // Continuous tone: no pause anywhere, so the quietest-point fallback cuts.
        let samples = speech_with_pauses(185.0, &[]);
        let windows = plan(&samples, &WHISPER);
        assert_covers(&windows, samples.len());
        for window in &windows {
            assert!(window.len() <= 28 * SR, "{window:?}");
        }
        for window in &windows[..windows.len() - 1] {
            assert!(window.len() >= 18 * SR, "{window:?}");
        }
        assert!(windows.last().unwrap().len() >= 2 * SR);
    }

    #[test]
    fn cuts_in_the_longest_pause_inside_the_band() {
        // Pauses at 10 s (outside the band), 14 s (short), 20 s (long).
        let samples = speech_with_pauses(40.0, &[(10.0, 11.0), (14.0, 14.2), (20.0, 20.8)]);
        let windows = plan(&samples, &PARAKEET);
        assert_covers(&windows, samples.len());
        let cut = windows[0].end as f64 / SR as f64;
        assert!((20.0..20.8).contains(&cut), "cut at {cut}");
    }

    #[test]
    fn equal_pauses_prefer_the_target() {
        let samples = speech_with_pauses(40.0, &[(13.0, 13.5), (17.8, 18.3), (21.0, 21.5)]);
        let windows = plan(&samples, &PARAKEET);
        let cut = windows[0].end as f64 / SR as f64;
        assert!((17.8..18.3).contains(&cut), "cut at {cut}");
    }

    #[test]
    fn falls_back_to_quietest_point() {
        // A dip that is quieter than its surroundings but above the gate.
        let mut samples = speech_with_pauses(40.0, &[]);
        for s in &mut samples[(16 * SR)..(16 * SR + SR / 5)] {
            *s *= 0.5;
        }
        let windows = plan(&samples, &PARAKEET);
        let cut = windows[0].end as f64 / SR as f64;
        assert!((16.0..16.2).contains(&cut), "cut at {cut}");
    }

    #[test]
    fn tail_is_never_tiny() {
        // Just over the single-shot limit: the tail must keep min_tail.
        let samples = speech_with_pauses(28.05, &[(27.5, 28.05)]);
        let windows = plan(&samples, &WHISPER);
        assert_covers(&windows, samples.len());
        assert!(windows.last().unwrap().len() >= 2 * SR);
    }

    #[test]
    fn quietest_point_finds_the_dip() {
        let mut samples = vec![0.5f32; 4 * SR];
        for s in &mut samples[(2 * SR)..(2 * SR + 1_600)] {
            *s = 0.0;
        }
        let point = quietest_point(&samples, SR, 3 * SR);
        assert!((2 * SR..2 * SR + 1_600).contains(&point), "{point}");
    }

    #[test]
    fn silence_detection() {
        assert!(is_silent(&[]));
        assert!(is_silent(&vec![0.001; SR]));
        let mut samples = vec![0.0; SR];
        samples[8_000..8_320].fill(0.05);
        assert!(!is_silent(&samples));
        // A short burst at the very end still counts.
        let mut tail = vec![0.0; SR + 100];
        tail[SR..].fill(0.2);
        assert!(!is_silent(&tail));
    }

    #[test]
    fn gain_lifts_quiet_audio_within_limits() {
        assert_eq!(normalizing_gain(&[0.0; 10]), 1.0);
        assert_eq!(normalizing_gain(&[0.9, -0.95]), 1.0);
        assert!((normalizing_gain(&[0.2, -0.35]) - 2.0).abs() < 1e-6);
        assert_eq!(normalizing_gain(&[0.001]), 8.0);
    }
}
