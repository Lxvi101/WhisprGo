//! Installs the global shortcut hook with the default configuration and
//! prints every event.
//!
//! ```text
//! cargo run -p whisprgo-input --example hotkeys -- [seconds] [--record]
//! ```
//!
//! Defaults: hold Numpad 0 to talk (Ctrl while holding promotes), Ctrl +
//! Numpad 0 toggles, double-tap Right Shift switches mode, Right Ctrl + Right
//! Shift cycles the profile, Ctrl + Alt + V pastes the last dictation.
//! `--record` first records one shortcut (as Settings → Shortcuts does).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use whisprgo_core::HotkeyConfiguration;
use whisprgo_input::HotkeyMonitor;

fn main() -> anyhow::Result<()> {
    let mut seconds = 10u64;
    let mut record = false;
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--record" => record = true,
            value => seconds = value.parse()?,
        }
    }

    let configuration = HotkeyConfiguration::default();
    for (action, shortcut) in configuration.iter() {
        println!("{:<24} {}", action.title(), shortcut.display_text());
    }

    let started = Instant::now();
    let monitor = HotkeyMonitor::start(configuration, move |event| {
        println!("{:>7.3}s  {event:?}", started.elapsed().as_secs_f64());
    })?;
    println!("hook installed; listening for {seconds} s");

    if record {
        let (tx, rx) = mpsc::channel();
        monitor.record_shortcut(move |result| {
            let _ = tx.send(result);
        });
        println!("recording: press a shortcut (Esc cancels)");
        match rx.recv_timeout(Duration::from_secs(seconds)) {
            Ok(result) => println!("recorded: {result:?}"),
            Err(_) => {
                monitor.cancel_recording();
                println!("recording timed out");
            }
        }
    }

    std::thread::sleep(Duration::from_secs(seconds));
    drop(monitor);
    println!("hook removed");
    Ok(())
}
