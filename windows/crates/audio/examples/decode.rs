//! Decodes a media file to 16 kHz mono and prints a summary.
//!
//! ```text
//! cargo run -p whisprgo-audio --example decode -- <file> [--mf | --ffmpeg] [--out file.wav]
//! ```
//!
//! Without a backend flag it uses `media::decode_file` (Media Foundation with
//! the ffmpeg fallback).

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, bail};
use whisprgo_audio::{SAMPLE_RATE, media, wav};

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        eprintln!("  [{}] {}", record.level(), record.args());
    }
    fn flush(&self) {}
}

fn main() -> anyhow::Result<()> {
    log::set_logger(&StderrLogger)
        .map(|()| log::set_max_level(log::LevelFilter::Info))
        .ok();
    let mut file = None;
    let mut backend = "auto";
    let mut out = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mf" => backend = "mf",
            "--ffmpeg" => backend = "ffmpeg",
            "--out" => out = Some(PathBuf::from(args.next().context("--out PATH")?)),
            other if file.is_none() => file = Some(PathBuf::from(other)),
            other => bail!("unexpected argument {other}"),
        }
    }
    let file = file.context("usage: decode <file> [--mf | --ffmpeg] [--out file.wav]")?;

    let started = Instant::now();
    let samples = match backend {
        "mf" => media::decode_with_media_foundation(&file),
        "ffmpeg" => media::decode_with_ffmpeg(&file),
        _ => media::decode_file(&file),
    }?;
    let elapsed = started.elapsed();
    let rms = (samples
        .iter()
        .map(|&v| (v as f64) * (v as f64))
        .sum::<f64>()
        / samples.len().max(1) as f64)
        .sqrt();
    let peak = samples.iter().fold(0f32, |m, v| m.max(v.abs()));
    println!(
        "{} [{backend}]: {} samples, {:.3} s, rms {:.4}, peak {:.4}, decoded in {} ms (ffmpeg on PATH: {})",
        file.display(),
        samples.len(),
        samples.len() as f64 / SAMPLE_RATE as f64,
        rms,
        peak,
        elapsed.as_millis(),
        media::ffmpeg_available()
    );
    if let Some(out) = out {
        wav::write_file(&out, &samples, SAMPLE_RATE)?;
        println!("wrote {}", out.display());
    }
    Ok(())
}
