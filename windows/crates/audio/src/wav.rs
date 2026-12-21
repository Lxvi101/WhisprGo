//! 16-bit PCM WAV encoding and decoding.

use std::path::Path;

use anyhow::{Context, bail, ensure};

use crate::SAMPLE_RATE;
use crate::resample::Resampler;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// Frames converted per block while decoding, bounding intermediate memory.
const DECODE_BLOCK_FRAMES: usize = 1 << 16;

/// Encodes mono `f32` samples as a 16-bit PCM WAV file in memory.
pub fn encode_pcm16(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = samples.len() * 2;
    let mut out = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // channels
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for &sample in samples {
        let clamped = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let value = (clamped * 32_767.0).round() as i16;
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleFormat {
    U8,
    I16,
    I24,
    I32,
    F32,
    F64,
}

#[derive(Clone, Copy, Debug)]
struct Format {
    sample: SampleFormat,
    channels: usize,
    sample_rate: u32,
    block_align: usize,
}

/// Decodes a PCM (8/16/24/32-bit int or 32-bit float) WAV of any channel
/// count and sample rate to 16 kHz mono `f32`.
///
/// 16-bit samples are scaled by 1/32767, the exact inverse of
/// [`encode_pcm16`], so saved recordings round-trip bit for bit. Files whose
/// `data` chunk claims more bytes than exist (an interrupted writer, or a
/// streaming 0xFFFFFFFF size) decode the complete frames that are present.
pub fn decode(bytes: &[u8]) -> anyhow::Result<Vec<f32>> {
    ensure!(
        bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "The audio file is not a WAV file."
    );

    let mut format: Option<Format> = None;
    let mut data: Option<&[u8]> = None;
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let declared =
            u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        let available = bytes.len() - start;
        let size = declared.min(available);
        let body = &bytes[start..start + size];
        match id {
            b"fmt " => format = Some(parse_format(body)?),
            b"data" => {
                data = Some(body);
                if declared > available {
                    break; // truncated or streamed file: the data runs to EOF
                }
            }
            _ => {}
        }
        if data.is_some() && format.is_some() {
            break;
        }
        // Chunks are padded to an even size.
        offset = start.saturating_add(declared).saturating_add(declared & 1);
    }

    let format = format.context("The WAV file has no format chunk.")?;
    let data = data.context("The WAV file has no audio data.")?;
    Ok(convert(data, format))
}

fn parse_format(body: &[u8]) -> anyhow::Result<Format> {
    ensure!(body.len() >= 16, "The WAV format chunk is damaged.");
    let u16_at = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]);
    let mut tag = u16_at(0);
    let channels = u16_at(2) as usize;
    let sample_rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
    let block_align = u16_at(12) as usize;
    let bits = u16_at(14);
    if tag == WAVE_FORMAT_EXTENSIBLE {
        ensure!(body.len() >= 40, "The WAV format chunk is damaged.");
        // The sub-format GUID starts with the plain format tag.
        tag = u16_at(24);
    }
    ensure!(channels > 0, "The WAV file has no channels.");
    ensure!(sample_rate > 0, "The WAV file has an invalid sample rate.");

    let sample = match (tag, bits) {
        (WAVE_FORMAT_PCM, 8) => SampleFormat::U8,
        (WAVE_FORMAT_PCM, 16) => SampleFormat::I16,
        (WAVE_FORMAT_PCM, 24) => SampleFormat::I24,
        (WAVE_FORMAT_PCM, 32) => SampleFormat::I32,
        (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleFormat::F32,
        (WAVE_FORMAT_IEEE_FLOAT, 64) => SampleFormat::F64,
        _ => bail!("The WAV file uses an unsupported audio format (format {tag}, {bits}-bit)."),
    };
    let container = match sample {
        SampleFormat::U8 => 1,
        SampleFormat::I16 => 2,
        SampleFormat::I24 => 3,
        SampleFormat::I32 | SampleFormat::F32 => 4,
        SampleFormat::F64 => 8,
    };
    // Trust the declared block alignment only when it is consistent.
    let block_align = if block_align == container * channels {
        block_align
    } else {
        container * channels
    };
    Ok(Format {
        sample,
        channels,
        sample_rate,
        block_align,
    })
}

