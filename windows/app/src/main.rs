//! WhisprGo for Windows: hold a shortcut (Num 0 by default), speak, release,
//! and the text appears where you were typing.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod engine;
mod history;
mod logging;
mod single_instance;
mod ui;
mod win;

use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, QuitMode};
use gpui_platform::application;

use crate::engine::{DictationEngine, EngineGlobal};
use crate::single_instance::Acquired;
use crate::ui::overlay::Overlay;
use crate::ui::tray::Tray;

fn main() {
    logging::init();
    let background = std::env::args().any(|arg| arg == "--background");
    let instance = match single_instance::acquire() {
        Acquired::First(guard) => guard,
        Acquired::AlreadyRunning => {
            log::info!("WhisprGo is already running; asked it to show Settings");
            return;
        }
    };
    let first_launch = !whisprgo_core::paths::settings_file().exists();
    log::info!(
        "WhisprGo {} starting (background: {background})",
        whisprgo_core::APP_VERSION
    );

    application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            cx.set_quit_mode(QuitMode::Explicit);

            let engine = cx.new(DictationEngine::new);
            cx.set_global(EngineGlobal(engine.clone()));
            if first_launch {
                // Persist defaults so later launches start quietly.
                engine.update(cx, |engine, cx| engine.update_settings(cx, |_| {}));
            }
            Overlay::install(engine.read(cx).level(), cx);
            engine.update(cx, |engine, cx| engine.start(cx));
            if let Err(error) = Tray::install(cx) {
                log::error!("Tray icon unavailable: {error:#}");
            }
            autostart::refresh_if_enabled();

            // A second launch asks this instance to show Settings.
            let (activate_tx, mut activate_rx) = mpsc::unbounded::<()>();
            instance.listen(move || {
                let _ = activate_tx.unbounded_send(());
            });
            cx.spawn(async move |cx| {
                while activate_rx.next().await.is_some() {
                    cx.update(ui::settings::open);
                }
            })
            .detach();

            if first_launch || !background {
                ui::settings::open(cx);
            }

            // Keep the instance guard alive for the app's lifetime.
            let instance = std::sync::Arc::new(instance);
            cx.on_app_quit(move |_| {
                let _keep = instance.clone();
                async {}
            })
            .detach();
        });
}

/// Stops dictation, closes the microphone and hook, and exits.
pub fn quit(cx: &mut App) {
    log::info!("Quitting");
    if let Some(engine) = cx.try_global::<EngineGlobal>().map(|g| g.0.clone()) {
        engine.update(cx, |engine, _| engine.shutdown());
    }
    cx.quit();
}
