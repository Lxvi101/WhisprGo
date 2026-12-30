//! The Settings window: General, Models, Profiles, History, Accounts, About.

use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, Global, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions,
    div, prelude::FluentBuilder as _, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_component::setting::{SettingField, SettingGroup, SettingItem, SettingPage, Settings};
use gpui_component::switch::Switch;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Root, Sizable as _, Theme, ThemeMode, h_flex, v_flex,
};
use uuid::Uuid;
use whisprgo_core::catalog::ModelTier;
use whisprgo_core::hotkey::HotkeyAction;
use whisprgo_core::settings::InsertionMethod;
use whisprgo_core::{DictationMode, ModelCatalog, ProModeEngine, TranscriptionModel};

use crate::engine::{Activity, DictationEngine, EngineGlobal, ModelState};
use crate::history::{date_label, duration_label};

struct SettingsWindow(WindowHandle<Root>);
impl Global for SettingsWindow {}

/// Opens Settings, or brings the open window forward.
pub fn open(cx: &mut App) {
    if let Some(existing) = cx.try_global::<SettingsWindow>().map(|w| w.0) {
        if existing
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return;
        }
    }
    let bounds = Bounds::centered(None, size(px(880.0), px(640.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("WhisprGo Settings".into()),
            ..Default::default()
        }),
        focus: true,
        show: true,
        window_min_size: Some(size(px(640.0), px(480.0))),
        app_id: Some(whisprgo_core::APP_ID.into()),
        ..Default::default()
    };
    let task = cx.open_window(options, |window, cx| {
        let mode = if crate::win::system_uses_dark_theme() {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        Theme::change(mode, Some(window), cx);
        let view = cx.new(|cx| SettingsView::new(window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    });
    cx.spawn(async move |cx| match task.await {
        Ok(handle) => {
            cx.update(|cx| {
                cx.set_global(SettingsWindow(handle));
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            });
        }
        Err(error) => log::error!("Settings could not open: {error:#}"),
    })
    .detach();
}

pub struct SettingsView {
    engine: Entity<DictationEngine>,
    openai_key: Entity<InputState>,
    google_key: Entity<InputState>,
    profile_name: Entity<InputState>,
    profile_prompt: Entity<TextareaState>,
    loaded_profile: Option<Uuid>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let engine = EngineGlobal::engine(cx);
        let subscription = cx.observe(&engine, |_, _, cx| cx.notify());
        engine.update(cx, |engine, cx| engine.refresh_microphone_routes(cx));
        Self {
            engine,
            openai_key: cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("sk-…")),
            google_key: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("AIza…")
            }),
            profile_name: cx.new(|cx| InputState::new(window, cx).placeholder("Profile name")),
            profile_prompt: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .rows(10)
                    .placeholder("How should Pro Mode write? Names, terms, tone, formatting…")
            }),
            loaded_profile: None,
            _subscriptions: vec![subscription],
        }
    }

    /// Keeps the profile editor in sync with the selected profile.
    fn sync_profile_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (id, name, prompt) = {
            let profile = self.engine.read(cx).selected_profile();
            (profile.id, profile.name.clone(), profile.prompt.clone())
        };
        if self.loaded_profile == Some(id) {
            return;
        }
        self.loaded_profile = Some(id);
        self.profile_name
            .update(cx, |state, cx| state.set_value(name, window, cx));
        self.profile_prompt
            .update(cx, |state, cx| state.set_value(prompt, window, cx));
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_profile_editor(window, cx);
        let error = self.engine.read(cx).last_error.clone();
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .when_some(error, |this, error| {
                let engine = self.engine.clone();
                this.child(
                    h_flex()
                        .w_full()
                        .px_4()
                        .py_2()
                        .gap_3()
                        .bg(cx.theme().danger.opacity(0.12))
                        .border_b_1()
                        .border_color(cx.theme().danger.opacity(0.3))
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .text_color(cx.theme().foreground)
                                .child(error),
                        )
                        .child(
                            Button::new("dismiss-error")
                                .ghost()
                                .xsmall()
                                .label("Dismiss")
                                .on_click(move |_, _, cx| {
                                    engine.update(cx, |engine, cx| {
                                        engine.last_error = None;
                                        cx.notify();
                                    })
                                }),
                        ),
                )
            })
            .child(
                div().flex_1().min_h_0().child(
                    Settings::new("whisprgo-settings")
                        .sidebar_width(px(190.0))
                        .searchable(false)
                        .pages(vec![
                            general_page(),
                            models_page(),
                            profiles_page(self.profile_name.clone(), self.profile_prompt.clone()),
                            history_page(),
                            accounts_page(self.openai_key.clone(), self.google_key.clone()),
                            about_page(),
                        ]),
                ),
            )
    }
}

