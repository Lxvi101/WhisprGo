//! Notification-area icon and menu: status, mode, the three latest
//! dictations (click to copy), Settings, and Quit. Left click opens Settings.

use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AsyncApp, BorrowAppContext as _, Global};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use whisprgo_core::DictationMode;

use crate::engine::{Activity, EngineGlobal};

const RECENT_COUNT: usize = 3;

enum TrayMessage {
    OpenSettings,
    Menu(String),
}

pub struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    modes: Vec<(DictationMode, CheckMenuItem)>,
    recent: Vec<MenuItem>,
    recent_texts: Vec<String>,
    last_visual: Option<(bool, bool)>,
}

impl Global for Tray {}

impl Tray {
    pub fn install(cx: &mut App) -> anyhow::Result<()> {
        let menu = Menu::new();
        let status = MenuItem::with_id("status", "WhisprGo", false, None);
        menu.append(&status)?;
        menu.append(&PredefinedMenuItem::separator())?;
        let mut modes = Vec::new();
        for mode in DictationMode::ALL {
            let item = CheckMenuItem::with_id(
                format!("mode.{}", mode.raw_value()),
                format!("{} Mode", mode.title()),
                true,
                false,
                None,
            );
            menu.append(&item)?;
            modes.push((mode, item));
        }
        menu.append(&PredefinedMenuItem::separator())?;
        let mut recent = Vec::new();
        for index in 0..RECENT_COUNT {
            let item = MenuItem::with_id(format!("recent.{index}"), "", false, None);
            menu.append(&item)?;
            recent.push(item);
        }
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&MenuItem::with_id(
            "paste-last",
            "Paste Last Dictation",
            true,
            None,
        ))?;
        menu.append(&MenuItem::with_id("settings", "Settings…", true, None))?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&MenuItem::with_id("quit", "Quit WhisprGo", true, None))?;

        let icon = TrayIconBuilder::new()
            .with_id("whisprgo")
            .with_tooltip("WhisprGo")
            .with_icon(tray_glyph(false, crate::win::taskbar_uses_light_theme()))
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;

        let (tx, mut rx) = mpsc::unbounded::<TrayMessage>();
        let click_tx = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = click_tx.unbounded_send(TrayMessage::OpenSettings);
            }
        }));
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let _ = tx.unbounded_send(TrayMessage::Menu(event.id.0.clone()));
        }));

        cx.set_global(Tray {
            icon,
            status,
            modes,
            recent,
            recent_texts: Vec::new(),
            last_visual: None,
        });

        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Some(message) = rx.next().await {
                cx.update(|cx| handle(message, cx));
            }
        })
        .detach();

        let engine = EngineGlobal::engine(cx);
        cx.observe(&engine, |_, cx| Tray::refresh(cx)).detach();
        Tray::refresh(cx);
        Ok(())
    }

    pub fn refresh(cx: &mut App) {
        if !cx.has_global::<Tray>() {
            return;
        }
        let engine = EngineGlobal::engine(cx);
        let (title, detail, mode, recording, recent) = {
            let engine = engine.read(cx);
            let recent: Vec<String> = engine
                .history
                .entries()
                .into_iter()
                .filter(|entry| !entry.transcript.is_empty())
                .take(RECENT_COUNT)
                .map(|entry| entry.transcript)
                .collect();
            (
                engine.state_title(),
                engine.state_detail(),
                engine.dictation_mode(),
                engine.activity == Activity::Recording,
                recent,
            )
        };
        cx.update_global::<Tray, _>(|tray, _| {
            tray.status.set_text(format!("{title} · {detail}"));
            let _ = tray.icon.set_tooltip(Some(format!("WhisprGo — {title}")));
            for (item_mode, item) in &tray.modes {
                item.set_checked(*item_mode == mode);
            }
            for (index, item) in tray.recent.iter().enumerate() {
                match recent.get(index) {
                    Some(text) => {
                        item.set_text(menu_label(text));
                        item.set_enabled(true);
                    }
                    None if index == 0 => {
                        item.set_text("No dictations yet");
                        item.set_enabled(false);
                    }
                    None => {
                        item.set_text("");
                        item.set_enabled(false);
                    }
                }
            }
            tray.recent_texts = recent;
            let light = crate::win::taskbar_uses_light_theme();
            if tray.last_visual != Some((recording, light)) {
                tray.last_visual = Some((recording, light));
                let _ = tray.icon.set_icon(Some(tray_glyph(recording, light)));
            }
        });
    }
}