fn sample_at(format: SampleFormat, b: &[u8]) -> f32 {
    match format {
        SampleFormat::U8 => (b[0] as f32 - 128.0) / 128.0,
        SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_767.0,
        SampleFormat::I24 => {
            let v = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
            v as f32 / 8_388_608.0
        }
        SampleFormat::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        SampleFormat::F32 => {
            let v = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            if v.is_finite() { v } else { 0.0 }
        }
        SampleFormat::F64 => {
            let v = f64::from_le_bytes(b[..8].try_into().unwrap()) as f32;
            if v.is_finite() { v } else { 0.0 }
        }
    }
}

fn convert(data: &[u8], format: Format) -> Vec<f32> {
    let frames = data.len() / format.block_align;
    let width = format.block_align / format.channels;
    let mut resampler = Resampler::new(format.sample_rate, SAMPLE_RATE);
    let mut out = Vec::with_capacity(resampler.output_len(frames as u64) as usize + 1);
    let mut mono = Vec::with_capacity(frames.min(DECODE_BLOCK_FRAMES));
    let scale = 1.0 / format.channels as f32;

    for block in
        data[..frames * format.block_align].chunks(DECODE_BLOCK_FRAMES * format.block_align)
    {
        mono.clear();
        for frame in block.chunks_exact(format.block_align) {
            let value = if format.channels == 1 {
                sample_at(format.sample, frame)
            } else {
                frame
                    .chunks_exact(width)
                    .map(|s| sample_at(format.sample, s))
                    .sum::<f32>()
                    * scale
            };
            mono.push(value);
        }
        resampler.process(&mono, &mut out);
    }
    resampler.flush(&mut out);
    out
}

pub fn write_file(path: &Path, samples: &[f32], sample_rate: u32) -> anyhow::Result<()> {
    whisprgo_core::paths::write_atomic(path, &encode_pcm16(samples, sample_rate))?;
    Ok(())
}