fn engine(cx: &App) -> Entity<DictationEngine> {
    EngineGlobal::engine(cx)
}

fn icon(name: &str) -> Icon {
    Icon::empty().path(format!("icons/{name}.svg"))
}

fn muted(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

// MARK: General

fn general_page() -> SettingPage {
    SettingPage::new("General")
        .icon(icon("settings"))
        .description("Dictation, shortcuts, microphone, and startup")
        .groups(vec![
            dictation_group(),
            shortcuts_group(),
            microphone_group(),
            system_group(),
        ])
}

fn dictation_group() -> SettingGroup {
    let modes: Vec<(SharedString, SharedString)> = DictationMode::ALL
        .iter()
        .map(|m| (m.raw_value().into(), format!("{} Mode", m.title()).into()))
        .collect();
    let engines: Vec<(SharedString, SharedString)> = ProModeEngine::ALL
        .iter()
        .map(|e| (format!("{e:?}").into(), e.title().into()))
        .collect();
    SettingGroup::new()
        .title("Dictation")
        .item(SettingItem::render(|_, _, cx| status_card(cx)))
        .item(
            SettingItem::new(
                "Mode",
                SettingField::dropdown(
                    modes,
                    |cx| engine(cx).read(cx).dictation_mode().raw_value().into(),
                    |value, cx| {
                        if let Some(mode) = DictationMode::parse(&value) {
                            engine(cx).update(cx, |engine, cx| engine.set_dictation_mode(mode, cx));
                        }
                    },
                ),
            )
            .description("Double-tap Right Shift to cycle Fast → Pro → ChatGPT."),
        )
        .item(
            SettingItem::new(
                "Pro engine",
                SettingField::dropdown(
                    engines,
                    |cx| format!("{:?}", engine(cx).read(cx).pro_mode_engine()).into(),
                    |value, cx| {
                        let choice = ProModeEngine::ALL.into_iter().find(|e| format!("{e:?}") == value.as_ref());
                        if let Some(choice) = choice {
                            engine(cx).update(cx, |engine, cx| engine.set_pro_mode_engine(choice, cx));
                        }
                    },
                ),
            )
            .description("Instruct Pro: selected model + GPT-5.6 Luna cleanup (OpenAI key). Gemini 3.5 Transcribe: one pass with vocabulary hints (Google key)."),
        )
        .item(
            SettingItem::new(
                "Use nearby text as context",
                SettingField::switch(
                    |cx| engine(cx).read(cx).settings.pro_context_enabled,
                    |value, cx| engine(cx).update(cx, |engine, cx| engine.update_settings(cx, |s| s.pro_context_enabled = value)),
                ),
            )
            .description("Pro Mode reads a bounded amount of text around the cursor with UI Automation to spell names and match the style. Password fields are never read."),
        )
        .item(
            SettingItem::new(
                "Prepare Pro during pauses",
                SettingField::switch(
                    |cx| engine(cx).read(cx).settings.prepare_pro_during_recording,
                    |value, cx| engine(cx).update(cx, |engine, cx| engine.update_settings(cx, |s| s.prepare_pro_during_recording = value)),
                ),
            )
            .description("With Parakeet, starts cleanup while you speak to reduce the wait after release. May send up to three extra draft transcripts and enabled context to OpenAI in the first 30 seconds, including recordings you later cancel."),
        )
        .item(
            SettingItem::new(
                "Insert text by",
                SettingField::dropdown(
                    vec![("paste".into(), "Pasting (Ctrl+V)".into()), ("type".into(), "Typing keystrokes".into())],
                    |cx| match engine(cx).read(cx).settings.insertion_method {
                        InsertionMethod::Paste => "paste".into(),
                        InsertionMethod::Type => "type".into(),
                    },
                    |value, cx| {
                        let method = if value.as_ref() == "type" { InsertionMethod::Type } else { InsertionMethod::Paste };
                        engine(cx).update(cx, |engine, cx| engine.update_settings(cx, |s| s.insertion_method = method));
                    },
                ),
            )
            .description("Pasting is instant and restores your clipboard afterwards. Typing works in apps that block paste."),
        )
        .item(SettingItem::new(
            "Add a space after dictation",
            SettingField::switch(
                |cx| engine(cx).read(cx).settings.append_trailing_space,
                |value, cx| engine(cx).update(cx, |engine, cx| engine.update_settings(cx, |s| s.append_trailing_space = value)),
            ),
        ))
}

fn status_card(cx: &mut App) -> AnyElement {
    let engine = engine(cx);
    let engine = engine.read(cx);
    let title = engine.state_title();
    let detail = engine.state_detail();
    let latency = engine.last_latency;
    let context = engine.last_context_summary.clone();
    let dot = match (engine.activity, &engine.model_state) {
        (Activity::Recording, _) => cx.theme().danger,
        (_, ModelState::Failed(_)) => cx.theme().warning,
        _ if engine.needs_provider_key() => cx.theme().warning,
        (_, ModelState::Ready) => cx.theme().success,
        _ => cx.theme().muted_foreground,
    };
    let mut details = v_flex()
        .gap_1()
        .flex_1()
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
        .child(muted(detail, cx));
    if let Some(latency) = latency {
        details = details.child(
            div()
                .id("latency")
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(format!(
                    "Last dictation: {:.0} ms",
                    latency.total.as_secs_f64() * 1000.0
                ))
                .tooltip({
                    let detail: SharedString = latency.detail().into();
                    move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(detail.clone()).build(window, cx)
                    }
                }),
        );
    }
    if let Some(context) = context {
        details = details.child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(format!("Context: {context}")),
        );
    }
    h_flex()
        .w_full()
        .gap_3()
        .p_3()
        .rounded_lg()
        .bg(cx.theme().secondary)
        .child(div().size(px(10.0)).rounded_full().bg(dot))
        .child(details)
        .into_any_element()
}

