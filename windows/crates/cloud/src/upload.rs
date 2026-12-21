//! Preparing recorded audio for upload.
//!
//! The Mac app uploads 32 kbps AAC. AAC encoders on Windows (Media
//! Foundation) only take 44.1/48 kHz input, so WhisprGo for Windows uploads
//! 32 kbps MP3 at 16 kHz mono instead: the same size, accepted by OpenAI and
//! Gemini, and encoded by a statically linked LAME without extra build tools.

use mp3lame_encoder::{Bitrate, Builder, FlushNoGap, Mode, MonoPcm, Quality};
use parking_lot::Mutex;

/// Every recording is 16 kHz mono.
pub const SAMPLE_RATE: u32 = 16_000;

const FRAME_LENGTH: usize = 320; // 20 ms at 16 kHz
const LEADING_PADDING: f64 = 0.3;
const TRAILING_PADDING: f64 = 0.45;

/// An encoded audio file ready for a multipart or inline upload.
#[derive(Clone, Debug)]
pub struct AudioUpload {
    pub bytes: Vec<u8>,
    /// MIME type, such as `audio/mpeg` or `audio/wav`.
    pub mime: &'static str,
    /// File name with a matching extension, such as `dictation.mp3`.
    pub file_name: &'static str,
}

impl AudioUpload {
    pub fn format(&self) -> UploadFormat {
        if self.mime == UploadFormat::Mp3.mime() {
            UploadFormat::Mp3
        } else {
            UploadFormat::Wav
        }
    }
}

/// The container/codec of an upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UploadFormat {
    /// 32 kbps CBR MP3 (MPEG-2 Layer III), 16 kHz mono: about 1/8 of WAV.
    Mp3,
    /// 16 kHz 16-bit PCM WAV.
    Wav,
}

impl UploadFormat {
    pub const MP3_BITRATE_KBPS: u32 = 32;

    pub fn mime(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Wav => "audio/wav",
        }
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Mp3 => "dictation.mp3",
            Self::Wav => "dictation.wav",
        }
    }

    /// Encodes `samples` as they are (no trimming). MP3 falls back to WAV if
    /// the encoder fails, so check [`AudioUpload::format`] for the result.
    pub fn encode(self, samples: &[f32]) -> AudioUpload {
        let bytes = match self {
            Self::Mp3 => match encode_mp3(samples) {
                Some(bytes) => bytes,
                None => return Self::Wav.encode(samples),
            },
            Self::Wav => encode_wav(samples),
        };
        AudioUpload {
            bytes,
            mime: self.mime(),
            file_name: self.file_name(),
        }
    }
}

/// Trims silence around speech (keeping a short pad) without touching pauses
/// inside the recording. Returns the input unchanged when it is all speech or
/// all silence.
pub fn trim_silence(samples: &[f32]) -> &[f32] {
    let frame_count = samples.len() / FRAME_LENGTH;
    if frame_count <= 10 {
        return samples;
    }

    let energies: Vec<f32> = samples
        .as_chunks::<FRAME_LENGTH>()
        .0
        .iter()
        .map(|frame| {
            (frame.iter().map(|sample| sample * sample).sum::<f32>() / FRAME_LENGTH as f32).sqrt()
        })
        .collect();
    let mut sorted = energies.clone();
    sorted.sort_by(f32::total_cmp);
    let noise_floor = sorted[sorted.len() / 10];
    let peak = sorted[sorted.len() - 1];
    // Speech must clearly exceed the room noise, but the bar stays low
    // relative to the loudest frame so quiet words are never dropped.
    let threshold = 0.0015_f32.max((noise_floor * 3.0).min(peak * 0.08));
    let (Some(first), Some(last)) = (
        energies.iter().position(|&energy| energy > threshold),
        energies.iter().rposition(|&energy| energy > threshold),
    ) else {
        return samples;
    };

    let rate = SAMPLE_RATE as f64;
    let start = (first * FRAME_LENGTH).saturating_sub((LEADING_PADDING * rate) as usize);
    let end = samples
        .len()
        .min((last + 1) * FRAME_LENGTH + (TRAILING_PADDING * rate) as usize);
    // Only trim when it removes something meaningful.
    if end - start >= samples.len().saturating_sub(SAMPLE_RATE as usize / 5) {
        return samples;
    }
    &samples[start..end]
}

