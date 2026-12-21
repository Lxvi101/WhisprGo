//! Lists capture routes, records from the selected one and exercises the
//! keep-active mode.
//!
//! ```text
//! cargo run -p whisprgo-audio --example record -- [--route <endpoint id>] [--seconds 3] [--out file.wav]
//! ```
//!
//! `WHISPRGO_LOG=trace` shows per-packet details; set
//! `WHISPRGO_AUDIO_FORCE_MIX_FORMAT=1` to test the mix-format + resampler path.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use whisprgo_audio::{AudioCapture, DeviceWatcher, Recording, devices, wav};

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
    let level = match std::env::var("WHISPRGO_LOG").as_deref() {
        Ok("trace") => log::LevelFilter::Trace,
        Ok("debug") => log::LevelFilter::Debug,
        _ => log::LevelFilter::Info,
    };
    log::set_logger(&StderrLogger)
        .map(|()| log::set_max_level(level))
        .ok();

    let mut route_arg = None;
    let mut stress = false;
    let mut seconds = 3.0f64;
    let mut out = std::env::temp_dir().join("whisprgo-record.wav");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--route" => route_arg = args.next(),
            "--stress" => stress = true,
            "--seconds" => seconds = args.next().context("--seconds N")?.parse()?,
            "--out" => out = PathBuf::from(args.next().context("--out PATH")?),
            other => bail!("unknown argument {other}"),
        }
    }

    let watcher = DeviceWatcher::start(|| println!("  (device change notification)"))?;

    let t = Instant::now();
    let routes = devices::list_input_routes();
    println!(
        "{} active capture routes ({} ms):",
        routes.len(),
        t.elapsed().as_millis()
    );
    for r in &routes {
        println!(
            "  {} {:<48} {:<10} {}",
            if r.is_default { "*" } else { " " },
            r.name,
            r.transport.label(),
            r.id
        );
    }
    let route = devices::select_route(&routes, route_arg.as_deref(), &BTreeMap::new())
        .context("No safe (non-Bluetooth) microphone is available.")?;
    println!("selected: {} [{}]\n", route.name, route.transport.label());

    let capture = AudioCapture::new();
    let meter = capture.level();

    // 1. Default (privacy) mode: open on start, release on stop.
    println!("== cold start, {seconds} s, stop(false)");
    let t = Instant::now();
    capture.start(Some(&route.id))?;
    println!(
        "start() took {:.1} ms; stream: {}",
        ms(t),
        capture.stream_description().unwrap_or_default()
    );
    let recording_since = Instant::now();
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(500));
        println!(
            "  recorded {:>5.2} s  level {:.3}  quiet {:>5.2} s",
            capture.recorded_duration().as_secs_f64(),
            meter.get(),
            capture.quiet_duration().as_secs_f64()
        );
    }
    let snapshot = capture.snapshot(Duration::from_secs(1));
    let wall = recording_since.elapsed();
    let t = Instant::now();
    let recording = capture.stop(false);
    println!("stop(false) took {:.1} ms", ms(t));
    report(&recording);
    check_length(&recording, wall)?;
    ensure!(
        snapshot.len() == 16_000 || (seconds < 1.5 && snapshot.len() <= 16_000),
        "snapshot(1 s) returned {} samples",
        snapshot.len()
    );
    ensure!(
        !capture.is_stream_open(),
        "stream should be released after stop(false)"
    );
    ensure!(recording.integrity_issue.is_none(), "integrity issue");
    wav::write_file(&out, &recording.samples, whisprgo_audio::SAMPLE_RATE)?;
    let reread = wav::read_file(&out)?;
    println!(
        "wrote {} ({} samples read back)\n",
        out.display(),
        reread.len()
    );
    ensure!(reread.len() == recording.samples.len());
    capture.recycle(recording.samples);

    // 2. Keep-active mode.
    println!("== keep-active: activate -> start -> stop(true) -> start -> stop(false)");
    let t = Instant::now();
    capture.activate(Some(&route.id))?;
    println!(
        "activate() took {:.1} ms, open on {:?}",
        ms(t),
        capture.open_route_id()
    );
    ensure!(capture.is_stream_open() && !capture.is_recording());
    std::thread::sleep(Duration::from_millis(700));
    ensure!(
        meter.get() == 0.0,
        "idle gate must keep the meter untouched"
    );

    let t = Instant::now();
    capture.start(Some(&route.id))?;
    println!("warm start() took {:.3} ms", ms(t));
    let since = Instant::now();
    std::thread::sleep(Duration::from_millis(1_500));
    let wall = since.elapsed();
    let recording = capture.stop(true);
    report(&recording);
    check_length(&recording, wall)?;
    ensure!(
        capture.is_stream_open(),
        "stream should stay open after stop(true)"
    );
    ensure!(recording.integrity_issue.is_none(), "integrity issue");
    capture.recycle(recording.samples);

    std::thread::sleep(Duration::from_millis(500));
    let t = Instant::now();
    capture.start(Some(&route.id))?;
    println!("warm start() took {:.3} ms", ms(t));
    let since = Instant::now();
    std::thread::sleep(Duration::from_millis(1_500));
    let wall = since.elapsed();
    let recording = capture.stop(false);
    report(&recording);
    check_length(&recording, wall)?;
    ensure!(
        !capture.is_stream_open(),
        "stream should be released after stop(false)"
    );
    ensure!(recording.integrity_issue.is_none(), "integrity issue");

    // 3. Windows default endpoint, then a route switch while open.
    println!("\n== default endpoint (None), then reopen on the selected route");
    match capture.activate(None) {
        Ok(()) => {
            println!("default endpoint open on {:?}", capture.open_route_id());
            capture.start(Some(&route.id))?;
            println!("start(Some(selected)) uses {:?}", capture.open_route_id());
            ensure!(capture.open_route_id().as_deref() == Some(route.id.as_str()));
            std::thread::sleep(Duration::from_millis(600));
            report(&capture.stop(false));
        }
        Err(error) => println!("default endpoint unavailable: {error}"),
    }

    // 4. A very short tap is an empty recording, not an integrity issue.
    capture.start(Some(&route.id))?;
    let recording = capture.stop(false);
    println!(
        "instant tap: {} samples, issue {:?}",
        recording.samples.len(),
        recording.integrity_issue
    );
    ensure!(recording.integrity_issue.is_none());

    if stress {
        stress_cycles(&capture, &routes)?;
    }

    capture.shutdown();
    drop(watcher);
    println!("\nall checks passed");
    Ok(())
}