fn handle(message: TrayMessage, cx: &mut App) {
    let engine = EngineGlobal::engine(cx);
    match message {
        TrayMessage::OpenSettings => crate::ui::settings::open(cx),
        TrayMessage::Menu(id) => match id.as_str() {
            "settings" => crate::ui::settings::open(cx),
            "quit" => crate::quit(cx),
            "paste-last" => engine.update(cx, |engine, cx| engine.paste_last_dictation(cx)),
            other => {
                if let Some(raw) = other.strip_prefix("mode.") {
                    if let Some(mode) = DictationMode::parse(raw) {
                        engine.update(cx, |engine, cx| engine.set_dictation_mode(mode, cx));
                    }
                } else if let Some(index) = other
                    .strip_prefix("recent.")
                    .and_then(|i| i.parse::<usize>().ok())
                {
                    let text = cx.global::<Tray>().recent_texts.get(index).cloned();
                    if let Some(text) = text {
                        engine.update(cx, |engine, cx| engine.copy_history_transcript(text, cx));
                    }
                }
            }
        },
    }
    Tray::refresh(cx);
}

fn menu_label(text: &str) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut label: String = single_line.chars().take(48).collect();
    if single_line.chars().count() > 48 {
        label.push('…');
    }
    // `&` marks a mnemonic in Win32 menus.
    label.replace('&', "&&")
}

/// The brand mark (voice dot + caret) drawn at 32×32 with analytic
/// anti-aliasing: white on dark taskbars, black on light ones. While
/// recording the dot turns red.
fn tray_glyph(recording: bool, light_taskbar: bool) -> Icon {
    const SIZE: usize = 32;
    let ink: [u8; 3] = if light_taskbar {
        [0, 0, 0]
    } else {
        [255, 255, 255]
    };
    let red: [u8; 3] = [235, 64, 52];
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    // Mark geometry from Assets/WhisprGoMark.svg (430.5 × 318), scaled to fit 28 px wide.
    let scale = 28.0 / 430.5;
    let offset_x = 2.0;
    let offset_y = (SIZE as f32 - 318.0 * scale) / 2.0;
    let (cx, cy, r) = (
        offset_x + 126.0 * scale,
        offset_y + 159.0 * scale,
        126.0 * scale,
    );
    let (bx, by, bw, bh) = (
        offset_x + 385.5 * scale,
        offset_y,
        45.0 * scale,
        318.0 * scale,
    );
    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut coverage_dot = 0.0f32;
            let mut coverage_bar = 0.0f32;
            // 4×4 supersampling.
            for sy in 0..4 {
                for sx in 0..4 {
                    let px = x as f32 + (sx as f32 + 0.5) / 4.0;
                    let py = y as f32 + (sy as f32 + 0.5) / 4.0;
                    if (px - cx).powi(2) + (py - cy).powi(2) <= r * r {
                        coverage_dot += 1.0 / 16.0;
                    }
                    let radius = bw / 2.0;
                    let inside_bar =
                        if px >= bx && px <= bx + bw && py >= by + radius && py <= by + bh - radius
                        {
                            true
                        } else {
                            let ccx = bx + radius;
                            let ccy = if py < by + radius {
                                by + radius
                            } else {
                                by + bh - radius
                            };
                            (px - ccx).powi(2) + (py - ccy).powi(2) <= radius * radius
                        };
                    if inside_bar {
                        coverage_bar += 1.0 / 16.0;
                    }
                }
            }
            let index = (y * SIZE + x) * 4;
            let (color, alpha) = if coverage_dot > 0.0 {
                (if recording { red } else { ink }, coverage_dot)
            } else {
                (ink, coverage_bar)
            };
            rgba[index..index + 3].copy_from_slice(&color);
            rgba[index + 3] = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).expect("valid tray icon")
}