/// Compact upload: trimmed, then compressed (about 32 kbps). Falls back to
/// [`wav`] if the compressed encoder is unavailable.
pub fn compressed(samples: &[f32]) -> AudioUpload {
    UploadFormat::Mp3.encode(trim_silence(samples))
}

/// 16 kHz 16-bit PCM WAV (trimmed).
pub fn wav(samples: &[f32]) -> AudioUpload {
    UploadFormat::Wav.encode(trim_silence(samples))
}

/// Encodes already trimmed `samples` off the async worker threads.
pub(crate) async fn encode_off_thread(samples: Vec<f32>, format: UploadFormat) -> AudioUpload {
    match tokio::task::spawn_blocking(move || format.encode(&samples)).await {
        Ok(audio) => audio,
        Err(error) => {
            log::warn!("Audio encoding task failed: {error}");
            AudioUpload {
                bytes: encode_wav(&[]),
                mime: "audio/wav",
                file_name: "dictation.wav",
            }
        }
    }
}

fn to_pcm16(sample: f32) -> i16 {
    // `as` saturates and maps NaN to 0.
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

pub(crate) fn encode_wav(samples: &[f32]) -> Vec<u8> {
    let data_len = samples.len() * 2;
    let mut out = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for &sample in samples {
        out.extend_from_slice(&to_pcm16(sample).to_le_bytes());
    }
    out
}

/// LAME keeps some lazily initialised global tables; one encode at a time is
/// plenty for dictation and rules out any initialisation race.
static LAME: Mutex<()> = Mutex::new(());

/// Below two MPEG-2 frames (72 ms) WAV is just as small and LAME has
/// nothing meaningful to flush.
const MP3_MINIMUM_SAMPLES: usize = 1_152;

pub(crate) fn encode_mp3(samples: &[f32]) -> Option<Vec<u8>> {
    if samples.len() < MP3_MINIMUM_SAMPLES {
        return None;
    }
    let pcm: Vec<i16> = samples.iter().map(|&sample| to_pcm16(sample)).collect();
    let _guard = LAME.lock();
    let mut builder = Builder::new()?;
    // LAME reports to stderr by default; WhisprGo has no console.
    // SAFETY: the pointer belongs to `builder` and is valid until it is built.
    unsafe {
        let flags = builder.as_ptr();
        mp3lame_encoder::ffi::lame_set_errorf(flags, None);
        mp3lame_encoder::ffi::lame_set_debugf(flags, None);
        mp3lame_encoder::ffi::lame_set_msgf(flags, None);
    }
    builder.set_num_channels(1).ok()?;
    builder.set_sample_rate(SAMPLE_RATE).ok()?;
    builder.set_brate(Bitrate::Kbps32).ok()?;
    builder.set_mode(Mode::Mono).ok()?;
    builder.set_quality(Quality::Good).ok()?;
    // No Xing/Info frame: it could not be finalised without a file anyway.
    builder.set_to_write_vbr_tag(false).ok()?;
    let mut encoder = builder.build().ok()?;

    let mut out = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(pcm.len()) + 7_200);
    encoder
        .encode_to_vec(MonoPcm(pcm.as_slice()), &mut out)
        .ok()?;
    out.reserve(7_200);
    encoder.flush_to_vec::<FlushNoGap>(&mut out).ok()?;
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The Mac tests' synthetic speech: a 220 Hz + 440 Hz tone with a 3 Hz envelope.
    pub(crate) fn speech_samples(seconds: f64) -> Vec<f32> {
        let rate = SAMPLE_RATE as f64;
        (0..(seconds * rate) as usize)
            .map(|index| {
                let time = index as f64 / rate;
                let envelope = 0.5 + 0.5 * (2.0 * std::f64::consts::PI * 3.0 * time).sin();
                (0.3 * envelope
                    * ((2.0 * std::f64::consts::PI * 220.0 * time).sin()
                        + 0.5 * (2.0 * std::f64::consts::PI * 440.0 * time).sin()))
                    as f32
            })
            .collect()
    }

    #[test]
    fn silence_is_trimmed_around_speech_with_padding() {
        let rate = SAMPLE_RATE as usize;
        let silence = vec![0.0002_f32; rate * 2];
        let speech = speech_samples(1.0);
        let recording = [silence.as_slice(), &speech, &silence].concat();
        let trimmed = trim_silence(&recording);

        let expected_minimum = speech.len();
        let expected_maximum = speech.len()
            + ((LEADING_PADDING + TRAILING_PADDING) * rate as f64) as usize
            + FRAME_LENGTH * 2;
        assert!(
            trimmed.len() >= expected_minimum,
            "{} < {expected_minimum}",
            trimmed.len()
        );
        assert!(
            trimmed.len() <= expected_maximum,
            "{} > {expected_maximum}",
            trimmed.len()
        );
    }

    #[test]
    fn trimming_keeps_recordings_without_clear_silence() {
        let speech = speech_samples(1.0);
        assert_eq!(trim_silence(&speech).len(), speech.len());
        let silent = vec![0.0_f32; SAMPLE_RATE as usize];
        assert_eq!(trim_silence(&silent).len(), silent.len());
        let short = vec![0.5_f32; 100];
        assert_eq!(trim_silence(&short).len(), short.len());
    }

    #[test]
    fn trimming_keeps_pauses_inside_speech() {
        let rate = SAMPLE_RATE as usize;
        let speech = speech_samples(1.0);
        let pause = vec![0.0_f32; rate * 2];
        let recording = [pause.as_slice(), &speech, &pause, &speech, &pause].concat();
        let trimmed = trim_silence(&recording);
        // Both words and the two-second pause between them survive.
        assert!(trimmed.len() >= speech.len() * 2 + pause.len());
    }

    #[test]
    fn wav_has_a_pcm_header_and_clamps_samples() {
        let bytes = encode_wav(&[0.0, 1.0, -1.0, 2.0, f32::NAN]);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..16], b"WAVEfmt ");
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            16_000
        );
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 10);
        let samples: Vec<i16> = bytes[44..]
            .chunks(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, [0, 32_767, -32_767, 32_767, 0]);
    }

    #[test]
    fn mp3_encoding_is_small_and_starts_with_a_frame_sync() {
        let samples = speech_samples(5.0);
        let started = std::time::Instant::now();
        let encoded = UploadFormat::Mp3.encode(&samples);
        let elapsed = started.elapsed();
        assert_eq!(encoded.format(), UploadFormat::Mp3);
        assert_eq!(encoded.mime, "audio/mpeg");
        assert_eq!(encoded.file_name, "dictation.mp3");
        assert_eq!(encoded.bytes[0], 0xFF);
        assert_eq!(encoded.bytes[1] & 0xE0, 0xE0);
        let wav = encode_wav(&samples);
        assert!(
            encoded.bytes.len() < wav.len() / 4,
            "{} vs {}",
            encoded.bytes.len(),
            wav.len()
        );
        // 32 kbps for five seconds is 20 kB, plus at most a frame of padding.
        assert!(encoded.bytes.len() < 22_000, "{}", encoded.bytes.len());
        assert!(elapsed.as_millis() < 2_000, "encoding took {elapsed:?}");
    }

    #[test]
    fn compressed_trims_first_and_empty_audio_falls_back_to_wav() {
        let rate = SAMPLE_RATE as usize;
        let silence = vec![0.0_f32; rate * 2];
        let speech = speech_samples(2.0);
        let recording = [silence.as_slice(), &speech, &silence].concat();
        let full = UploadFormat::Mp3.encode(&recording);
        let trimmed = compressed(&recording);
        assert!(trimmed.bytes.len() < full.bytes.len());

        let empty = compressed(&[]);
        assert_eq!(empty.format(), UploadFormat::Wav);
        assert_eq!(empty.file_name, "dictation.wav");
        assert_eq!(empty.bytes.len(), 44);
        let blip = UploadFormat::Mp3.encode(&[0.1, -0.1]);
        assert_eq!(blip.format(), UploadFormat::Wav);
        assert_eq!(blip.mime, "audio/wav");
        assert_eq!(
            UploadFormat::Mp3
                .encode(&speech[..MP3_MINIMUM_SAMPLES])
                .format(),
            UploadFormat::Mp3
        );
        assert_eq!(
            wav(&recording).bytes.len(),
            44 + trim_silence(&recording).len() * 2
        );
    }
}
