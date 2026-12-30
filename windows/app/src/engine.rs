//! The dictation engine: shortcut edges → capture → transcription (Fast, Pro,
//! ChatGPT) → delivery → history. Port of the Mac app's `DictationEngine`.
//!
//! The engine is a GPUI entity on the main thread. Latency-critical work never
//! runs here: audio capture has its own thread, inference and network run on
//! the shared Tokio runtime, and delivery runs on a blocking worker.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AsyncApp, Context, Entity, Global, Task, WeakEntity};
use parking_lot::Mutex;
use uuid::Uuid;

use whisprgo_asr::{RuntimeError, TranscriptionRuntime};
use whisprgo_audio::{AudioCapture, AudioInputRoute, AudioLevel, DeviceWatcher, devices};
use whisprgo_cloud::draft::{DraftInput, ProCleanupDraft};
use whisprgo_cloud::{
    ChatGptAccount, ChatGptAuth, ChatGptTranscriber, CloudError, GeminiTranscriber,
    InstructProClient, OpenAiTranscriber, gemini_vocabulary,
};
use whisprgo_core::hotkey::HotkeyAction;
use whisprgo_core::{
    ContextSnapshot, DictationLatency, DictationMode, DictationTranscriptionResult,
    HotkeyConfiguration, HotkeyShortcut, ModelCatalog, ProModeEngine, ProProfile, ProProfileStore,
    Settings, TranscriptionBackend, TranscriptionModel, rt, secrets,
};
use whisprgo_input::hook::RecordedShortcut;
use whisprgo_input::{Delivery, HotkeyEvent, HotkeyMonitor, InsertionTarget};

use crate::history::{DictationHistory, NewEntry};
use crate::ui::overlay::{Overlay, OverlayPhase};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Recording,
    Transcribing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingMode {
    PushToTalk,
    Toggle,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelState {
    Starting,
    /// The selected on-device model is not on this PC. Nothing downloads
    /// until the user asks for it.
    NotDownloaded,
    Warming,
    Ready,
    NeedsApiKey,
    Failed(String),
}

/// The one model download in progress, independent of the selected model, so
/// dictation with another model keeps working meanwhile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelDownload {
    pub model_id: &'static str,
    pub progress: f64,
}

pub struct EngineGlobal(pub Entity<DictationEngine>);
impl Global for EngineGlobal {}

impl EngineGlobal {
    pub fn engine(cx: &App) -> Entity<DictationEngine> {
        cx.global::<EngineGlobal>().0.clone()
    }
}

/// Minimum audio worth transcribing.
const MINIMUM_DURATION: Duration = Duration::from_millis(160);
const MINIMUM_RMS: f32 = 0.0025;

/// Pro draft speculation limits (see ARCHITECTURE.md, "Prepare Pro during pauses").
const DRAFT_POLL: Duration = Duration::from_millis(200);
const DRAFT_PAUSE: Duration = Duration::from_millis(450);
const DRAFT_MAX_AUDIO: Duration = Duration::from_secs(30);
const DRAFT_MAX_ATTEMPTS: usize = 3;
const DRAFT_MIN_SPACING: Duration = Duration::from_secs(3);

pub struct DictationEngine {
    pub settings: Settings,
    pub profiles: ProProfileStore,
    pub activity: Activity,
    pub model_state: ModelState,
    pub last_latency: Option<DictationLatency>,
    pub last_error: Option<String>,
    pub last_notice: Option<String>,
    pub last_context_summary: Option<String>,
    pub openai_key_configured: bool,
    pub google_key_configured: bool,
    pub chatgpt_account: Option<ChatGptAccount>,
    pub is_signing_in_to_chatgpt: bool,
    pub microphone_routes: Vec<AudioInputRoute>,
    pub hotkey_error: Option<String>,
    /// The action whose shortcut the hook is currently recording, if any.
    pub recording_shortcut_for: Option<HotkeyAction>,
    pub rerunning_history_id: Option<Uuid>,
    /// Bumped when downloaded models change, so model lists re-read disk state.
    pub model_cache_revision: u64,
    pub model_download: Option<ModelDownload>,

    capture: Arc<AudioCapture>,
    runtime: TranscriptionRuntime,
    openai: OpenAiTranscriber,
    chatgpt_auth: ChatGptAuth,
    chatgpt: ChatGptTranscriber,
    pub history: DictationHistory,
    hotkeys: Option<HotkeyMonitor>,
    _device_watcher: Option<DeviceWatcher>,

    recording_mode: Option<RecordingMode>,
    recording_session: Option<u64>,
    next_session: u64,
    insertion_target: Option<InsertionTarget>,
    recording_context: Arc<Mutex<Option<ContextSnapshot>>>,
    pro_draft: Option<ProCleanupDraft>,
    pro_preparation: Option<tokio::task::JoinHandle<()>>,
    pending_route_change: bool,
    prepare_task: Option<Task<()>>,
    download_abort: Option<tokio::task::AbortHandle>,
    transcription_task: Option<Task<()>>,
    sign_in_task: Option<Task<()>>,
    rerun_task: Option<Task<()>>,
    last_completed_transcript: Option<String>,
}

impl DictationEngine {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = Settings::load();
        let chatgpt_auth = ChatGptAuth::new();
        let chatgpt = ChatGptTranscriber::new(chatgpt_auth.clone());

        // History notifies the engine from its worker thread.
        let (history_tx, mut history_rx) = mpsc::unbounded::<()>();
        let history = DictationHistory::open(move || {
            let _ = history_tx.unbounded_send(());
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while history_rx.next().await.is_some() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            profiles: ProProfileStore::load(),
            activity: Activity::Idle,
            model_state: ModelState::Starting,
            last_latency: None,
            last_error: None,
            last_notice: None,
            last_context_summary: None,
            openai_key_configured: secrets::openai_api_key().is_some(),
            google_key_configured: secrets::google_api_key().is_some(),
            chatgpt_account: chatgpt_auth.account(),
            is_signing_in_to_chatgpt: false,
            microphone_routes: Vec::new(),
            hotkey_error: None,
            recording_shortcut_for: None,
            rerunning_history_id: None,
            model_cache_revision: 0,
            model_download: None,
            capture: Arc::new(AudioCapture::new()),
            runtime: TranscriptionRuntime::new(),
            openai: OpenAiTranscriber::new(),
            chatgpt_auth,
            chatgpt,
            history,
            hotkeys: None,
            _device_watcher: None,
            recording_mode: None,
            recording_session: None,
            next_session: 1,
            insertion_target: None,
            recording_context: Arc::new(Mutex::new(None)),
            pro_draft: None,
            pro_preparation: None,
            pending_route_change: false,
            prepare_task: None,
            download_abort: None,
            transcription_task: None,
            sign_in_task: None,
            rerun_task: None,
            last_completed_transcript: None,
            settings,
        }
    }

