//! Streaming windowed-sinc sample-rate conversion and channel downmixing.
//!
//! The resampler is a Kaiser-windowed sinc low-pass evaluated as a polyphase
//! filter bank. Rate ratios are tracked with exact integer arithmetic, so a
//! stream of any length produces exactly `ceil(input * out / in)` samples and
//! never drifts. Ratios with few distinct phases (48 kHz → 16 kHz has one,
//! 44.1 kHz → 16 kHz has 160) use exact coefficients; others interpolate
//! linearly between 256 precomputed phases.
//!
//! The filter is zero-phase (it looks ahead by half its length), so output
//! sample `n` lines up with input time `n * in_rate / out_rate`.

/// Number of sinc zero crossings on each side of the filter centre.
const ZERO_CROSSINGS: f64 = 24.0;
/// Kaiser window shape (≈ 80 dB stop-band attenuation).
const KAISER_BETA: f64 = 7.86;
/// Cut-off as a fraction of the lower Nyquist frequency.
const ROLLOFF: f64 = 0.9;
/// Ratios with at most this many distinct phases get an exact filter bank.
const MAX_EXACT_PHASES: u64 = 512;
/// Phase resolution for other ratios (linear interpolation between phases).
const INTERPOLATED_PHASES: u64 = 256;

/// Streaming sample-rate converter for mono `f32` audio.
pub struct Resampler {
    in_rate: u32,
    out_rate: u32,
    /// Reduced ratio: each output advances the input by `step_num / den`.
    step_int: usize,
    step_frac: u64,
    den: u64,
    phases: u64,
    half: usize,
    taps: usize,
    /// `(phases + 1)` rows of `taps` coefficients.
    bank: Vec<f32>,
    /// Pending input. `buf[cursor]` is the input sample at the integer part
    /// of the next output's position; `half - 1` samples of history precede it.
    buf: Vec<f32>,
    cursor: usize,
    frac: u64,
    total_in: u64,
    total_out: u64,
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        assert!(in_rate > 0 && out_rate > 0, "sample rates must be positive");
        let g = gcd(in_rate as u64, out_rate as u64);
        let num = in_rate as u64 / g;
        let den = out_rate as u64 / g;
        let passthrough = in_rate == out_rate;

        let (phases, half, taps, bank) = if passthrough {
            (1, 1, 0, Vec::new())
        } else {
            let fc = (out_rate as f64 / in_rate as f64).min(1.0) * ROLLOFF;
            let half = (ZERO_CROSSINGS / fc).ceil() as usize;
            let taps = 2 * half;
            let phases = if den <= MAX_EXACT_PHASES {
                den
            } else {
                INTERPOLATED_PHASES
            };
            let mut bank = vec![0f32; (phases as usize + 1) * taps];
            let i0_beta = bessel_i0(KAISER_BETA);
            for p in 0..=phases as usize {
                let offset = p as f64 / phases as f64;
                let row = &mut bank[p * taps..(p + 1) * taps];
                let mut sum = 0.0f64;
                let mut values = vec![0f64; taps];
                for (j, value) in values.iter_mut().enumerate() {
                    // Distance in input samples between tap j and the output position.
                    let t = (j as f64 - (half as f64 - 1.0)) - offset;
                    let v = kaiser_sinc(t, fc, half as f64, i0_beta);
                    *value = v;
                    sum += v;
                }
                // Unity DC gain for every phase.
                let scale = if sum.abs() > 1e-12 { 1.0 / sum } else { 1.0 };
                for (dst, v) in row.iter_mut().zip(values) {
                    *dst = (v * scale) as f32;
                }
            }
            (phases, half, taps, bank)
        };