/// Rapid start/stop cycles alternating between every non-Bluetooth route,
/// releasing the device each time (teardown runs detached in the background).
fn stress_cycles(
    capture: &AudioCapture,
    routes: &[whisprgo_audio::AudioInputRoute],
) -> anyhow::Result<()> {
    let ids: Vec<&str> = routes
        .iter()
        .filter(|r| !r.is_bluetooth())
        .map(|r| r.id.as_str())
        .collect();
    println!("\n== stress: 24 cycles over {} routes", ids.len());
    let mut worst = 0.0f64;
    for i in 0..24 {
        let id = ids[i % ids.len()];
        capture.start(Some(id))?;
        let since = Instant::now();
        std::thread::sleep(Duration::from_millis(250));
        let wall = since.elapsed();
        let keep = i % 3 == 0;
        let recording = capture.stop(keep);
        ensure!(
            recording.integrity_issue.is_none(),
            "cycle {i}: {:?}",
            recording.integrity_issue
        );
        let error = (recording.samples.len() as f64 - wall.as_secs_f64() * 16_000.0).abs();
        worst = worst.max(error);
        ensure!(
            error < 800.0,
            "cycle {i}: {} samples for {:?}",
            recording.samples.len(),
            wall
        );
        capture.recycle(recording.samples);
    }
    println!("stress ok: worst sample-count error {worst:.0} samples");
    Ok(())
}

/// The recording must cover the wall time between start and stop (within one
/// 10 ms device period plus scheduling jitter).
fn check_length(recording: &Recording, wall: Duration) -> anyhow::Result<()> {
    let expected = wall.as_secs_f64() * 16_000.0;
    let got = recording.samples.len() as f64;
    println!(
        "  wall {:.3} s -> expected ~{expected:.0} samples, got {got}",
        wall.as_secs_f64()
    );
    ensure!(
        (got - expected).abs() < 0.05 * 16_000.0,
        "sample count does not match wall time"
    );
    Ok(())
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1_000.0
}

fn report(r: &Recording) {
    println!(
        "  samples {}  duration {:.3} s  rms {:.5}  truncated {}  integrity {:?}",
        r.samples.len(),
        r.duration.as_secs_f64(),
        r.rms,
        r.was_truncated,
        r.integrity_issue
    );
}
