//! Downloads (if needed), loads, and runs an on-device model on a WAV file,
//! printing timings and memory use.
//!
//! ```text
//! cargo run --release -p whisprgo-asr --example transcribe -- <model-id> <file.wav> [options]
//!   --repeat N    transcribe N times (default 3; the first run is reported separately)
//!   --threads N   override the inference thread count (WHISPRGO_ASR_THREADS)
//!   --gain X      scale the input first (to test quiet recordings)
//! ```
//! Set `WHISPRGO_HOME` to keep models out of `%LOCALAPPDATA%\WhisprGo`.

use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use whisprgo_asr::{TranscriptionRuntime, store};
use whisprgo_core::ModelCatalog;

fn main() -> anyhow::Result<()> {
    log::set_logger(&LOGGER)
        .map(|()| log::set_max_level(log::LevelFilter::Debug))
        .ok();

    let mut args = std::env::args().skip(1);
    let usage = "usage: transcribe <model-id> <file.wav> [--repeat N] [--threads N] [--gain X]";
    let model_id = args.next().context(usage)?;
    let wav = args.next().context(usage)?;
    let (mut repeat, mut gain) = (3usize, 1.0f32);
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--repeat" => repeat = value.parse()?,
            "--gain" => gain = value.parse()?,
            // SAFETY: set before any other thread reads the environment.
            "--threads" => unsafe { std::env::set_var("WHISPRGO_ASR_THREADS", value) },
            _ => bail!("unknown option {flag}\n{usage}"),
        }
    }
    let model = ModelCatalog::exact(&model_id).with_context(|| {
        let ids: Vec<_> = ModelCatalog::local().map(|m| m.id).collect();
        format!("unknown model {model_id}; local models: {}", ids.join(", "))
    })?;

    let mut samples = read_wav_16k_mono(&wav)?;
    if gain != 1.0 {
        samples
            .iter_mut()
            .for_each(|s| *s = (*s * gain).clamp(-1.0, 1.0));
    }
    let audio = Duration::from_secs_f64(samples.len() as f64 / 16_000.0);
    println!("audio: {wav} ({:.2} s)", audio.as_secs_f64());
    println!("model dir: {}", store::model_dir(model).display());

    whisprgo_core::rt::block_on(async {
        if !store::is_downloaded(model) {
            let started = Instant::now();
            store::download(model, |p| eprint!("\rdownload {:5.1}%", p * 100.0)).await?;
            eprintln!();
            println!("download: {:.1} s", started.elapsed().as_secs_f64());
        }
        println!(
            "on disk: {:.1} MB",
            store::disk_usage(model).unwrap_or(0) as f64 / 1e6
        );
        let before = memory();

        let runtime = TranscriptionRuntime::new();
        let started = Instant::now();
        runtime.prepare(model, |_| {}).await?;
        println!(
            "prepare (load + warm-up): {:.2} s",
            started.elapsed().as_secs_f64()
        );
        let loaded = memory();

        let mut timings = Vec::new();
        for run in 0..repeat.max(1) {
            let started = Instant::now();
            let text = runtime.transcribe(&samples).await?;
            let elapsed = started.elapsed();
            timings.push(elapsed);
            if run == 0 {
                println!("text: {text}");
            }
            println!(
                "run {}: {:.3} s, RTF {:.3}",
                run + 1,
                elapsed.as_secs_f64(),
                elapsed.as_secs_f64() / audio.as_secs_f64()
            );
        }
        let after = memory();
        runtime.release();
        let released = memory();
        if timings.len() > 1 {
            let rest = &timings[1..];
            let mean = rest.iter().sum::<Duration>().as_secs_f64() / rest.len() as f64;
            println!(
                "mean of runs 2..: {mean:.3} s, RTF {:.3}",
                mean / audio.as_secs_f64()
            );
        }
        if let (Some(before), Some(loaded), Some(after), Some(released)) =
            (before, loaded, after, released)
        {
            println!(
                "memory MB (working set / private): start {:.0}/{:.0}, loaded {:.0}/{:.0}, after runs {:.0}/{:.0}, released {:.0}/{:.0}; peak working set {:.0}, peak private {:.0}",
                before.working,
                before.private,
                loaded.working,
                loaded.private,
                after.working,
                after.private,
                released.working,
                released.private,
                after.peak_working,
                after.peak_private
            );
        }
        anyhow::Ok(())
    })
}

/// Reads PCM 16/24/32-bit or float WAV, mixes to mono and resamples to 16 kHz.
fn read_wav_16k_mono(path: &str) -> anyhow::Result<Vec<f32>> {
    let bytes = std::fs::read(path).with_context(|| format!("couldn't read {path}"))?;
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("{path} is not a WAV file");
    }
    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let u32_at =
        |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    let (mut format, mut channels, mut rate, mut bits) = (0u16, 0usize, 0u32, 0u16);
    let mut data = None;
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32_at(offset + 4) as usize;
        let body = offset + 8;
        let end = (body + size).min(bytes.len());
        match id {
            b"fmt " => {
                format = u16_at(body);
                channels = u16_at(body + 2) as usize;
                rate = u32_at(body + 4);
                bits = u16_at(body + 14);
                if format == 0xFFFE && size >= 26 {
                    format = u16_at(body + 24); // WAVE_FORMAT_EXTENSIBLE subformat
                }
            }
            b"data" => data = Some(&bytes[body..end]),
            _ => {}
        }
        offset = body + size + (size & 1);
    }
    let data = data.context("WAV has no data chunk")?;
    if channels == 0 || rate == 0 {
        bail!("WAV has no fmt chunk");
    }
    let frame_values: Vec<f32> = match (format, bits) {
        (1, 16) => data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0)
            .collect(),
        (1, 24) => data
            .chunks_exact(3)
            .map(|b| (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0)
            .collect(),
        (1, 32) => data
            .chunks_exact(4)
            .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0)
            .collect(),
        (3, 32) => data
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect(),
        _ => bail!("unsupported WAV format {format} with {bits} bits"),
    };
    let mono: Vec<f32> = frame_values
        .chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect();
    if rate == 16_000 {
        return Ok(mono);
    }
    // Linear interpolation is enough for a test tool.
    let ratio = rate as f64 / 16_000.0;
    let count = (mono.len() as f64 / ratio) as usize;
    Ok((0..count)
        .map(|i| {
            let position = i as f64 * ratio;
            let index = position as usize;
            let fraction = (position - index as f64) as f32;
            let a = mono[index];
            let b = *mono.get(index + 1).unwrap_or(&a);
            a + (b - a) * fraction
        })
        .collect())
}

struct Memory {
    working: f64,
    private: f64,
    peak_working: f64,
    peak_private: f64,
}

#[cfg(windows)]
fn memory() -> Option<Memory> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) }.ok()?;
    let mb = |bytes: usize| bytes as f64 / 1e6;
    Some(Memory {
        working: mb(counters.WorkingSetSize),
        private: mb(counters.PagefileUsage),
        peak_working: mb(counters.PeakWorkingSetSize),
        peak_private: mb(counters.PeakPagefileUsage),
    })
}

#[cfg(not(windows))]
fn memory() -> Option<Memory> {
    None
}

struct StderrLogger;
static LOGGER: StderrLogger = StderrLogger;
static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with("whisprgo")
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!(
                "[{:8.3}s {:5}] {}",
                START.elapsed().as_secs_f64(),
                record.level(),
                record.args()
            );
        }
    }

    fn flush(&self) {}
}