        let mut resampler = Self {
            in_rate,
            out_rate,
            step_int: (num / den) as usize,
            step_frac: num % den,
            den,
            phases,
            half,
            taps,
            bank,
            buf: Vec::new(),
            cursor: 0,
            frac: 0,
            total_in: 0,
            total_out: 0,
        };
        resampler.reset();
        resampler
    }

    pub fn input_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn output_rate(&self) -> u32 {
        self.out_rate
    }

    pub fn is_passthrough(&self) -> bool {
        self.in_rate == self.out_rate
    }

    /// Forgets all pending input, keeping allocated buffers.
    pub fn reset(&mut self) {
        self.buf.clear();
        if !self.is_passthrough() {
            // Zero history before the first sample.
            self.buf.resize(self.half - 1, 0.0);
        }
        self.cursor = self.buf.len();
        self.frac = 0;
        self.total_in = 0;
        self.total_out = 0;
    }

    /// Converts `input` and appends the available output to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.total_in += input.len() as u64;
        if self.is_passthrough() {
            out.extend_from_slice(input);
            self.total_out += input.len() as u64;
            return;
        }
        self.buf.extend_from_slice(input);
        self.drain_ready(out, u64::MAX);
    }

    /// Emits the remaining output (the input is treated as followed by
    /// silence) and resets the converter for a new stream.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        if !self.is_passthrough() {
            let expected = (self.total_in * self.out_rate as u64).div_ceil(self.in_rate as u64);
            let padding = self.half + 1;
            self.buf.resize(self.buf.len() + padding, 0.0);
            self.drain_ready(out, expected);
        }
        self.reset();
    }

    /// Number of output samples a complete conversion of `input_len` samples yields.
    pub fn output_len(&self, input_len: u64) -> u64 {
        (input_len * self.out_rate as u64).div_ceil(self.in_rate as u64)
    }

    fn drain_ready(&mut self, out: &mut Vec<f32>, limit: u64) {
        let taps = self.taps;
        let back = self.half - 1;
        let estimate = ((self.buf.len().saturating_sub(self.cursor)) as u64 * self.out_rate as u64
            / self.in_rate as u64) as usize
            + 1;
        out.reserve(estimate);
        while self.cursor + self.half < self.buf.len() && self.total_out < limit {
            let window = &self.buf[self.cursor - back..self.cursor - back + taps];
            let scaled = self.frac * self.phases;
            let p = (scaled / self.den) as usize;
            let rem = scaled % self.den;
            let row = &self.bank[p * taps..(p + 1) * taps];
            let mut y = dot(window, row);
            if rem != 0 {
                let w = rem as f32 / self.den as f32;
                let next = &self.bank[(p + 1) * taps..(p + 2) * taps];
                y += (dot(window, next) - y) * w;
            }
            out.push(y);
            self.total_out += 1;

            self.cursor += self.step_int;
            self.frac += self.step_frac;
            if self.frac >= self.den {
                self.frac -= self.den;
                self.cursor += 1;
            }
        }
        // Drop consumed input, keeping the history the next output needs.
        let consumed = self.cursor.saturating_sub(back).min(self.buf.len());
        if consumed > 0 {
            self.buf.drain(..consumed);
            self.cursor -= consumed;
        }
    }
}

/// Dot product written so LLVM vectorizes it.
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let (chunks_a, rem_a) = a.as_chunks::<8>();
    let (chunks_b, rem_b) = b.as_chunks::<8>();
    for (x, y) in chunks_a.iter().zip(chunks_b) {
        for ((acc, x), y) in acc.iter_mut().zip(x).zip(y) {
            *acc += x * y;
        }
    }
    let mut sum: f32 = acc.iter().sum();
    for (x, y) in rem_a.iter().zip(rem_b) {
        sum += x * y;
    }
    sum
}