    /// Installs the shortcut hook, watches microphones, and prepares the model.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.start_hotkeys(cx);
        self.refresh_microphone_routes(cx);
        self.watch_devices(cx);
        if self.settings.keep_microphone_active {
            self.activate_audio_capture();
        }
        self.prepare_selected_model(cx);
    }

    pub fn shutdown(&mut self) {
        self.hotkeys = None;
        self._device_watcher = None;
        if let Some(task) = self.pro_preparation.take() {
            task.abort();
        }
        if let Some(download) = self.download_abort.take() {
            download.abort();
        }
        self.capture.shutdown();
        self.runtime.release();
    }

    pub fn level(&self) -> Arc<AudioLevel> {
        self.capture.level()
    }

    // MARK: Derived state

    pub fn selected_model(&self) -> &'static TranscriptionModel {
        self.settings.selected_model()
    }

    pub fn dictation_mode(&self) -> DictationMode {
        self.settings.dictation_mode
    }

    pub fn pro_mode_engine(&self) -> ProModeEngine {
        self.settings.pro_mode_engine
    }

    pub fn selected_profile(&self) -> &ProProfile {
        self.profiles.selected_profile()
    }

    /// Fast Mode and Instruct Pro transcribe with the selected model. Gemini
    /// Pro and ChatGPT Mode send audio elsewhere and keep no model resident.
    fn uses_selected_transcription_model(&self) -> bool {
        match self.settings.dictation_mode {
            DictationMode::Fast => true,
            DictationMode::Pro => self.settings.pro_mode_engine == ProModeEngine::Instruct,
            DictationMode::ChatGpt => false,
        }
    }

    pub fn needs_provider_key(&self) -> bool {
        match self.settings.dictation_mode {
            DictationMode::ChatGpt => self.chatgpt_account.is_none(),
            DictationMode::Pro
                if self.settings.pro_mode_engine == ProModeEngine::GeminiTranscribe =>
            {
                !self.google_key_configured
            }
            DictationMode::Pro => !self.openai_key_configured,
            DictationMode::Fast => {
                matches!(
                    self.selected_model().backend,
                    TranscriptionBackend::OpenAi { .. }
                ) && !self.openai_key_configured
            }
        }
    }

    fn pipeline_is_ready(&self) -> bool {
        if self.uses_selected_transcription_model() {
            self.model_state == ModelState::Ready && !self.needs_provider_key()
        } else {
            !self.needs_provider_key()
        }
    }

    pub fn can_toggle(&self) -> bool {
        match self.activity {
            Activity::Recording => true,
            Activity::Idle => self.pipeline_is_ready(),
            Activity::Transcribing => false,
        }
    }

    pub fn can_change_model(&self) -> bool {
        self.activity == Activity::Idle
    }

    pub fn is_model_downloaded(&self, model: &TranscriptionModel) -> bool {
        model.is_local() && whisprgo_asr::store::is_downloaded(model)
    }

    pub fn state_title(&self) -> &'static str {
        match self.activity {
            Activity::Recording => return "Listening",
            Activity::Transcribing => return "Transcribing",
            Activity::Idle => {}
        }
        if self.needs_provider_key() {
            return match self.settings.dictation_mode {
                DictationMode::ChatGpt => "Sign in needed",
                _ => "API key needed",
            };
        }
        if !self.uses_selected_transcription_model() {
            return "Ready";
        }
        match self.model_state {
            ModelState::Starting => "Starting",
            ModelState::NotDownloaded if self.model_download.is_some() => "Downloading model",
            ModelState::NotDownloaded => "Download a model",
            ModelState::Warming => "Warming model",
            ModelState::Ready => "Ready",
            ModelState::NeedsApiKey => "API key needed",
            ModelState::Failed(_) => "Needs attention",
        }
    }

    pub fn state_detail(&self) -> String {
        match self.activity {
            Activity::Recording => {
                return if self.recording_mode == Some(RecordingMode::Toggle) {
                    format!(
                        "Press {} to stop",
                        self.settings.hotkeys.toggle_dictation.display_text()
                    )
                } else {
                    "Release to type".into()
                };
            }
            Activity::Transcribing => {
                return format!("{} Mode", self.settings.dictation_mode.title());
            }
            Activity::Idle => {}
        }
        if self.needs_provider_key() {
            return match self.settings.dictation_mode {
                DictationMode::ChatGpt => "Sign in with ChatGPT in Settings".into(),
                DictationMode::Pro
                    if self.settings.pro_mode_engine == ProModeEngine::GeminiTranscribe =>
                {
                    "Add your Google key in Settings".into()
                }
                _ => "Add your OpenAI key in Settings".into(),
            };
        }
        if let Some(error) = &self.hotkey_error {
            return error.clone();
        }
        if !self.uses_selected_transcription_model() || self.model_state == ModelState::Ready {
            return format!(
                "Hold {} to dictate · {} Mode",
                self.settings.hotkeys.push_to_talk.display_text(),
                self.settings.dictation_mode.title()
            );
        }
        match &self.model_state {
            ModelState::Starting => "Preparing WhisprGo".into(),
            ModelState::NotDownloaded => match self.model_download {
                Some(download) => format!("{:.0}% downloaded", download.progress * 100.0),
                None => "Choose one in Settings > Models".into(),
            },
            ModelState::Warming => "Optimizing for this PC".into(),
            ModelState::Ready => String::new(),
            ModelState::NeedsApiKey => "Add your OpenAI key in Settings".into(),
            ModelState::Failed(message) => message.clone(),
        }
    }

    // MARK: Hotkeys

    fn start_hotkeys(&mut self, cx: &mut Context<Self>) {
        let (tx, mut rx) = mpsc::unbounded::<HotkeyEvent>();
        // Debug builds can accept SendInput keys so automated tests can drive
        // the real hook. Release builds always ignore injected input.
        let options = whisprgo_input::HookOptions {
            accept_injected_input: cfg!(debug_assertions)
                && std::env::var_os("WHISPRGO_ACCEPT_INJECTED").is_some(),
        };
        match HotkeyMonitor::start_with_options(
            self.settings.hotkeys.clone(),
            options,
            move |event| {
                let _ = tx.unbounded_send(event);
            },
        ) {
            Ok(monitor) => {
                self.hotkeys = Some(monitor);
                self.hotkey_error = None;
            }
            Err(error) => {
                self.hotkey_error = Some(format!(
                    "The global shortcut could not be installed: {error}"
                ));
                return;
            }
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while let Some(event) = rx.next().await {
                if this
                    .update(cx, |engine, cx| engine.handle_hotkey(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn handle_hotkey(&mut self, event: HotkeyEvent, cx: &mut Context<Self>) {
        log::debug!("hotkey event {event:?} (activity {:?})", self.activity);
        self.last_error = None;
        match event {
            HotkeyEvent::PushToTalkBegan => {
                if self.activity == Activity::Idle && self.can_toggle() {
                    self.start_recording(RecordingMode::PushToTalk, cx);
                } else if self.activity == Activity::Idle {
                    self.explain_not_ready(cx);
                }
            }
            HotkeyEvent::PushToTalkEnded => {
                if self.activity == Activity::Recording
                    && self.recording_mode == Some(RecordingMode::PushToTalk)
                {
                    self.stop_and_transcribe(cx);
                }
            }
            HotkeyEvent::PushToTalkCancelled => {
                if self.activity == Activity::Recording
                    && self.recording_mode == Some(RecordingMode::PushToTalk)
                {
                    self.cancel_recording(cx);
                }
            }
            HotkeyEvent::PushToTalkPromoted => {
                if self.activity == Activity::Recording
                    && self.recording_mode == Some(RecordingMode::PushToTalk)
                {
                    self.recording_mode = Some(RecordingMode::Toggle);
                    Overlay::show(OverlayPhase::Recording { locked: true }, cx);
                } else {
                    // Push-to-talk never started, so treat the chord as a plain toggle.
                    self.toggle_dictation(cx);
                }
            }
            HotkeyEvent::Toggle => self.toggle_dictation(cx),
            HotkeyEvent::ToggleMode => {
                if self.activity != Activity::Idle {
                    return;
                }
                let next = self.settings.dictation_mode.next();
                self.set_dictation_mode(next, cx);
                let suffix = if self.needs_provider_key() {
                    if next == DictationMode::ChatGpt {
                        " · Sign in needed"
                    } else {
                        " · Key needed"
                    }
                } else if next == DictationMode::Pro
                    && self.settings.pro_mode_engine == ProModeEngine::Instruct
                    && self.model_state != ModelState::Ready
                {
                    " · Preparing model"
                } else {
                    ""
                };
                Overlay::notice(format!("{} Mode{suffix}", next.title()), cx);
            }
            HotkeyEvent::CycleProfile => {
                if self.activity != Activity::Idle
                    || self.settings.dictation_mode != DictationMode::Pro
                {
                    return;
                }
                let profile = self.profiles.select_next();
                Overlay::notice(format!("Profile · {}", profile.name), cx);
            }
            HotkeyEvent::PasteLast => self.paste_last_dictation(cx),
        }
        cx.notify();
    }

    fn explain_not_ready(&mut self, cx: &mut Context<Self>) {
        let message = if self.needs_provider_key() {
            self.state_detail()
        } else {
            match &self.model_state {
                ModelState::NotDownloaded => match self.model_download {
                    Some(download) => {
                        format!("Downloading the model · {:.0}%", download.progress * 100.0)
                    }
                    None => "Download a model in Settings first".into(),
                },
                ModelState::Warming | ModelState::Starting => "Preparing the model…".into(),
                ModelState::Failed(message) => message.clone(),
                _ => return,
            }
        };
        Overlay::notice(message, cx);
    }

    pub fn toggle_dictation(&mut self, cx: &mut Context<Self>) {
        match self.activity {
            Activity::Recording => self.stop_and_transcribe(cx),
            Activity::Idle => {
                if self.can_toggle() {
                    self.start_recording(RecordingMode::Toggle, cx);
                } else {
                    self.explain_not_ready(cx);
                }
            }
            Activity::Transcribing => {}
        }
        cx.notify();
    }

    // MARK: Recording

    fn current_route_id(&self) -> Option<String> {
        let routes = devices::list_input_routes();
        devices::select_route(
            &routes,
            self.settings.preferred_microphone_id.as_deref(),
            &self.settings.allowed_microphones,
        )
        .map(|route| route.id)
    }

    fn activate_audio_capture(&self) {
        let route = self.current_route_id();
        if let Err(error) = self.capture.activate(route.as_deref()) {
            log::warn!("Could not keep the microphone active: {error}");
        }
    }

    fn start_recording(&mut self, mode: RecordingMode, cx: &mut Context<Self>) {
        let target = whisprgo_input::inject::capture_target();
        let route = self.current_route_id();
        if route.is_none() && !self.microphone_routes.is_empty() {
            self.last_error = Some(
                "Only Bluetooth microphones are connected. Allow one in Settings → General → Microphone.".into(),
            );
            Overlay::show(OverlayPhase::Error, cx);
            Overlay::hide_after(Duration::from_millis(900), cx);
            return;
        }
        if let Err(error) = self.capture.start(route.as_deref()) {
            if !self.settings.keep_microphone_active {
                self.capture.shutdown();
            }
            self.last_error = Some(microphone_error_message(&error));
            Overlay::show(OverlayPhase::Error, cx);
            Overlay::hide_after(Duration::from_millis(900), cx);
            return;
        }
        let session = self.next_session;
        self.next_session += 1;
        self.recording_session = Some(session);
        self.insertion_target = target.clone();
        self.recording_mode = Some(mode);
        self.activity = Activity::Recording;
        *self.recording_context.lock() = None;
        Overlay::show(
            OverlayPhase::Recording {
                locked: mode == RecordingMode::Toggle,
            },
            cx,
        );

        if self.settings.dictation_mode == DictationMode::Pro {
            if self.settings.pro_context_enabled {
                self.last_context_summary = Some("Reading context…".into());
                self.read_context(session, target, cx);
            } else {
                self.last_context_summary = Some("Context is turned off".into());
            }
        }
        self.prewarm_cloud_connections();
        self.start_pro_preparation();
        cx.notify();
    }

    /// Bounded UI Automation read off the main thread; audio is already running.
    fn read_context(
        &mut self,
        session: u64,
        target: Option<InsertionTarget>,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = target else {
            self.last_context_summary = Some("No readable context found".into());
            return;
        };
        let slot = self.recording_context.clone();
        let read = rt::spawn_blocking(move || whisprgo_input::context::capture_context(&target));
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let context = read.await.ok().flatten();
            let _ = this.update(cx, |engine, cx| {
                if engine.recording_session != Some(session)
                    && engine.activity == Activity::Recording
                {
                    return;
                }
                engine.last_context_summary = Some(match &context {
                    Some(context) if context.text_character_count() > 0 => format!(
                        "{} · {} in editor + {} nearby",
                        context.application_name,
                        context.focused_text_character_count(),
                        context.nearby_text.chars().count()
                    ),
                    Some(context) => format!("{} · no readable text", context.application_name),
                    None => "No readable context found".into(),
                });
                *slot.lock() = context;
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens every connection the release will need while the user speaks.
    /// Nothing here sends audio, text, or credentials.
    fn prewarm_cloud_connections(&self) {
        if self.uses_selected_transcription_model()
            && matches!(
                self.selected_model().backend,
                TranscriptionBackend::OpenAi { .. }
            )
        {
            self.openai.prewarm();
        }
        match self.settings.dictation_mode {
            DictationMode::Fast => {}
            DictationMode::ChatGpt => {
                self.chatgpt.prewarm();
                let auth = self.chatgpt_auth.clone();
                rt::spawn(async move { auth.renew_if_needed_soon().await });
            }
            DictationMode::Pro => match self.settings.pro_mode_engine {
                ProModeEngine::Instruct => {
                    if let Ok(client) = InstructProClient::new() {
                        client.prewarm();
                    }
                }
                ProModeEngine::GeminiTranscribe => {
                    if let Ok(client) = GeminiTranscriber::new() {
                        client.prewarm();
                    }
                }
            },
        }
    }

    fn can_prepare_pro_drafts(&self) -> bool {
        self.settings.prepare_pro_during_recording
            && self.settings.dictation_mode == DictationMode::Pro
            && self.settings.pro_mode_engine == ProModeEngine::Instruct
            && self.selected_model().supports_pro_drafts()
            && self.runtime.loaded_model_id() == Some(self.selected_model().id)
    }

    /// Speculative Instruct Pro cleanup during pauses: at most three drafts in
    /// the first 30 seconds, each at least three seconds of audio apart.
    fn start_pro_preparation(&mut self) {
        self.cancel_pro_preparation();
        if !self.can_prepare_pro_drafts() {
            return;
        }
        let Ok(client) = InstructProClient::new() else {
            return;
        };
        let draft = ProCleanupDraft::new();
        self.pro_draft = Some(draft.clone());
        let capture = self.capture.clone();
        let runtime = self.runtime.clone();
        let context = self.recording_context.clone();
        let profile_prompt = self.selected_profile().prompt.clone();
        self.pro_preparation = Some(rt::spawn(async move {
            let mut attempts = 0;
            let mut last_attempt_at: Option<Duration> = None;
            loop {
                tokio::time::sleep(DRAFT_POLL).await;
                let recorded = capture.recorded_duration();
                if attempts >= DRAFT_MAX_ATTEMPTS || recorded > DRAFT_MAX_AUDIO {
                    break;
                }
                if capture.quiet_duration() < DRAFT_PAUSE {
                    continue;
                }
                if last_attempt_at.is_some_and(|at| recorded < at + DRAFT_MIN_SPACING) {
                    continue;
                }
                let samples = capture.snapshot(DRAFT_MAX_AUDIO);
                if samples.len() < (whisprgo_audio::SAMPLE_RATE as usize) / 2 {
                    continue;
                }
                attempts += 1;
                last_attempt_at = Some(recorded);
                let Ok(transcript) = runtime.transcribe(&samples).await else {
                    continue;
                };
                if transcript.trim().is_empty() {
                    continue;
                }
                let input = DraftInput {
                    transcript,
                    context: context.lock().clone(),
                    profile_prompt: profile_prompt.clone(),
                };
                let client = client.clone();
                let request = input.clone();
                draft.start(input, move || async move {
                    client
                        .polish(
                            &request.transcript,
                            request.context.as_ref(),
                            &request.profile_prompt,
                        )
                        .await
                });
            }
        }));
    }

    fn cancel_pro_preparation(&mut self) {
        if let Some(task) = self.pro_preparation.take() {
            task.abort();
        }
        if let Some(draft) = self.pro_draft.take() {
            draft.cancel();
        }
    }

    fn cancel_recording(&mut self, cx: &mut Context<Self>) {
        self.cancel_pro_preparation();
        let _ = self.capture.stop(self.settings.keep_microphone_active);
        self.apply_pending_route_change();
        self.recording_mode = None;
        self.recording_session = None;
        self.insertion_target = None;
        *self.recording_context.lock() = None;
        self.activity = Activity::Idle;
        Overlay::hide_after(Duration::ZERO, cx);
        cx.notify();
    }

    fn stop_and_transcribe(&mut self, cx: &mut Context<Self>) {
        let started = Instant::now();
        let recording = self.capture.stop(self.settings.keep_microphone_active);
        self.apply_pending_route_change();
        let capture_duration = started.elapsed();
        let preparation = self.pro_preparation.take();
        if let Some(task) = &preparation {
            task.abort();
        }
        let draft = self.pro_draft.take();
        self.recording_mode = None;
        self.recording_session = None;
        let target = self.insertion_target.take();
        let context = self.recording_context.lock().take();
        let model = self.selected_model();
        let mode = self.settings.dictation_mode;
        let pro_engine = self.settings.pro_mode_engine;
        let profile = self.selected_profile().clone();

        if let Some(issue) = recording.integrity_issue {
            log::warn!("Recording failed its integrity check: {issue}");
            if let Some(draft) = draft {
                draft.cancel();
            }
            self.last_error = Some(issue);
            self.activity = Activity::Idle;
            Overlay::show(OverlayPhase::Error, cx);
            Overlay::hide_after(Duration::from_millis(900), cx);
            cx.notify();
            return;
        }
        if recording.duration < MINIMUM_DURATION || recording.rms < MINIMUM_RMS {
            log::info!(
                "Ignored a recording of {:.2} s at RMS {:.4}: too short or too quiet",
                recording.duration.as_secs_f64(),
                recording.rms
            );
            if let Some(draft) = draft {
                draft.cancel();
            }
            self.activity = Activity::Idle;
            Overlay::hide_after(Duration::ZERO, cx);
            cx.notify();
            return;
        }

        self.activity = Activity::Transcribing;
        Overlay::show(OverlayPhase::Transcribing, cx);
        cx.notify();

        let samples = Arc::new(recording.samples);
        let duration = recording.duration;
        let was_truncated = recording.was_truncated;
        let pipeline = Pipeline {
            runtime: self.runtime.clone(),
            openai: self.openai.clone(),
            chatgpt: self.chatgpt.clone(),
        };
        let job_samples = samples.clone();
        let job_profile = profile.clone();
        let job = rt::spawn(async move {
            let wait_started = Instant::now();
            // Never run two decodes against the same local backend.
            if let Some(preparation) = preparation {
                let _ = preparation.await;
            }
            let preparation_duration = wait_started.elapsed();
            let result = pipeline
                .transcribe(
                    &job_samples,
                    model,
                    mode,
                    pro_engine,
                    context.as_ref(),
                    &job_profile,
                    draft.as_ref(),
                )
                .await;
            if let Some(draft) = draft {
                draft.cancel();
            }
            (result, preparation_duration)
        });
        let method = self.settings.insertion_method;
        let trailing_space = self.settings.append_trailing_space;

        self.transcription_task = Some(cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let (result, preparation_duration) = match job.await {
                    Ok(output) => output,
                    Err(_) => (
                        Err(PipelineError::Message(
                            "Transcription stopped unexpectedly.".into(),
                        )),
                        Duration::ZERO,
                    ),
                };
                match result {
                    Ok(result) => {
                        let transcript = result.text.clone();
                        let mut insertion = transcript.clone();
                        if trailing_space && !insertion.is_empty() {
                            insertion.push(' ');
                        }
                        let insertion_started = Instant::now();
                        let delivery = rt::spawn_blocking(move || {
                            whisprgo_input::inject::deliver(&insertion, target.as_ref(), method)
                        })
                        .await
                        .unwrap_or_else(|_| {
                            Delivery::Failed("Text delivery stopped unexpectedly.".into())
                        });
                        let latency = DictationLatency {
                            total: started.elapsed(),
                            capture: capture_duration,
                            preparation: preparation_duration,
                            transcription: result.transcription_duration,
                            cleanup: result.cleanup_duration,
                            insertion: insertion_started.elapsed(),
                            reused_cleanup: result.reused_cleanup,
                        };
                        latency.log();
                        let _ = this.update(cx, |engine, cx| {
                            engine.last_completed_transcript = Some(transcript.clone());
                            engine.last_latency = Some(latency);
                            let warning = delivery
                                .error_message()
                                .map(str::to_string)
                                .or(result.warning.clone())
                                .or_else(|| {
                                    was_truncated.then(|| {
                                        "The five-minute recording limit was reached.".into()
                                    })
                                });
                            engine.activity = Activity::Idle;
                            if let Some(warning) = &warning {
                                engine.last_error = Some(warning.clone());
                                Overlay::show(OverlayPhase::Error, cx);
                                Overlay::hide_after(Duration::from_millis(900), cx);
                            } else {
                                Overlay::hide_after(Duration::ZERO, cx);
                            }
                            engine.announce(&delivery, warning.is_some(), cx);
                            engine.history.enqueue(NewEntry {
                                samples,
                                transcript,
                                model_id: history_model_id(model, mode, pro_engine),
                                model_name: history_model_name(model, mode, pro_engine, &profile),
                                duration,
                                latency: Some(latency.total),
                                error_message: warning,
                            });
                            cx.notify();
                        });
                    }
                    Err(error) => {
                        let _ = this.update(cx, |engine, cx| {
                            if error.signed_out() {
                                engine.chatgpt_account = None;
                            }
                            let message = error.to_string();
                            engine.last_error = Some(message.clone());
                            engine.activity = Activity::Idle;
                            Overlay::show(OverlayPhase::Error, cx);
                            Overlay::hide_after(Duration::from_millis(900), cx);
                            Overlay::notice_after_error(message.clone(), cx);
                            engine.history.enqueue(NewEntry {
                                samples,
                                transcript: String::new(),
                                model_id: history_model_id(model, mode, pro_engine),
                                model_name: history_model_name(model, mode, pro_engine, &profile),
                                duration,
                                latency: None,
                                error_message: Some(message),
                            });
                            cx.notify();
                        });
                    }
                }
            },
        ));
    }

    fn announce(&mut self, delivery: &Delivery, after_warning: bool, cx: &mut Context<Self>) {
        let Some(notice) = delivery.notice() else {
            return;
        };
        self.last_notice = Some(notice.clone());
        // Successful typing/pasting is visible in the target app; only
        // copies and failures need a notice on screen.
        if delivery.is_copied() || delivery.error_message().is_some() {
            if after_warning {
                Overlay::notice_after_error(notice, cx);
            } else {
                Overlay::notice(notice, cx);
            }
        }
    }

    pub fn paste_last_dictation(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self
            .last_completed_transcript
            .clone()
            .or_else(|| self.history.latest_transcript())
        else {
            Overlay::notice("No dictation to paste yet".into(), cx);
            return;
        };
        let method = self.settings.insertion_method;
        let trailing_space = self.settings.append_trailing_space;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let delivery = rt::spawn_blocking(move || {
                let target = whisprgo_input::inject::capture_target();
                let mut text = text;
                if trailing_space {
                    text.push(' ');
                }
                whisprgo_input::inject::deliver(&text, target.as_ref(), method)
            })
            .await
            .unwrap_or_else(|_| Delivery::Failed("Paste failed.".into()));
            let _ = this.update(cx, |engine, cx| {
                if let Some(error) = delivery.error_message() {
                    engine.last_error = Some(error.to_string());
                }
                engine.announce(&delivery, false, cx);
                cx.notify();
            });
        })
        .detach();
    }

    // MARK: History

    pub fn can_rerun_history(&self) -> bool {
        self.activity == Activity::Idle
            && self.rerunning_history_id.is_none()
            && self.pipeline_is_ready()
    }

    /// Transcribes a saved recording again with the current mode and model and
    /// replaces the entry's transcript. Nothing is inserted.
    pub fn rerun_history_entry(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.can_rerun_history() {
            return;
        }
        self.rerunning_history_id = Some(id);
        let history = self.history.clone();
        let model = self.selected_model();
        let mode = self.settings.dictation_mode;
        let pro_engine = self.settings.pro_mode_engine;
        let profile = self.selected_profile().clone();
        let pipeline = Pipeline {
            runtime: self.runtime.clone(),
            openai: self.openai.clone(),
            chatgpt: self.chatgpt.clone(),
        };
        let job_profile = profile.clone();
        let job = rt::spawn(async move {
            let samples = rt::spawn_blocking({
                let history = history.clone();
                move || history.samples(id)
            })
            .await
            .map_err(|_| PipelineError::Message("Could not read the recording.".into()))?
            .map_err(|e| PipelineError::Message(e.to_string()))?;
            let started = Instant::now();
            let result = pipeline
                .transcribe(&samples, model, mode, pro_engine, None, &job_profile, None)
                .await?;
            Ok::<_, PipelineError>((result, started.elapsed()))
        });
        cx.notify();
        self.rerun_task = Some(
            cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let outcome = job.await.unwrap_or_else(|_| {
                    Err(PipelineError::Message(
                        "Re-run stopped unexpectedly.".into(),
                    ))
                });
                let _ = this.update(cx, |engine, cx| {
                    engine.rerunning_history_id = None;
                    match outcome {
                        Ok((result, elapsed)) => engine.history.update_after_rerun(
                            id,
                            result.text,
                            history_model_id(model, mode, pro_engine),
                            history_model_name(model, mode, pro_engine, &profile),
                            Some(elapsed),
                            result.warning,
                        ),
                        Err(error) => engine.last_error = Some(error.to_string()),
                    }
                    cx.notify();
                });
            }),
        );
    }

    pub fn copy_history_transcript(&mut self, text: String, cx: &mut Context<Self>) {
        match whisprgo_input::inject::copy_to_clipboard(&text) {
            Ok(()) => Overlay::notice("Copied".into(), cx),
            Err(error) => self.last_error = Some(error.to_string()),
        }
    }

    // MARK: Model preparation

    pub fn select_model(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.can_change_model() || self.settings.selected_model_id == id {
            return;
        }
        self.settings.selected_model_id = ModelCatalog::model(id).id.to_string();
        self.save_settings();
        self.prepare_selected_model(cx);
        cx.notify();
    }

    fn prepare_selected_model(&mut self, cx: &mut Context<Self>) {
        self.prepare_task = None;
        if !self.uses_selected_transcription_model() {
            self.runtime.release();
            self.model_state = ModelState::Ready;
            cx.notify();
            return;
        }
        let model = self.selected_model();
        if let TranscriptionBackend::OpenAi { .. } = model.backend {
            self.runtime.release();
            self.model_state = if self.openai_key_configured {
                ModelState::Ready
            } else {
                ModelState::NeedsApiKey
            };
            cx.notify();
            return;
        }
        if self.runtime.loaded_model_id() == Some(model.id) {
            self.model_state = ModelState::Ready;
            cx.notify();
            return;
        }
        if !self.is_model_downloaded(model) {
            self.runtime.release();
            self.model_state = ModelState::NotDownloaded;
            cx.notify();
            return;
        }
        self.model_state = ModelState::Warming;
        let runtime = self.runtime.clone();
        let job = rt::spawn(async move { runtime.prepare(model, |_| {}).await });
        self.prepare_task = Some(cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let result = job.await;
                let _ = this.update(cx, |engine, cx| {
                    if engine.settings.selected_model_id != model.id
                        || !engine.uses_selected_transcription_model()
                    {
                        return;
                    }
                    match result {
                        Ok(Ok(())) => engine.model_state = ModelState::Ready,
                        Ok(Err(error))
                            if matches!(
                                error.downcast_ref::<RuntimeError>(),
                                Some(RuntimeError::NotDownloaded(_))
                            ) =>
                        {
                            engine.model_state = ModelState::NotDownloaded
                        }
                        Ok(Err(error)) => {
                            let message = format!("{error:#}");
                            engine.model_state = ModelState::Failed(message.clone());
                            engine.last_error = Some(message);
                        }
                        Err(_) => {
                            engine.model_state =
                                ModelState::Failed("Model preparation stopped.".into())
                        }
                    }
                    cx.notify();
                });
            },
        ));
        cx.notify();
    }

    /// The only way the app downloads a model: the user pressed Download.
    pub fn download_model(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(model) = ModelCatalog::exact(id) else {
            return;
        };
        if self.model_download.is_some() || !model.is_local() || self.is_model_downloaded(model) {
            return;
        }
        self.last_error = None;
        self.model_download = Some(ModelDownload {
            model_id: model.id,
            progress: 0.0,
        });
        let (progress_tx, mut progress_rx) = mpsc::unbounded::<f64>();
        let job = rt::spawn(async move {
            whisprgo_asr::store::download(model, move |progress| {
                let _ = progress_tx.unbounded_send(progress);
            })
            .await
        });
        self.download_abort = Some(job.abort_handle());
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            // The channel closes when the download ends, however it ends.
            while let Some(progress) = progress_rx.next().await {
                let alive = this.update(cx, |engine, cx| {
                    if let Some(download) = &mut engine.model_download {
                        download.progress = progress;
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
            let result = job.await;
            if matches!(&result, Err(error) if error.is_cancelled()) {
                // A cancelled download leaves nothing behind.
                let _ = rt::spawn_blocking(move || whisprgo_asr::store::remove(model)).await;
            }
            let _ = this.update(cx, |engine, cx| {
                engine.model_download = None;
                engine.download_abort = None;
                engine.model_cache_revision += 1;
                if let Ok(Err(error)) = result {
                    engine.last_error = Some(format!("{error:#}"));
                }
                engine.adopt_downloaded_model(model, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn cancel_model_download(&mut self) {
        if let Some(download) = &self.download_abort {
            download.abort();
        }
    }

    /// Starts using a finished download when nothing else works yet. A working
    /// selection stays; the new model is one click away.
    fn adopt_downloaded_model(
        &mut self,
        model: &'static TranscriptionModel,
        cx: &mut Context<Self>,
    ) {
        if !self.is_model_downloaded(model) {
            return;
        }
        let selected = self.selected_model();
        if selected.id != model.id
            && self.activity == Activity::Idle
            && selected.is_local()
            && !self.is_model_downloaded(selected)
        {
            self.settings.selected_model_id = model.id.to_string();
            self.save_settings();
        }
        if self.selected_model().id == model.id {
            self.prepare_selected_model(cx);
        }
    }

    pub fn retry_model_preparation(&mut self, cx: &mut Context<Self>) {
        self.prepare_selected_model(cx);
    }

    pub fn can_remove_downloaded_model(&self, model: &TranscriptionModel) -> bool {
        if !self.is_model_downloaded(model) || self.activity != Activity::Idle {
            return false;
        }
        if model.id != self.settings.selected_model_id || !self.uses_selected_transcription_model()
        {
            return true;
        }
        matches!(
            self.model_state,
            ModelState::Ready | ModelState::NeedsApiKey | ModelState::Failed(_)
        )
    }

    pub fn remove_downloaded_model(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(model) = ModelCatalog::exact(id) else {
            return;
        };
        if !self.can_remove_downloaded_model(model) {
            return;
        }
        if self.runtime.loaded_model_id() == Some(model.id) {
            self.runtime.release();
        }
        if let Err(error) = whisprgo_asr::store::remove(model) {
            self.last_error = Some(format!("Could not remove {}: {error}", model.name));
        }
        self.model_cache_revision += 1;
        if model.id == self.settings.selected_model_id && self.uses_selected_transcription_model() {
            self.model_state = ModelState::NotDownloaded;
        }
        cx.notify();
    }

    // MARK: Modes and options

    pub fn set_dictation_mode(&mut self, mode: DictationMode, cx: &mut Context<Self>) {
        if self.settings.dictation_mode == mode {
            return;
        }
        self.settings.dictation_mode = mode;
        self.save_settings();
        self.prepare_selected_model(cx);
        cx.notify();
    }

    pub fn set_pro_mode_engine(&mut self, engine: ProModeEngine, cx: &mut Context<Self>) {
        if self.settings.pro_mode_engine == engine {
            return;
        }
        self.settings.pro_mode_engine = engine;
        self.save_settings();
        self.prepare_selected_model(cx);
        cx.notify();
    }

    pub fn update_settings(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Settings)) {
        let before = self.settings.clone();
        change(&mut self.settings);
        if self.settings == before {
            return;
        }
        if before.keep_microphone_active != self.settings.keep_microphone_active {
            if self.settings.keep_microphone_active {
                self.activate_audio_capture();
            } else if self.activity == Activity::Idle {
                self.capture.shutdown();
            }
        }
        if before.launch_at_login != self.settings.launch_at_login
            && let Err(error) = crate::autostart::set_enabled(self.settings.launch_at_login)
        {
            self.settings.launch_at_login = before.launch_at_login;
            self.last_error = Some(format!("Could not change launch at login: {error}"));
        }
        if before.preferred_microphone_id != self.settings.preferred_microphone_id
            || before.allowed_microphones != self.settings.allowed_microphones
        {
            self.restart_audio_capture_for_routing_change();
        }
        self.save_settings();
        cx.notify();
    }

    fn save_settings(&self) {
        if let Err(error) = self.settings.save() {
            log::warn!("Could not save settings: {error}");
        }
    }

    // MARK: Profiles

    pub fn update_profiles(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut ProProfileStore),
    ) {
        change(&mut self.profiles);
        cx.notify();
    }

    // MARK: Accounts

    pub fn save_openai_api_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let key = key.trim();
        if key.is_empty() {
            return false;
        }
        if let Err(error) = secrets::save_string(secrets::name::OPENAI_API_KEY, key) {
            self.last_error = Some(format!("Could not save the OpenAI key: {error}"));
            cx.notify();
            return false;
        }
        self.openai_key_configured = true;
        if self.model_state == ModelState::NeedsApiKey {
            self.prepare_selected_model(cx);
        }
        cx.notify();
        true
    }

    pub fn remove_openai_api_key(&mut self, cx: &mut Context<Self>) {
        let _ = secrets::delete(secrets::name::OPENAI_API_KEY);
        self.openai_key_configured = secrets::openai_api_key().is_some();
        self.prepare_selected_model(cx);
        cx.notify();
    }

    pub fn save_google_api_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let key = key.trim();
        if key.is_empty() {
            return false;
        }
        if let Err(error) = secrets::save_string(secrets::name::GOOGLE_API_KEY, key) {
            self.last_error = Some(format!("Could not save the Google key: {error}"));
            cx.notify();
            return false;
        }
        self.google_key_configured = true;
        cx.notify();
        true
    }

    pub fn remove_google_api_key(&mut self, cx: &mut Context<Self>) {
        let _ = secrets::delete(secrets::name::GOOGLE_API_KEY);
        self.google_key_configured = secrets::google_api_key().is_some();
        cx.notify();
    }

    pub fn sign_in_to_chatgpt(&mut self, cx: &mut Context<Self>) {
        if self.is_signing_in_to_chatgpt {
            return;
        }
        self.is_signing_in_to_chatgpt = true;
        let auth = self.chatgpt_auth.clone();
        let job = rt::spawn(async move { auth.sign_in().await });
        self.sign_in_task = Some(cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let result = job.await.unwrap_or(Err(CloudError::Cancelled));
                let _ = this.update(cx, |engine, cx| {
                    engine.is_signing_in_to_chatgpt = false;
                    match result {
                        Ok(account) => {
                            engine.chatgpt_account = Some(account);
                            engine.last_error = None;
                        }
                        Err(CloudError::Cancelled) => {}
                        Err(error) => engine.last_error = Some(error.to_string()),
                    }
                    cx.notify();
                });
            },
        ));
        cx.notify();
    }

    pub fn cancel_chatgpt_sign_in(&mut self, cx: &mut Context<Self>) {
        self.chatgpt_auth.cancel_sign_in();
        self.is_signing_in_to_chatgpt = false;
        cx.notify();
    }

    pub fn sign_out_of_chatgpt(&mut self, cx: &mut Context<Self>) {
        self.chatgpt_auth.sign_out();
        self.chatgpt_account = None;
        cx.notify();
    }

    // MARK: Shortcuts

    /// Assigns `shortcut` to `action`. Returns the action that already uses an
    /// equivalent shortcut instead of assigning it.
    pub fn set_hotkey(
        &mut self,
        action: HotkeyAction,
        shortcut: HotkeyShortcut,
        cx: &mut Context<Self>,
    ) -> Option<HotkeyAction> {
        if let Some(conflict) = self
            .settings
            .hotkeys
            .action_conflicting_with(&shortcut, action)
        {
            return Some(conflict);
        }
        self.settings.hotkeys.set(action, shortcut);
        self.apply_hotkeys();
        cx.notify();
        None
    }

    pub fn reset_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.settings.hotkeys = HotkeyConfiguration::default();
        self.apply_hotkeys();
        cx.notify();
    }

    fn apply_hotkeys(&mut self) {
        self.save_settings();
        if let Some(monitor) = &self.hotkeys {
            monitor.update(self.settings.hotkeys.clone());
        }
    }

    /// Starts capturing the next shortcut for `action` (Settings → Shortcuts).
    pub fn begin_recording_hotkey(&mut self, action: HotkeyAction, cx: &mut Context<Self>) {
        let Some(monitor) = &self.hotkeys else { return };
        if self.activity != Activity::Idle {
            return;
        }
        if self.recording_shortcut_for.is_some() {
            monitor.cancel_recording();
        }
        self.recording_shortcut_for = Some(action);
        let (tx, rx) = futures::channel::oneshot::channel::<RecordedShortcut>();
        monitor.record_shortcut(move |recorded| {
            let _ = tx.send(recorded);
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let recorded = rx.await.unwrap_or(RecordedShortcut::Cancelled);
            let _ = this.update(cx, |engine, cx| {
                if engine.recording_shortcut_for != Some(action) {
                    return;
                }
                engine.recording_shortcut_for = None;
                if let RecordedShortcut::Shortcut(shortcut) = recorded {
                    if let Some(message) = shortcut.validation_message() {
                        engine.last_error = Some(message.into());
                    } else if let Some(conflict) = engine.set_hotkey(action, shortcut, cx) {
                        engine.last_error = Some(format!(
                            "That shortcut is already used for “{}”.",
                            conflict.title()
                        ));
                    } else {
                        engine.last_error = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn cancel_recording_hotkey(&mut self, cx: &mut Context<Self>) {
        if let Some(monitor) = &self.hotkeys {
            monitor.cancel_recording();
        }
        self.recording_shortcut_for = None;
        cx.notify();
    }

    // MARK: Microphones

    pub fn refresh_microphone_routes(&mut self, cx: &mut Context<Self>) {
        self.microphone_routes = devices::list_input_routes();
        cx.notify();
    }

    pub fn microphone_route_description(&self) -> String {
        match devices::select_route(
            &self.microphone_routes,
            self.settings.preferred_microphone_id.as_deref(),
            &self.settings.allowed_microphones,
        ) {
            Some(route) => route.name,
            None if self.microphone_routes.is_empty() => "No microphone found".into(),
            None => "Only Bluetooth microphones are connected".into(),
        }
    }

    pub fn set_microphone_allowed(
        &mut self,
        route: &AudioInputRoute,
        allowed: bool,
        cx: &mut Context<Self>,
    ) {
        let id = route.id.clone();
        let name = route.name.clone();
        self.update_settings(cx, move |settings| {
            if allowed {
                settings.allowed_microphones.insert(id, name);
            } else {
                settings.allowed_microphones.remove(&id);
            }
        });
    }

    fn watch_devices(&mut self, cx: &mut Context<Self>) {
        let (tx, mut rx) = mpsc::unbounded::<()>();
        match DeviceWatcher::start(move || {
            let _ = tx.unbounded_send(());
        }) {
            Ok(watcher) => self._device_watcher = Some(watcher),
            Err(error) => {
                log::warn!("Microphone changes will not be noticed: {error}");
                return;
            }
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while rx.next().await.is_some() {
                // Coalesce bursts of notifications.
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                while rx.try_recv().is_ok() {}
                if this
                    .update(cx, |engine, cx| engine.audio_devices_did_change(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn audio_devices_did_change(&mut self, cx: &mut Context<Self>) {
        self.refresh_microphone_routes(cx);
        self.restart_audio_capture_for_routing_change();
    }

    fn restart_audio_capture_for_routing_change(&mut self) {
        if self.activity == Activity::Recording {
            self.pending_route_change = true;
            return;
        }
        let desired = self.current_route_id();
        if self.capture.is_stream_open() && self.capture.open_route_id() != desired {
            self.capture.shutdown();
            if self.settings.keep_microphone_active {
                self.activate_audio_capture();
            }
        }
    }

    fn apply_pending_route_change(&mut self) {
        if std::mem::take(&mut self.pending_route_change) {
            self.restart_audio_capture_for_routing_change();
        }
    }
}

fn microphone_error_message(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    if text.contains("0x80070005") || text.to_lowercase().contains("access is denied") {
        "Microphone access is off. Allow desktop apps in Windows Settings → Privacy & security → Microphone.".into()
    } else {
        format!("The microphone could not start: {text}")
    }
}

// MARK: Transcription pipeline (runs on the Tokio runtime)

#[derive(Debug)]
enum PipelineError {
    Cloud(CloudError),
    Message(String),
}

impl PipelineError {
    fn signed_out(&self) -> bool {
        matches!(
            self,
            Self::Cloud(CloudError::SessionExpired | CloudError::SignInRequired)
        )
    }
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cloud(error) => write!(f, "{error}"),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl From<CloudError> for PipelineError {
    fn from(error: CloudError) -> Self {
        Self::Cloud(error)
    }
}

#[derive(Clone)]
struct Pipeline {
    runtime: TranscriptionRuntime,
    openai: OpenAiTranscriber,
    chatgpt: ChatGptTranscriber,
}

impl Pipeline {
    async fn transcribe_with_model(
        &self,
        samples: &[f32],
        model: &'static TranscriptionModel,
    ) -> Result<String, PipelineError> {
        match model.backend {
            TranscriptionBackend::OpenAi { model } => {
                Ok(self.openai.transcribe(samples, model).await?)
            }
            _ => {
                if self.runtime.loaded_model_id() != Some(model.id) {
                    self.runtime
                        .prepare(model, |_| {})
                        .await
                        .map_err(|e| PipelineError::Message(format!("{e:#}")))?;
                }
                self.runtime
                    .transcribe(samples)
                    .await
                    .map_err(|e| PipelineError::Message(format!("{e:#}")))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe(
        &self,
        samples: &[f32],
        model: &'static TranscriptionModel,
        mode: DictationMode,
        pro_engine: ProModeEngine,
        context: Option<&ContextSnapshot>,
        profile: &ProProfile,
        draft: Option<&ProCleanupDraft>,
    ) -> Result<DictationTranscriptionResult, PipelineError> {
        let started = Instant::now();
        match mode {
            DictationMode::Fast => {
                let text = self.transcribe_with_model(samples, model).await?;
                return Ok(DictationTranscriptionResult {
                    text,
                    transcription_duration: started.elapsed(),
                    ..Default::default()
                });
            }
            DictationMode::ChatGpt => {
                let text = self.chatgpt.transcribe(samples).await?;
                return Ok(DictationTranscriptionResult {
                    text,
                    transcription_duration: started.elapsed(),
                    ..Default::default()
                });
            }
            DictationMode::Pro => {}
        }
        match pro_engine {
            ProModeEngine::Instruct => {
                let raw = self.transcribe_with_model(samples, model).await?;
                let transcription_duration = started.elapsed();
                if raw.trim().is_empty() {
                    return Ok(DictationTranscriptionResult {
                        text: raw,
                        transcription_duration,
                        ..Default::default()
                    });
                }
                let client = InstructProClient::new()?;
                let cleanup_started = Instant::now();
                let input = DraftInput {
                    transcript: raw.clone(),
                    context: context.cloned(),
                    profile_prompt: profile.prompt.clone(),
                };
                let polish = {
                    let client = client.clone();
                    let input = input.clone();
                    move || async move {
                        client
                            .polish(
                                &input.transcript,
                                input.context.as_ref(),
                                &input.profile_prompt,
                            )
                            .await
                    }
                };
                let outcome = match draft {
                    Some(draft) => draft.resolve(input, polish).await,
                    None => ProCleanupDraft::new().resolve(input, polish).await,
                };
                match outcome {
                    Ok(polished) => Ok(DictationTranscriptionResult {
                        text: polished.text,
                        warning: None,
                        transcription_duration,
                        cleanup_duration: cleanup_started.elapsed(),
                        reused_cleanup: polished.reused,
                    }),
                    Err(CloudError::Cancelled) => Err(PipelineError::Cloud(CloudError::Cancelled)),
                    Err(error) => Ok(DictationTranscriptionResult {
                        text: raw,
                        warning: Some(format!(
                            "Instruct Pro cleanup was unavailable, so the Fast transcript was inserted. {error}"
                        )),
                        transcription_duration,
                        cleanup_duration: cleanup_started.elapsed(),
                        reused_cleanup: false,
                    }),
                }
            }
            ProModeEngine::GeminiTranscribe => {
                let client = GeminiTranscriber::new()?;
                let vocabulary = gemini_vocabulary(&profile.prompt, context);
                let text = client.transcribe(samples, &vocabulary).await?;
                Ok(DictationTranscriptionResult {
                    text,
                    transcription_duration: started.elapsed(),
                    ..Default::default()
                })
            }
        }
    }
}

fn history_model_id(
    model: &TranscriptionModel,
    mode: DictationMode,
    engine: ProModeEngine,
) -> String {
    match (mode, engine) {
        (DictationMode::Fast, _) => model.id.to_string(),
        (DictationMode::ChatGpt, _) => ChatGptTranscriber::MODEL_IDENTIFIER.to_string(),
        (DictationMode::Pro, ProModeEngine::Instruct) => format!("{}+instruct-pro", model.id),
        (DictationMode::Pro, ProModeEngine::GeminiTranscribe) => {
            "gemini-3.5-transcribe".to_string()
        }
    }
}

fn history_model_name(
    model: &TranscriptionModel,
    mode: DictationMode,
    engine: ProModeEngine,
    profile: &ProProfile,
) -> String {
    match (mode, engine) {
        (DictationMode::Fast, _) => model.name.to_string(),
        (DictationMode::ChatGpt, _) => ChatGptTranscriber::DISPLAY_NAME.to_string(),
        (DictationMode::Pro, ProModeEngine::Instruct) => {
            format!("{} · Instruct Pro · {}", model.name, profile.name)
        }
        (DictationMode::Pro, ProModeEngine::GeminiTranscribe) => {
            format!("Gemini 3.5 Transcribe · {}", profile.name)
        }
    }
}