fn shortcuts_group() -> SettingGroup {
    let mut group = SettingGroup::new()
        .title("Shortcuts")
        .description("Click a shortcut, then press the new key combination. Esc cancels. Numpad keys, function keys, and mouse side buttons work without modifiers.");
    for action in HotkeyAction::ALL {
        group = group.item(
            SettingItem::new(
                action.title(),
                SettingField::render(move |_, _, cx| shortcut_button(action, cx)),
            )
            .description(action.detail()),
        );
    }
    group.item(SettingItem::render(|_, _, _| {
        h_flex().justify_end().child(
            Button::new("restore-shortcuts")
                .small()
                .label("Restore Defaults")
                .on_click(|_, _, cx| engine(cx).update(cx, |engine, cx| engine.reset_hotkeys(cx))),
        )
    }))
}

fn shortcut_button(action: HotkeyAction, cx: &mut App) -> AnyElement {
    let engine = engine(cx);
    let (recording, label) = {
        let engine = engine.read(cx);
        let recording = engine.recording_shortcut_for == Some(action);
        (
            recording,
            engine.settings.hotkeys.get(action).display_text(),
        )
    };
    Button::new(SharedString::from(format!("shortcut-{action:?}")))
        .small()
        .when(recording, |b| b.primary())
        .label(if recording {
            "Press keys…".to_string()
        } else {
            label
        })
        .on_click(move |_, _, cx| {
            engine.update(cx, |engine, cx| {
                if recording {
                    engine.cancel_recording_hotkey(cx);
                } else {
                    engine.begin_recording_hotkey(action, cx);
                }
            })
        })
        .into_any_element()
}

