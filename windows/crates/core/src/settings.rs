//! Persisted user settings (`%APPDATA%\WhisprGo\settings.json`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::catalog::ModelCatalog;
use crate::hotkey::HotkeyConfiguration;
use crate::mode::{DictationMode, ProModeEngine};

/// How dictated text reaches the focused app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InsertionMethod {
    /// Put the text on the clipboard, press Ctrl+V in the app the dictation
    /// started in, then restore the previous clipboard.
    #[default]
    Paste,
    /// Type the text as Unicode keystrokes. Slower for long text, but works in
    /// apps that block paste and leaves the clipboard untouched.
    Type,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub selected_model_id: String,
    pub append_trailing_space: bool,
    pub keep_microphone_active: bool,
    /// Explicitly allowed microphones by stable WASAPI endpoint ID, with the
    /// last seen friendly name. Bluetooth inputs are ignored unless listed here.
    pub allowed_microphones: BTreeMap<String, String>,
    /// A microphone the user pinned. `None` follows the Windows default input
    /// (unless that is a Bluetooth headset).
    pub preferred_microphone_id: Option<String>,
    pub dictation_mode: DictationMode,
    pub pro_mode_engine: ProModeEngine,
    pub pro_context_enabled: bool,
    pub prepare_pro_during_recording: bool,
    pub insertion_method: InsertionMethod,
    pub hotkeys: HotkeyConfiguration,
    pub launch_at_login: bool,
    pub show_startup_animation: bool,
    pub check_for_updates: bool,
    pub skipped_update_version: Option<String>,
    /// Overlay position: bottom-center of the active monitor by default.
    pub overlay_position: OverlayPosition,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OverlayPosition {
    #[default]
    BottomCenter,
    TopCenter,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            selected_model_id: ModelCatalog::DEFAULT_MODEL_ID.to_string(),
            append_trailing_space: true,
            keep_microphone_active: false,
            allowed_microphones: BTreeMap::new(),
            preferred_microphone_id: None,
            dictation_mode: DictationMode::Fast,
            pro_mode_engine: ProModeEngine::Instruct,
            pro_context_enabled: true,
            prepare_pro_during_recording: true,
            insertion_method: InsertionMethod::Paste,
            hotkeys: HotkeyConfiguration::default(),
            launch_at_login: false,
            show_startup_animation: true,
            check_for_updates: true,
            skipped_update_version: None,
            overlay_position: OverlayPosition::BottomCenter,
        }
    }
}

impl Settings {
    /// Loads settings, falling back to defaults for a missing or unreadable file.
    /// Unknown model IDs fall back to the default model.
    pub fn load() -> Self {
        let path = crate::paths::settings_file();
        let mut settings = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Settings>(&bytes).unwrap_or_else(|error| {
                log::warn!(
                    "Settings at {} are unreadable, using defaults: {error}",
                    path.display()
                );
                Settings::default()
            }),
            Err(_) => Settings::default(),
        };
        if ModelCatalog::exact(&settings.selected_model_id).is_none() {
            settings.selected_model_id = ModelCatalog::DEFAULT_MODEL_ID.to_string();
        }
        settings
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        crate::paths::write_atomic(&crate::paths::settings_file(), &json)?;
        Ok(())
    }

    pub fn selected_model(&self) -> &'static crate::TranscriptionModel {
        ModelCatalog::model(&self.selected_model_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_json_keeps_defaults() {
        let settings: Settings = serde_json::from_str(r#"{"appendTrailingSpace": false}"#).unwrap();
        assert!(!settings.append_trailing_space);
        assert_eq!(settings.selected_model_id, ModelCatalog::DEFAULT_MODEL_ID);
        assert_eq!(settings.hotkeys, HotkeyConfiguration::default());
    }
}