pub fn read_file(path: &Path) -> anyhow::Result<Vec<f32>> {
    decode(&std::fs::read(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(tag: u16, channels: u16, rate: u32, bits: u16, data_len: usize) -> Vec<u8> {
        let block = channels * bits / 8;
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
        h.extend_from_slice(b"WAVE");
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&tag.to_le_bytes());
        h.extend_from_slice(&channels.to_le_bytes());
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&(rate * block as u32).to_le_bytes());
        h.extend_from_slice(&block.to_le_bytes());
        h.extend_from_slice(&bits.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&(data_len as u32).to_le_bytes());
        h
    }

    fn sine(rate: u32, len: usize) -> Vec<f64> {
        (0..len)
            .map(|i| 0.5 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64).sin())
            .collect()
    }

    #[test]
    fn pcm16_round_trip_is_exact_after_quantization() {
        let samples: Vec<f32> = (0..16_000)
            .map(|i| ((i as f32) * 0.013).sin() * 0.8)
            .collect();
        let bytes = encode_pcm16(&samples, 16_000);
        assert_eq!(bytes.len(), 44 + samples.len() * 2);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[36..40], b"data");
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.len(), samples.len());
        for (a, b) in samples.iter().zip(&decoded) {
            assert!((a - b).abs() <= 0.5 / 32_767.0 + 1e-7);
        }
        // A second round trip is bit-exact.
        assert_eq!(encode_pcm16(&decoded, 16_000), bytes);
    }

    #[test]
    fn encode_clamps_and_sanitizes() {
        let bytes = encode_pcm16(&[2.0, -2.0, f32::NAN], 16_000);
        let values: Vec<i16> = bytes[44..]
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![32_767, -32_767, 0]);
    }

    #[test]
    fn decodes_other_depths_rates_and_channels() {
        let rate = 48_000;
        let source = sine(rate, rate as usize); // 1 s
        let cases: &[(u16, u16)] = &[(1, 8), (1, 16), (1, 24), (1, 32), (3, 32), (3, 64)];
        for &(tag, bits) in cases {
            let mut body = Vec::new();
            for &v in &source {
                // Stereo with identical channels.
                for _ in 0..2 {
                    match (tag, bits) {
                        (1, 8) => body.push(((v * 127.0).round() as i32 + 128) as u8),
                        (1, 16) => {
                            body.extend_from_slice(&((v * 32_767.0).round() as i16).to_le_bytes())
                        }
                        (1, 24) => {
                            let x = (v * 8_388_607.0).round() as i32;
                            body.extend_from_slice(&x.to_le_bytes()[..3]);
                        }
                        (1, 32) => body.extend_from_slice(
                            &((v * 2_147_483_647.0).round() as i32).to_le_bytes(),
                        ),
                        (3, 32) => body.extend_from_slice(&(v as f32).to_le_bytes()),
                        (3, 64) => body.extend_from_slice(&v.to_le_bytes()),
                        _ => unreachable!(),
                    }
                }
            }
            let mut file = header(tag, 2, rate, bits, body.len());
            file.extend_from_slice(&body);
            let decoded = decode(&file).unwrap();
            assert_eq!(decoded.len(), 16_000, "tag {tag} bits {bits}");
            let expected = sine(16_000, 16_000);
            let tolerance = if bits == 8 { 0.02 } else { 0.002 };
            for i in 400..15_600 {
                assert!(
                    (decoded[i] as f64 - expected[i]).abs() < tolerance,
                    "tag {tag} bits {bits} sample {i}: {} vs {}",
                    decoded[i],
                    expected[i]
                );
            }
        }
    }

    #[test]
    fn decodes_extensible_and_skips_unknown_chunks() {
        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF\0\0\0\0WAVE");
        file.extend_from_slice(b"LIST");
        file.extend_from_slice(&3u32.to_le_bytes());
        file.extend_from_slice(&[1, 2, 3, 0]); // odd size + pad byte
        file.extend_from_slice(b"fmt ");
        file.extend_from_slice(&40u32.to_le_bytes());
        file.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&16_000u32.to_le_bytes());
        file.extend_from_slice(&64_000u32.to_le_bytes());
        file.extend_from_slice(&4u16.to_le_bytes());
        file.extend_from_slice(&32u16.to_le_bytes());
        file.extend_from_slice(&22u16.to_le_bytes());
        file.extend_from_slice(&32u16.to_le_bytes());
        file.extend_from_slice(&4u32.to_le_bytes());
        file.extend_from_slice(&3u16.to_le_bytes()); // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        file.extend_from_slice(&[0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
        file.extend_from_slice(b"data");
        file.extend_from_slice(&u32::MAX.to_le_bytes()); // streamed: size unknown
        for v in [0.25f32, -0.5, 0.75] {
            file.extend_from_slice(&v.to_le_bytes());
        }
        file.extend_from_slice(&[1, 2]); // partial frame is ignored
        assert_eq!(decode(&file).unwrap(), vec![0.25, -0.5, 0.75]);
    }

    #[test]
    fn rejects_garbage_and_unsupported_formats() {
        assert!(decode(b"not a wav").is_err());
        let file = header(6, 1, 8_000, 8, 0); // A-law
        assert!(decode(&file).is_err());
        let mut no_data = header(1, 1, 16_000, 16, 0);
        no_data.truncate(36);
        assert!(decode(&no_data).is_err());
    }

    #[test]
    fn file_round_trip() {
        let dir = std::env::temp_dir().join(format!("whisprgo-wav-test-{}", std::process::id()));
        let path = dir.join("a.wav");
        let samples = vec![0.0, 0.5, -0.5, 1.0];
        write_file(&path, &samples, 16_000).unwrap();
        let back = read_file(&path).unwrap();
        assert_eq!(back.len(), 4);
        assert!((back[1] - 0.5).abs() < 1e-4);
        let _ = std::fs::remove_dir_all(dir);
    }
}