fn microphone_group() -> SettingGroup {
    SettingGroup::new()
        .title("Microphone")
        .item(
            SettingItem::render(|_, _, cx| {
                let engine = engine(cx);
                let routes = engine.read(cx).microphone_routes.clone();
                let preferred = engine.read(cx).settings.preferred_microphone_id.clone();
                let allowed = engine.read(cx).settings.allowed_microphones.clone();
                let current = engine.read(cx).microphone_route_description();
                let mut list = v_flex().gap_1().w_full().child(
                    h_flex()
                        .justify_between()
                        .child(v_flex().child(div().font_weight(gpui::FontWeight::MEDIUM).child("Recording from")).child(muted(current, cx)))
                        .child(Button::new("refresh-mics").small().ghost().icon(icon("refresh-cw")).label("Refresh").on_click({
                            let engine = engine.clone();
                            move |_, _, cx| engine.update(cx, |engine, cx| engine.refresh_microphone_routes(cx))
                        })),
                );
                let automatic = preferred.is_none();
                list = list.child(mic_row(
                    "mic-auto".into(),
                    "Automatic".into(),
                    "Windows default input, never a Bluetooth headset".into(),
                    automatic,
                    None,
                    cx,
                ));
                for route in routes {
                    let bluetooth = route.is_bluetooth();
                    let is_allowed = allowed.contains_key(&route.id);
                    let detail = match (bluetooth, is_allowed) {
                        (true, false) => "Bluetooth · ignored to keep headphones in high quality".to_string(),
                        (true, true) => "Bluetooth · allowed".to_string(),
                        _ => format!("{:?}{}", route.transport, if route.is_default { " · Windows default" } else { "" }),
                    };
                    let selected = preferred.as_deref() == Some(route.id.as_str());
                    let allow_toggle = bluetooth.then(|| (route.clone(), is_allowed));
                    list = list.child(mic_row(
                        format!("mic-{}", route.id).into(),
                        route.name.clone().into(),
                        detail.into(),
                        selected,
                        Some((route.id.clone(), allow_toggle)),
                        cx,
                    ));
                }
                list
            })
            .id("microphones"),
        )
        .item(
            SettingItem::new(
                "Keep microphone active between dictations",
                SettingField::switch(
                    |cx| engine(cx).read(cx).settings.keep_microphone_active,
                    |value, cx| engine(cx).update(cx, |engine, cx| engine.update_settings(cx, |s| s.keep_microphone_active = value)),
                ),
            )
            .description("Removes device start-up latency. Windows shows the microphone as in use while WhisprGo runs; idle audio is discarded immediately and never recorded."),
        )
}

fn mic_row(
    id: SharedString,
    title: SharedString,
    detail: SharedString,
    selected: bool,
    route: Option<(String, Option<(whisprgo_audio::AudioInputRoute, bool)>)>,
    cx: &mut App,
) -> AnyElement {
    let engine = engine(cx);
    let route_id = route.as_ref().map(|(id, _)| id.clone());
    let allow = route.and_then(|(_, allow)| allow);
    h_flex()
        .id(id)
        .w_full()
        .gap_3()
        .px_3()
        .py_2()
        .rounded_md()
        .cursor_pointer()
        .when(selected, |row| row.bg(cx.theme().accent))
        .hover(|row| row.bg(cx.theme().list_hover))
        .on_click({
            let engine = engine.clone();
            move |_, _, cx| {
                let route_id = route_id.clone();
                engine.update(cx, |engine, cx| {
                    engine.update_settings(cx, |s| s.preferred_microphone_id = route_id)
                })
            }
        })
        .child(
            div()
                .size(px(8.0))
                .rounded_full()
                .when(selected, |d| d.bg(cx.theme().primary)),
        )
        .child(
            v_flex().flex_1().child(div().text_sm().child(title)).child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(detail),
            ),
        )
        .when_some(allow, |row, (route, allowed)| {
            let engine = engine.clone();
            row.child(
                Switch::new(SharedString::from(format!("allow-{}", route.id)))
                    .checked(allowed)
                    .label("Allow")
                    .on_click(move |checked, _, cx| {
                        let route = route.clone();
                        engine.update(cx, |engine, cx| {
                            engine.set_microphone_allowed(&route, *checked, cx)
                        })
                    }),
            )
        })
        .into_any_element()
}

fn system_group() -> SettingGroup {
    SettingGroup::new()
        .title("System")
        .item(SettingItem::new(
            "Launch at sign-in",
            SettingField::switch(
                |cx| engine(cx).read(cx).settings.launch_at_login,
                |value, cx| {
                    engine(cx).update(cx, |engine, cx| {
                        engine.update_settings(cx, |s| s.launch_at_login = value)
                    })
                },
            ),
        ))
        .item(SettingItem::render(|_, _, cx| {
            h_flex()
                .gap_2()
                .child(
                    Button::new("open-mic-privacy")
                        .small()
                        .label("Microphone Privacy Settings")
                        .on_click(|_, _, _| crate::win::open_uri("ms-settings:privacy-microphone")),
                )
                .child(muted("Allow desktop apps to use the microphone.", cx))
        }))
}

// MARK: Models

fn models_page() -> SettingPage {
    SettingPage::new("Models")
        .icon(icon("audio-lines"))
        .description("Transcription models for Fast Mode and Instruct Pro")
        .groups(vec![
            model_group(
                "On device",
                ModelTier::Featured,
                "Runs on this PC. Audio never leaves it.",
            ),
            model_group(
                "More on-device models",
                ModelTier::Legacy,
                "Whisper models via ONNX Runtime.",
            ),
            model_group(
                "OpenAI",
                ModelTier::Cloud,
                "Needs an OpenAI API key. Audio is uploaded after you release the shortcut.",
            ),
        ])
}

