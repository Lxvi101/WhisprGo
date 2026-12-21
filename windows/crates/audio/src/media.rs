//! Decoding audio and video files for the command line tool.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, anyhow, bail};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSourceReader, MF_E_INVALIDSTREAMNUMBER, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_VERSION, MFAudioFormat_Float,
    MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFSTARTUP_NOSOCKET,
    MFShutdown, MFStartup,
};
use windows::core::HSTRING;

use crate::SAMPLE_RATE;
use crate::com::ComApartment;
use crate::resample::{Resampler, downmix_into};

/// File extensions the CLI collects from folders.
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "m4a", "mp4", "mov", "aac", "flac", "ogg", "opus", "wma", "wmv", "avi", "mkv",
    "webm", "m4v", "3gp", "aiff", "aif", "caf",
];

/// Containers Media Foundation commonly cannot read without extra codecs.
const LIKELY_UNSUPPORTED_BY_MF: &[&str] = &[
    "mkv", "webm", "ogg", "oga", "opus", "avi", "flv", "mpg", "mpeg", "ts", "mts", "caf", "aiff",
    "aif",
];

#[derive(Debug, thiserror::Error)]
enum MfError {
    #[error("The file has no audio.")]
    NoAudio,
    #[error("{0}")]
    Failed(String),
}

/// Decodes `path` to 16 kHz mono `f32`. Uses Media Foundation (MP4, MOV,
/// M4A, MP3, WAV, WMA, AAC, FLAC, ...) and falls back to `ffmpeg` on PATH for
/// anything Media Foundation cannot open (MKV, WebM, Opus, AVI, ...).
pub fn decode_file(path: &Path) -> anyhow::Result<Vec<f32>> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("Cannot read {}", path.display()))?;
    if !metadata.is_file() {
        bail!("{} is not a file.", path.display());
    }

    let mf_error = match decode_media_foundation(path) {
        Ok(samples) => return Ok(samples),
        Err(MfError::NoAudio) if !likely_unsupported_by_mf(path) => {
            bail!("The file has no audio.");
        }
        Err(error) => error,
    };
    log::info!(
        "Media Foundation could not decode {}: {mf_error}",
        path.display()
    );
    if !ffmpeg_available() {
        bail!(
            "Windows cannot read this file ({mf_error}). Install ffmpeg and add it to PATH to transcribe it."
        );
    }
    decode_with_ffmpeg(path)
}

/// Decodes the first audio stream with Media Foundation only.
pub fn decode_with_media_foundation(path: &Path) -> anyhow::Result<Vec<f32>> {
    decode_media_foundation(path).map_err(|e| anyhow!(e))
}

/// Whether `ffmpeg` is available on PATH.
pub fn ffmpeg_available() -> bool {
    ffmpeg_path().is_some()
}

/// Location of `ffmpeg` on PATH, looked up once.
pub fn ffmpeg_path() -> Option<&'static Path> {
    static FFMPEG: OnceLock<Option<PathBuf>> = OnceLock::new();
    FFMPEG.get_or_init(find_ffmpeg).as_deref()
}

fn find_ffmpeg() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| [dir.join("ffmpeg.exe"), dir.join("ffmpeg")])
        .find(|candidate| candidate.is_file())
}

fn likely_unsupported_by_mf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| LIKELY_UNSUPPORTED_BY_MF.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Keeps Media Foundation started for the guard's lifetime.
struct MfSession {
    _com: ComApartment,
}

impl MfSession {
    fn start() -> Result<Self, MfError> {
        let com = ComApartment::enter().map_err(|e| MfError::Failed(format!("COM: {e}")))?;
        // SAFETY: MFStartup is reference counted; balanced by MFShutdown in Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| MfError::Failed(format!("Media Foundation is unavailable ({e})")))?;
        Ok(Self { _com: com })
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        // SAFETY: balances the successful MFStartup.
        let _ = unsafe { MFShutdown() };
    }
}

const FIRST_AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