fn kaiser_sinc(t: f64, fc: f64, half: f64, i0_beta: f64) -> f64 {
    let x = t / half;
    if x.abs() >= 1.0 {
        return 0.0;
    }
    let window = bessel_i0(KAISER_BETA * (1.0 - x * x).sqrt()) / i0_beta;
    let arg = std::f64::consts::PI * fc * t;
    let sinc = if arg.abs() < 1e-12 {
        1.0
    } else {
        arg.sin() / arg
    };
    fc * sinc * window
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..64 {
        term *= half / k as f64;
        let t2 = term * term;
        sum += t2;
        if t2 < sum * 1e-17 {
            break;
        }
    }
    sum
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Appends the per-frame average of interleaved `channels`-channel audio.
pub fn downmix_into(interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
    match channels {
        0 => {}
        1 => out.extend_from_slice(interleaved),
        2 => out.extend(
            interleaved
                .as_chunks::<2>()
                .0
                .iter()
                .map(|f| (f[0] + f[1]) * 0.5),
        ),
        n => {
            let scale = 1.0 / n as f32;
            out.extend(
                interleaved
                    .chunks_exact(n)
                    .map(|f| f.iter().sum::<f32>() * scale),
            );
        }
    }
}

/// Converts a complete interleaved buffer to mono at `out_rate`.
pub fn to_mono(interleaved: &[f32], channels: usize, in_rate: u32, out_rate: u32) -> Vec<f32> {
    let mut mono = Vec::with_capacity(interleaved.len() / channels.max(1));
    downmix_into(interleaved, channels, &mut mono);
    if in_rate == out_rate {
        return mono;
    }
    let mut resampler = Resampler::new(in_rate, out_rate);
    let mut out = Vec::with_capacity(resampler.output_len(mono.len() as u64) as usize + 1);
    resampler.process(&mono, &mut out);
    resampler.flush(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: u32, len: usize, amp: f64) -> Vec<f32> {
        (0..len)
            .map(|i| {
                (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin()) as f32
            })
            .collect()
    }

    fn rms(x: &[f32]) -> f64 {
        (x.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / x.len().max(1) as f64).sqrt()
    }

    /// Amplitude of `freq` in `x` (single-bin DFT), robust to phase.
    fn tone_amplitude(x: &[f32], freq: f64, rate: u32) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let a = 2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64;
            re += v as f64 * a.cos();
            im += v as f64 * a.sin();
        }
        2.0 * (re * re + im * im).sqrt() / x.len() as f64
    }

    #[test]
    fn exact_output_length_for_common_rates() {
        for &rate in &[
            8_000u32, 11_025, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000, 37_800,
        ] {
            for &len in &[0usize, 1, 7, 160, 4_800, 44_100, 100_003] {
                let input = vec![0.1f32; len];
                let mut r = Resampler::new(rate, 16_000);
                let mut out = Vec::new();
                // Feed in uneven chunks, like a capture stream.
                for chunk in input.chunks(333) {
                    r.process(chunk, &mut out);
                }
                r.flush(&mut out);
                let expected = (len as u64 * 16_000).div_ceil(rate as u64) as usize;
                assert_eq!(out.len(), expected, "rate {rate} len {len}");
            }
        }
    }

    #[test]
    fn chunked_and_whole_processing_agree() {
        let input = sine(440.0, 44_100, 44_100, 0.5);
        let whole = to_mono(&input, 1, 44_100, 16_000);
        let mut r = Resampler::new(44_100, 16_000);
        let mut chunked = Vec::new();
        for chunk in input.chunks(441) {
            r.process(chunk, &mut chunked);
        }
        r.flush(&mut chunked);
        assert_eq!(whole.len(), chunked.len());
        for (a, b) in whole.iter().zip(&chunked) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn passband_tone_is_preserved() {
        for &rate in &[48_000u32, 44_100, 22_050, 8_000, 37_800] {
            let input = sine(1_000.0, rate, rate as usize * 2, 0.5);
            let out = to_mono(&input, 1, rate, 16_000);
            // Skip edges (filter warm-up against implicit silence).
            let body = &out[1_600..out.len() - 1_600];
            let amp = tone_amplitude(body, 1_000.0, 16_000);
            assert!((amp - 0.5).abs() < 0.01, "rate {rate}: amplitude {amp}");
        }
    }

    #[test]
    fn aliasing_tone_is_rejected() {
        // 12 kHz cannot be represented at 16 kHz; it must not fold back to 4 kHz.
        let input = sine(12_000.0, 48_000, 96_000, 0.5);
        let out = to_mono(&input, 1, 48_000, 16_000);
        let body = &out[1_600..out.len() - 1_600];
        assert!(rms(body) < 0.5 * 1e-3, "residual rms {}", rms(body));
        let input = sine(9_000.0, 44_100, 88_200, 0.5);
        let out = to_mono(&input, 1, 44_100, 16_000);
        let body = &out[1_600..out.len() - 1_600];
        assert!(rms(body) < 0.5 * 1e-3, "residual rms {}", rms(body));
    }

    #[test]
    fn interpolated_phase_ratio_works() {
        // 44_101 / 16_000 has 16_000 distinct phases: uses the interpolated bank.
        let r = Resampler::new(44_101, 16_000);
        assert_eq!(r.phases, INTERPOLATED_PHASES);
        let input = sine(1_000.0, 44_101, 88_202, 0.5);
        let out = to_mono(&input, 1, 44_101, 16_000);
        let amp = tone_amplitude(&out[1_600..out.len() - 1_600], 1_000.0, 16_000);
        assert!((amp - 0.5).abs() < 0.01, "amplitude {amp}");
    }

    #[test]
    fn downmix_averages_channels() {
        let mut out = Vec::new();
        downmix_into(&[1.0, 0.0, 0.5, 0.5], 2, &mut out);
        assert_eq!(out, vec![0.5, 0.5]);
        out.clear();
        downmix_into(&[0.3, 0.3, 0.3, 0.6, 0.0, 0.0], 3, &mut out);
        assert!((out[0] - 0.3).abs() < 1e-6 && (out[1] - 0.2).abs() < 1e-6);
    }
}