fn model_group(title: &'static str, tier: ModelTier, description: &'static str) -> SettingGroup {
    let mut group = SettingGroup::new().title(title).description(description);
    for model in ModelCatalog::tier(tier) {
        group = group.item(
            SettingItem::render(move |_, _, cx| model_row(model, cx))
                .id(SharedString::from(model.id)),
        );
    }
    group
}

fn model_row(model: &'static TranscriptionModel, cx: &mut App) -> AnyElement {
    let engine = engine(cx);
    let (selected, status, downloaded, removable, can_change, downloading, can_download) = {
        let e = engine.read(cx);
        let selected = e.settings.selected_model_id == model.id;
        let downloaded = e.is_model_downloaded(model);
        let progress = e
            .model_download
            .filter(|download| download.model_id == model.id)
            .map(|download| download.progress);
        let status: Option<String> = if let Some(progress) = progress {
            Some(format!("Downloading {:.0}%", progress * 100.0))
        } else if selected {
            Some(match &e.model_state {
                ModelState::NotDownloaded => "Not downloaded".into(),
                ModelState::Warming | ModelState::Starting => "Preparing…".into(),
                ModelState::Failed(_) => "Needs attention".into(),
                ModelState::NeedsApiKey => "API key needed".into(),
                ModelState::Ready => "In use".into(),
            })
        } else if downloaded {
            Some("Downloaded".into())
        } else {
            None
        };
        (
            selected,
            status,
            downloaded,
            e.can_remove_downloaded_model(model),
            e.can_change_model(),
            progress.is_some(),
            model.is_local() && !downloaded && e.model_download.is_none(),
        )
    };
    let mut facts = vec![model.languages.to_string(), model.speed.to_string()];
    if let Some(size) = model.size_label() {
        facts.push(size);
    }
    if let Some(h) = model.highlights {
        facts.push(format!("{:.2}% English WER", h.english_word_error_rate));
    }
    h_flex()
        .id(SharedString::from(format!("model-{}", model.id)))
        .w_full()
        .gap_3()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(if selected {
            cx.theme().primary
        } else {
            cx.theme().border
        })
        .when(can_change && !selected, |row| {
            row.cursor_pointer()
                .hover(|row| row.bg(cx.theme().list_hover))
        })
        .on_click({
            let engine = engine.clone();
            move |_, _, cx| engine.update(cx, |engine, cx| engine.select_model(model.id, cx))
        })
        .child(
            v_flex()
                .flex_1()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(model.name),
                        )
                        .when_some(model.highlights, |row, h| {
                            row.child(
                                div()
                                    .px_2()
                                    .rounded_full()
                                    .text_xs()
                                    .bg(cx.theme().secondary)
                                    .text_color(cx.theme().secondary_foreground)
                                    .child(h.tagline),
                            )
                        }),
                )
                .child(muted(model.detail, cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(facts.join(" · ")),
                ),
        )
        .when_some(status, |row, status| {
            row.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(status),
            )
        })
        .when(can_download, |row| {
            let engine = engine.clone();
            row.child(
                Button::new(SharedString::from(format!("download-{}", model.id)))
                    .small()
                    .label("Download")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |engine, cx| engine.download_model(model.id, cx))
                    }),
            )
        })
        .when(downloading, |row| {
            let engine = engine.clone();
            row.child(
                Button::new(SharedString::from(format!("cancel-{}", model.id)))
                    .small()
                    .label("Cancel")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |engine, _| engine.cancel_model_download())
                    }),
            )
        })
        .when(downloaded && removable && model.is_local(), |row| {
            let engine = engine.clone();
            row.child(
                Button::new(SharedString::from(format!("remove-{}", model.id)))
                    .xsmall()
                    .ghost()
                    .icon(icon("trash-2"))
                    .tooltip("Remove download")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |engine, cx| {
                            engine.remove_downloaded_model(model.id, cx)
                        })
                    }),
            )
        })
        .when(
            selected && matches!(engine.read(cx).model_state, ModelState::Failed(_)),
            |row| {
                let engine = engine.clone();
                row.child(Button::new("retry-model").xsmall().label("Retry").on_click(
                    move |_, _, cx| {
                        engine.update(cx, |engine, cx| engine.retry_model_preparation(cx))
                    },
                ))
            },
        )
        .into_any_element()
}

