//! Checks text delivery end to end against the `test_editor` example:
//! paste, then typing, then reads the editor's text back.
//!
//! ```text
//! cargo build -p whisprgo-input --examples
//! cargo run -p whisprgo-input --example deliver_check
//! ```

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use whisprgo_core::InsertionMethod;
use whisprgo_input::inject::{capture_target, deliver};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_GETTEXT, WM_GETTEXTLENGTH};

fn editor_text(edit: HWND) -> String {
    unsafe {
        let length = SendMessageW(edit, WM_GETTEXTLENGTH, None, None).0 as usize;
        let mut buffer = vec![0u16; length + 1];
        let copied = SendMessageW(
            edit,
            WM_GETTEXT,
            Some(WPARAM(buffer.len())),
            Some(LPARAM(buffer.as_mut_ptr() as isize)),
        )
        .0;
        String::from_utf16_lossy(&buffer[..copied as usize])
    }
}

fn main() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?.with_file_name("test_editor.exe");
    let mut child = Command::new(exe)
        .args(["Deliver check", "Start: ", "7"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut edit = HWND::default();
    for line in lines.by_ref() {
        let line = line?;
        println!("editor: {line}");
        if let Some(value) = line.strip_prefix("EDIT=") {
            edit = HWND(value.trim().parse::<isize>()? as *mut _);
        }
        if line.starts_with("FOREGROUND=") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(300));

    let target = capture_target();
    println!(
        "target: {:?}",
        target
            .as_ref()
            .map(|t| (&t.app_name, &t.executable, t.blocked_by_elevation))
    );
    let pasted = deliver("pasted Grüße 👋 ", target.as_ref(), InsertionMethod::Paste);
    println!("paste: {pasted:?}");
    std::thread::sleep(Duration::from_millis(300));
    let typed = deliver("typed ünïcode ✓", target.as_ref(), InsertionMethod::Type);
    println!("type: {typed:?}");
    std::thread::sleep(Duration::from_millis(300));

    let text = editor_text(edit);
    println!("editor text: {text:?}");
    let _ = child.kill();
    anyhow::ensure!(
        text == "Start: pasted Grüße 👋 typed ünïcode ✓",
        "unexpected editor text"
    );
    println!("OK");
    Ok(())
}