fn decode_media_foundation(path: &Path) -> Result<Vec<f32>, MfError> {
    let _mf = MfSession::start()?;
    let fail = |what: &str, e: windows::core::Error| MfError::Failed(format!("{what} ({e})"));
    // SAFETY: Media Foundation source reader calls on a COM thread with MF
    // started; the locked buffer is only read between Lock and Unlock.
    unsafe {
        let url = HSTRING::from(path.as_os_str());
        let reader: IMFSourceReader =
            MFCreateSourceReaderFromURL(&url, None).map_err(|e| fail("cannot open the file", e))?;
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        if let Err(e) = reader.SetStreamSelection(FIRST_AUDIO, true) {
            return Err(if e.code() == MF_E_INVALIDSTREAMNUMBER {
                MfError::NoAudio
            } else {
                fail("cannot select the audio stream", e)
            });
        }

        let request: IMFMediaType = MFCreateMediaType().map_err(|e| fail("media type", e))?;
        request
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| fail("media type", e))?;
        request
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)
            .map_err(|e| fail("media type", e))?;
        reader
            .SetCurrentMediaType(FIRST_AUDIO, None, &request)
            .map_err(|e| fail("no decoder for this audio format", e))?;

        let (mut channels, mut resampler) = current_format(&reader)?;
        let mut out: Vec<f32> = Vec::new();
        let mut mono: Vec<f32> = Vec::new();
        let mut interleaved: Vec<f32> = Vec::new();
        loop {
            let mut flags = 0u32;
            let mut sample = None;
            reader
                .ReadSample(
                    FIRST_AUDIO,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )
                .map_err(|e| fail("decoding failed", e))?;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err(MfError::Failed("decoding failed".into()));
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                resampler.flush(&mut out);
                (channels, resampler) = current_format(&reader)?;
            }
            if let Some(sample) = sample {
                let buffer = sample
                    .ConvertToContiguousBuffer()
                    .map_err(|e| fail("sample buffer", e))?;
                let mut data = std::ptr::null_mut::<u8>();
                let mut length = 0u32;
                buffer
                    .Lock(&mut data, None, Some(&mut length))
                    .map_err(|e| fail("sample buffer", e))?;
                let count = length as usize / 4;
                interleaved.clear();
                if !data.is_null() && count > 0 {
                    let bytes = std::slice::from_raw_parts(data, count * 4);
                    interleaved.extend(
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|b| f32::from_le_bytes(*b)),
                    );
                }
                let _ = buffer.Unlock();
                mono.clear();
                downmix_into(&interleaved, channels, &mut mono);
                for v in mono.iter_mut() {
                    if !v.is_finite() {
                        *v = 0.0;
                    }
                }
                resampler.process(&mono, &mut out);
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        resampler.flush(&mut out);
        if out.is_empty() {
            return Err(MfError::NoAudio);
        }
        Ok(out)
    }
}

/// Reads the decoder's output format and builds a matching resampler.
unsafe fn current_format(reader: &IMFSourceReader) -> Result<(usize, Resampler), MfError> {
    // SAFETY: caller holds a valid reader on an MF-started thread.
    unsafe {
        let media_type = reader
            .GetCurrentMediaType(FIRST_AUDIO)
            .map_err(|e| MfError::Failed(format!("audio format ({e})")))?;
        let channels = media_type
            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
            .unwrap_or(1)
            .max(1) as usize;
        let rate = media_type
            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .map_err(|e| MfError::Failed(format!("audio sample rate ({e})")))?;
        if rate == 0 {
            return Err(MfError::Failed("invalid sample rate".into()));
        }
        Ok((channels, Resampler::new(rate, SAMPLE_RATE)))
    }
}

/// Decodes with `ffmpeg` (first audio stream, resampled to 16 kHz mono by ffmpeg).
pub fn decode_with_ffmpeg(path: &Path) -> anyhow::Result<Vec<f32>> {
    let ffmpeg = ffmpeg_path().context("ffmpeg is not installed (not found on PATH).")?;
    let mut command = Command::new(ffmpeg);
    command
        .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar"])
        .arg(SAMPLE_RATE.to_string())
        .args(["-f", "f32le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().context("Could not start ffmpeg.")?;

    // Drain stderr concurrently so a chatty ffmpeg cannot block on a full pipe.
    let mut stderr = child.stderr.take().expect("piped stderr");
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .read_to_end(&mut bytes)
        .context("Could not read ffmpeg output.")?;
    let status = child.wait().context("ffmpeg did not finish.")?;
    let message = errors.join().unwrap_or_default();
    if !status.success() {
        let message = message.trim();
        if message.is_empty() {
            bail!("ffmpeg could not decode the file.");
        }
        bail!("ffmpeg could not decode the file: {message}");
    }
    let samples: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .map(|v| if v.is_finite() { v } else { 0.0 })
        .collect();
    if samples.is_empty() {
        bail!("The file has no audio.");
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_wav_through_media_foundation() {
        let dir = std::env::temp_dir().join(format!("whisprgo-media-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tone.wav");
        let tone: Vec<f32> = (0..44_100)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44_100.0).sin())
            .collect();
        // A 44.1 kHz WAV exercises MF decoding plus our resampler.
        std::fs::write(&path, crate::wav::encode_pcm16(&tone, 44_100)).unwrap();
        let samples = decode_file(&path).unwrap();
        assert!(
            (samples.len() as i64 - 16_000).abs() <= 1,
            "{}",
            samples.len()
        );
        let rms = (samples[1_000..15_000].iter().map(|v| v * v).sum::<f32>() / 14_000.0).sqrt();
        assert!((rms - 0.3535).abs() < 0.01, "rms {rms}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_file_is_a_clean_error() {
        let error = decode_file(Path::new("Z:/definitely/missing.mp3")).unwrap_err();
        assert!(error.to_string().contains("Cannot read"));
    }
}