// MARK: Profiles

fn profiles_page(name: Entity<InputState>, prompt: Entity<TextareaState>) -> SettingPage {
    SettingPage::new("Profiles")
        .icon(icon("text-quote"))
        .description(
            "Instructions Pro Mode follows. Right Ctrl + Right Shift cycles profiles in Pro Mode.",
        )
        .group(
            SettingGroup::new()
                .title("Profiles")
                .item(SettingItem::render(move |_, _, cx| {
                    let engine = engine(cx);
                    let (profiles, selected) = {
                        let e = engine.read(cx);
                        (
                            e.profiles.profiles().to_vec(),
                            e.profiles.selected_profile_id(),
                        )
                    };
                    let can_remove = profiles.len() > 1;
                    let mut list = h_flex().gap_2().flex_wrap();
                    for profile in profiles {
                        let id = profile.id;
                        let engine = engine.clone();
                        list = list.child(
                            Button::new(SharedString::from(format!("profile-{id}")))
                                .small()
                                .when(id == selected, |b| b.primary())
                                .label(profile.name.clone())
                                .on_click(move |_, _, cx| {
                                    engine.update(cx, |engine, cx| {
                                        engine.update_profiles(cx, |p| p.select(id))
                                    })
                                }),
                        );
                    }
                    let add_engine = engine.clone();
                    let remove_engine = engine.clone();
                    let save_engine = engine.clone();
                    let name = name.clone();
                    let prompt_state = prompt.clone();
                    v_flex()
                        .w_full()
                        .gap_3()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(list)
                                .child(
                                    Button::new("add-profile")
                                        .small()
                                        .ghost()
                                        .icon(icon("plus"))
                                        .tooltip("New profile")
                                        .on_click(move |_, _, cx| {
                                            add_engine.update(cx, |engine, cx| {
                                                engine.update_profiles(cx, |p| {
                                                    p.create();
                                                })
                                            })
                                        }),
                                )
                                .when(can_remove, |row| {
                                    row.child(
                                        Button::new("remove-profile")
                                            .small()
                                            .ghost()
                                            .icon(icon("trash-2"))
                                            .tooltip("Delete selected profile")
                                            .on_click(move |_, _, cx| {
                                                remove_engine.update(cx, |engine, cx| {
                                                    let id = engine.profiles.selected_profile_id();
                                                    engine.update_profiles(cx, |p| p.remove(id))
                                                })
                                            }),
                                    )
                                }),
                        )
                        .child(Input::new(&name))
                        .child(Textarea::new(&prompt_state).h(px(220.0)))
                        .child(
                            h_flex().justify_end().child(
                                Button::new("save-profile")
                                    .small()
                                    .primary()
                                    .label("Save")
                                    .on_click(move |_, _, cx| {
                                        let new_name = name.read(cx).value().to_string();
                                        let new_prompt = prompt_state.read(cx).value().to_string();
                                        save_engine.update(cx, |engine, cx| {
                                            let id = engine.profiles.selected_profile_id();
                                            engine.update_profiles(cx, |p| {
                                                p.update(id, &new_name, &new_prompt)
                                            })
                                        })
                                    }),
                            ),
                        )
                })),
        )
}

// MARK: History

fn history_page() -> SettingPage {
    SettingPage::new("History")
        .icon(icon("clock"))
        .description("The latest 50 dictations, stored only on this PC")
        .group(SettingGroup::new().item(SettingItem::render(|_, _, cx| history_list(cx))))
}

fn history_list(cx: &mut App) -> AnyElement {
    let engine = engine(cx);
    let (entries, rerunning, can_rerun) = {
        let e = engine.read(cx);
        (
            e.history.entries(),
            e.rerunning_history_id,
            e.can_rerun_history(),
        )
    };
    if entries.is_empty() {
        return v_flex()
            .w_full()
            .items_center()
            .py_8()
            .gap_1()
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("No dictations yet"),
            )
            .child(muted(
                "Completed dictations appear here with their audio.",
                cx,
            ))
            .into_any_element();
    }
    let count = entries.len();
    let mut list = v_flex().w_full().gap_2().child(
        h_flex()
            .justify_between()
            .child(muted(
                format!("{count} of {}", crate::history::MAXIMUM_ENTRY_COUNT),
                cx,
            ))
            .child(
                Button::new("clear-history")
                    .small()
                    .danger()
                    .label("Clear All")
                    .on_click({
                        let engine = engine.clone();
                        move |_, _, cx| engine.read(cx).history.clear()
                    }),
            ),
    );
    for entry in entries {
        let id = entry.id;
        let transcript = entry.transcript.clone();
        let meta = format!(
            "{}  ·  {}  ·  {}{}",
            date_label(&entry.created_at),
            duration_label(entry.duration),
            entry.model_name,
            entry
                .latency
                .map(|l| format!("  ·  {:.0} ms", l * 1000.0))
                .unwrap_or_default()
        );
        let body: SharedString = if !entry.transcript.is_empty() {
            entry.transcript.clone().into()
        } else {
            entry
                .error_message
                .clone()
                .unwrap_or_else(|| "No transcript".into())
                .into()
        };
        let copy_engine = engine.clone();
        let rerun_engine = engine.clone();
        let remove_engine = engine.clone();
        let play_engine = engine.clone();
        list = list.child(
            v_flex()
                .w_full()
                .gap_1()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .text_sm()
                        .when(entry.transcript.is_empty(), |d| {
                            d.text_color(cx.theme().muted_foreground)
                        })
                        .child(body),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(meta),
                        )
                        .child(
                            Button::new(SharedString::from(format!("play-{id}")))
                                .xsmall()
                                .ghost()
                                .icon(icon("play"))
                                .tooltip("Play recording")
                                .on_click(move |_, _, cx| {
                                    if let Some(path) = play_engine.read(cx).history.audio_path(id)
                                    {
                                        crate::win::open_uri(&path.to_string_lossy());
                                    }
                                }),
                        )
                        .when(!transcript.is_empty(), |row| {
                            let transcript = transcript.clone();
                            row.child(
                                Button::new(SharedString::from(format!("copy-{id}")))
                                    .xsmall()
                                    .ghost()
                                    .icon(icon("copy"))
                                    .tooltip("Copy transcript")
                                    .on_click(move |_, _, cx| {
                                        let text = transcript.clone();
                                        copy_engine.update(cx, |engine, cx| {
                                            engine.copy_history_transcript(text, cx)
                                        })
                                    }),
                            )
                        })
                        .child(
                            Button::new(SharedString::from(format!("rerun-{id}")))
                                .xsmall()
                                .ghost()
                                .icon(icon("rotate-ccw"))
                                .loading(rerunning == Some(id))
                                .disabled(!can_rerun)
                                .tooltip("Transcribe again with the current mode and model")
                                .on_click(move |_, _, cx| {
                                    rerun_engine
                                        .update(cx, |engine, cx| engine.rerun_history_entry(id, cx))
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("delete-{id}")))
                                .xsmall()
                                .ghost()
                                .icon(icon("trash-2"))
                                .tooltip("Delete")
                                .on_click(move |_, _, cx| {
                                    remove_engine.read(cx).history.remove(id)
                                }),
                        ),
                ),
        );
    }
    list.into_any_element()
}

// MARK: Accounts

fn accounts_page(openai_key: Entity<InputState>, google_key: Entity<InputState>) -> SettingPage {
    SettingPage::new("Accounts")
        .icon(icon("circle-user"))
        .description("ChatGPT sign-in and API keys")
        .groups(vec![
            SettingGroup::new()
                .title("ChatGPT")
                .description("Sign-in opens auth.openai.com in your browser. WhisprGo keeps its own session and never reads or changes Codex CLI sign-ins. ChatGPT Mode uses a private ChatGPT endpoint, so OpenAI may change or limit it.")
                .item(SettingItem::render(|_, _, cx| chatgpt_account(cx))),
            SettingGroup::new()
                .title("Google Gemini")
                .description("Used by Gemini 3.5 Transcribe in Pro Mode.")
                .item(SettingItem::render(move |_, _, cx| {
                    let configured = engine(cx).read(cx).google_key_configured;
                    key_editor("google", google_key.clone(), configured, cx)
                })),
            SettingGroup::new()
                .title("OpenAI")
                .description("Used by Instruct Pro and the OpenAI transcription models.")
                .item(SettingItem::render(move |_, _, cx| {
                    let configured = engine(cx).read(cx).openai_key_configured;
                    key_editor("openai", openai_key.clone(), configured, cx)
                })),
            SettingGroup::new().title("Privacy").item(SettingItem::render(|_, _, cx| {
                muted(
                    "Keys and the ChatGPT sign-in are encrypted for your Windows account (DPAPI). Fast Mode with a local model stays on this PC. ChatGPT Mode uploads the recording to ChatGPT under your account; ChatGPT reports keeping uploaded dictation audio for up to 30 days. Instruct Pro sends its transcript and enabled nearby text to OpenAI. Gemini Pro uploads the recording to Google with vocabulary hints and requests deletion afterwards. WhisprGo never captures screenshots.",
                    cx,
                )
            })),
        ])
}

fn chatgpt_account(cx: &mut App) -> AnyElement {
    let engine = engine(cx);
    let (account, signing_in) = {
        let e = engine.read(cx);
        (e.chatgpt_account.clone(), e.is_signing_in_to_chatgpt)
    };
    let row = h_flex().w_full().gap_3().justify_between();
    match (account, signing_in) {
        (Some(account), _) => row
            .child(
                v_flex()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(account.email.unwrap_or_else(|| "Signed in".into())),
                    )
                    .child(muted(
                        account
                            .plan_type
                            .map(|p| format!("ChatGPT {p}"))
                            .unwrap_or_else(|| "ChatGPT".into()),
                        cx,
                    )),
            )
            .child(
                Button::new("chatgpt-sign-out")
                    .small()
                    .danger()
                    .label("Sign Out")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |engine, cx| engine.sign_out_of_chatgpt(cx))
                    }),
            ),
        (None, true) => row
            .child(muted("Finish signing in in your browser…", cx))
            .child(
                Button::new("chatgpt-cancel")
                    .small()
                    .label("Cancel")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |engine, cx| engine.cancel_chatgpt_sign_in(cx))
                    }),
            ),
        (None, false) => row
            .child(muted(
                "Use your ChatGPT plan for ChatGPT Mode. No API key needed.",
                cx,
            ))
            .child(
                Button::new("chatgpt-sign-in")
                    .small()
                    .primary()
                    .label("Sign in with ChatGPT")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |engine, cx| engine.sign_in_to_chatgpt(cx))
                    }),
            ),
    }
    .into_any_element()
}

fn key_editor(
    provider: &'static str,
    state: Entity<InputState>,
    configured: bool,
    cx: &mut App,
) -> AnyElement {
    let engine = engine(cx);
    let save_engine = engine.clone();
    let save_state = state.clone();
    h_flex()
        .w_full()
        .gap_2()
        .child(div().flex_1().child(Input::new(&state).mask_toggle()))
        .when(configured, |row| {
            row.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().success)
                    .child("Saved"),
            )
        })
        .child(
            Button::new(SharedString::from(format!("save-{provider}")))
                .small()
                .primary()
                .label("Save")
                .on_click(move |_, window, cx| {
                    let key = save_state.read(cx).value().to_string();
                    let saved = save_engine.update(cx, |engine, cx| match provider {
                        "openai" => engine.save_openai_api_key(&key, cx),
                        _ => engine.save_google_api_key(&key, cx),
                    });
                    if saved {
                        save_state.update(cx, |state, cx| state.set_value("", window, cx));
                    }
                }),
        )
        .when(configured, |row| {
            row.child(
                Button::new(SharedString::from(format!("remove-{provider}")))
                    .small()
                    .ghost()
                    .label("Remove")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |engine, cx| match provider {
                            "openai" => engine.remove_openai_api_key(cx),
                            _ => engine.remove_google_api_key(cx),
                        })
                    }),
            )
        })
        .into_any_element()
}

// MARK: About

fn about_page() -> SettingPage {
    SettingPage::new("About").icon(icon("info")).group(SettingGroup::new().item(SettingItem::render(|_, _, cx| {
        v_flex()
            .gap_2()
            .child(div().text_xl().font_weight(gpui::FontWeight::SEMIBOLD).child("WhisprGo for Windows"))
            .child(muted(format!("Version {}", whisprgo_core::APP_VERSION), cx))
            .child(muted("A minimalistic, low-latency dictation engine. Hold Num 0 to talk, release to type.", cx))
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("github").small().icon(icon("github")).label("GitHub").on_click(|_, _, _| {
                        crate::win::open_uri(&format!("https://github.com/{}", whisprgo_core::GITHUB_REPOSITORY))
                    }))
                    .child(Button::new("logs").small().ghost().label("Open Data Folder").on_click(|_, _, _| {
                        crate::win::open_uri(&whisprgo_core::paths::data_dir().to_string_lossy())
                    })),
            )
    })))
}
