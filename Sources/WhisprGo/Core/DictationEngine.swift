import AppKit
import ApplicationServices
import AVFoundation
import Combine
import Foundation
import ServiceManagement

@MainActor
final class DictationEngine: ObservableObject {
    enum Activity: Equatable {
        case idle
        case recording
        case transcribing
    }

    private enum RecordingMode {
        case pushToTalk
        case toggle
    }

    enum ModelState: Equatable {
        case starting
        /// The selected on-device model is not on this Mac. Nothing downloads
        /// until the user asks for it.
        case notDownloaded
        case warming
        case ready
        case needsAPIKey
        case failed(String)
    }

    /// The one model download in progress, independent of which model is
    /// selected, so dictation with another model keeps working meanwhile.
    struct ModelDownload: Equatable {
        let modelID: String
        var progress: Double
    }

    struct Permissions: Equatable {
        var microphone = false
        var accessibility = false

        var isComplete: Bool { microphone && accessibility }
    }

    static let shared = DictationEngine()

    @Published private(set) var activity: Activity = .idle
    @Published private(set) var modelState: ModelState = .starting
    @Published private(set) var permissions = Permissions()
    @Published private(set) var lastLatency: TimeInterval?
    @Published private(set) var lastLatencyBreakdown: DictationLatency?
    @Published private(set) var lastError: String?
    @Published private(set) var openAIKeyConfigured = KeychainStore.openAIAPIKey() != nil
    @Published private(set) var googleAPIKeyConfigured = KeychainStore.googleAPIKey() != nil
    @Published private(set) var modelCacheRevision = 0
    @Published private(set) var modelDownload: ModelDownload?
    @Published private(set) var tinyASRLanguage = TinyASRLanguage.selected
    @Published private(set) var keepMicrophoneActive: Bool
    @Published private(set) var allowedExternalMicrophoneUIDs: Set<String>
    @Published private(set) var knownExternalMicrophoneNames: [String: String]
    @Published private(set) var microphoneRoutes: [AudioInputRoute]
    @Published private(set) var dictationMode: DictationMode
    @Published private(set) var proModeEngine: ProModeEngine
    @Published private(set) var proContextEnabled: Bool
    @Published private(set) var prepareProDuringRecording: Bool
    @Published private(set) var lastContextSummary: String?
    @Published private(set) var hotkeyConfiguration: HotkeyConfiguration
    /// The signed-in ChatGPT account for ChatGPT Mode. Never holds tokens.
    @Published private(set) var chatGPTAccount: ChatGPTAccountSummary?
    @Published private(set) var isSigningInToChatGPT = false

    @Published var selectedModelID: String {
        didSet {
            UserDefaults.standard.set(selectedModelID, forKey: Self.selectedModelKey)
        }
    }

    @Published var appendTrailingSpace: Bool {
        didSet {
            UserDefaults.standard.set(appendTrailingSpace, forKey: Self.trailingSpaceKey)
        }
    }

    @Published private(set) var launchAtLogin: Bool

    private static let selectedModelKey = "selectedModelID"
    private static let trailingSpaceKey = "appendTrailingSpace"
    // Separate from the older prepared-but-paused setting: keeping the
    // hardware stream active is a new privacy choice and must be opted into.
    private static let keepMicrophoneActiveKey = "keepMicrophoneActive"
    private static let allowedExternalMicrophoneUIDsKey = "allowedExternalMicrophoneUIDs"
    private static let knownExternalMicrophoneNamesKey = "knownExternalMicrophoneNames"
    private static let dictationModeKey = "dictationMode"
    private static let proModeEngineKey = "proModeEngine"
    private static let proContextEnabledKey = "proContextEnabled"
    private static let prepareProDuringRecordingKey = "prepareProDuringRecording"
    private static let defaultModelVersionKey = "defaultModelVersion"
    private static let currentDefaultModelVersion = 3
    /// Earlier defaults. Installations still on one move to the current
    /// default once; a model picked from the rest of the catalog is kept.
    private static let previousDefaultModelIDs: Set<String> = [
        "local.base.en",
        "local.parakeet.v3",
    ]
    private static let retiredProModelCacheID = "cleanup.gemma4.e2b.mlx.4bit"

    /// Read-only access to the live input level for visualizations.
    let levelMeter: AudioLevelMeter

    private let runtime = TranscriptionRuntime()
    private let capture: AudioCapture
    private let audioDeviceMonitor = AudioInputDeviceMonitor()
    private let hotkey = HotkeyMonitor()
    private let overlay: RecordingOverlay
    private let modeBadge = ModeBadgeOverlay()
    private let history = DictationHistoryStore.shared
    private let profileStore = ProProfileStore.shared

    private var hasStarted = false
    private var recordingMode: RecordingMode?
    private var recordingSessionID: UUID?
    private var insertionTarget: TextInjector.Target?
    private var recordingContext: AccessibilityContextSnapshot?
    private var lastCompletedTranscript: String?
    private var modelPreparationTask: Task<Void, Never>?
    private var modelDownloadTask: Task<Void, Never>?
    private var transcriptionTask: Task<Void, Never>?
    private var proPreparationTask: Task<Void, Never>?
    private var proCleanupDraft: ProCleanupDraft?
    private var geminiClient: GeminiTranscriptionClient?
    private var geminiClientKey: String?
    private var instructClient: OpenAITextClient?
    private var instructClientKey: String?
    private let chatGPTAuth = ChatGPTAuth.shared
    private lazy var chatGPTClient = ChatGPTTranscriptionClient(auth: chatGPTAuth)
    private var chatGPTSignInTask: Task<Void, Never>?
    private var hasPendingAudioRouteChange = false

    private init() {
        LegacyMigration.run()
        let defaults = UserDefaults.standard
        let allowedMicrophones = Set(
            defaults.stringArray(forKey: Self.allowedExternalMicrophoneUIDsKey) ?? []
        )
        allowedExternalMicrophoneUIDs = allowedMicrophones
        knownExternalMicrophoneNames = defaults.dictionary(
            forKey: Self.knownExternalMicrophoneNamesKey
        ) as? [String: String] ?? [:]
        microphoneRoutes = AudioInputRouter.inputRoutes()
        dictationMode = DictationMode(
            rawValue: defaults.string(forKey: Self.dictationModeKey) ?? ""
        ) ?? .fast
        proModeEngine = ProModeEngine(
            rawValue: defaults.string(forKey: Self.proModeEngineKey) ?? ""
        ) ?? .defaultEngine
        proContextEnabled = defaults.object(forKey: Self.proContextEnabledKey) as? Bool
            ?? true
        prepareProDuringRecording = defaults.object(forKey: Self.prepareProDuringRecordingKey) as? Bool
            ?? true
        hotkeyConfiguration = HotkeyConfiguration.load(from: defaults)
        chatGPTAccount = KeychainChatGPTCredentialStore().load().map(ChatGPTAccountSummary.init)

        let levelMeter = AudioLevelMeter()
        self.levelMeter = levelMeter
        capture = AudioCapture(
            levelMeter: levelMeter,
            allowedExternalMicrophoneUIDs: allowedMicrophones
        )
        overlay = RecordingOverlay(levelMeter: levelMeter)

        let savedModelID = defaults.string(forKey: Self.selectedModelKey)
        let shouldAdoptCurrentDefault = defaults.integer(forKey: Self.defaultModelVersionKey)
            < Self.currentDefaultModelVersion
            && (savedModelID.map(Self.previousDefaultModelIDs.contains) ?? true)
            // Never trade a model that works for one that needs a download.
            && !(savedModelID.map(ModelCache.isDownloaded) ?? false)
        let requestedModelID = shouldAdoptCurrentDefault
            ? ModelCatalog.defaultModelID
            : (savedModelID ?? ModelCatalog.defaultModelID)
        selectedModelID = ModelCatalog.model(id: requestedModelID).id
        appendTrailingSpace = defaults.object(forKey: Self.trailingSpaceKey) as? Bool ?? true
        keepMicrophoneActive = defaults.bool(forKey: Self.keepMicrophoneActiveKey)
        launchAtLogin = SMAppService.mainApp.status == .enabled
        defaults.set(Self.currentDefaultModelVersion, forKey: Self.defaultModelVersionKey)
        defaults.set(selectedModelID, forKey: Self.selectedModelKey)
        defaults.set(proModeEngine.rawValue, forKey: Self.proModeEngineKey)
    }

    var selectedModel: TranscriptionModel {
        ModelCatalog.model(id: selectedModelID)
    }

    var needsProviderKey: Bool {
        switch dictationMode {
        case .chatGPT:
            return chatGPTAccount == nil
        case .pro where proModeEngine == .geminiTranscribe:
            return !googleAPIKeyConfigured
        case .pro:
            return !openAIKeyConfigured
        case .fast:
            return !selectedModel.isLocal && !openAIKeyConfigured
        }
    }

    var dictationModeDetail: String {
        dictationMode == .pro ? proModeEngine.detail : dictationMode.detail
    }

    var isRetiredProModelDownloaded: Bool {
        _ = modelCacheRevision
        return ModelCache.isDownloaded(Self.retiredProModelCacheID)
    }

    var canToggle: Bool {
        switch activity {
        case .recording:
            return true
        case .idle:
            return permissions.isComplete
                && pipelineIsReady
        case .transcribing:
            return false
        }
    }

    var canChangeModel: Bool {
        activity == .idle
    }

    var canRerunHistory: Bool {
        activity == .idle
            && pipelineIsReady
    }

    var stateTitle: String {
        switch activity {
        case .recording: return "Listening"
        case .transcribing: return "Transcribing"
        case .idle: break
        }

        if !permissions.isComplete { return "Finish setup" }
        if needsProviderKey {
            return dictationMode == .chatGPT ? "Sign in to ChatGPT" : "API key needed"
        }
        if !usesSelectedTranscriptionModel { return "Ready" }
        switch modelState {
        case .starting: return "Starting"
        case .notDownloaded:
            return modelDownload == nil ? "Download a model" : "Downloading model"
        case .warming: return "Warming model"
        case .ready: return "Ready"
        case .needsAPIKey: return "API key needed"
        case .failed: return "Needs attention"
        }
    }

    var stateDetail: String {
        if let lastError { return lastError }
        switch activity {
        case .recording:
            return recordingMode == .pushToTalk
                ? "Release \(hotkeyConfiguration[.pushToTalk].displayText) to type"
                : "Press \(hotkeyConfiguration[.toggleDictation].displayText) again to type"
        case .transcribing:
            return "Your audio is becoming text"
        case .idle:
            break
        }
        if !permissions.microphone { return "Allow microphone access" }
        if !permissions.accessibility { return "Allow Accessibility access" }
        if needsProviderKey {
            switch dictationMode {
            case .chatGPT: return "Sign in with ChatGPT in Settings"
            case .pro where proModeEngine == .geminiTranscribe: return "Add your Google key in Settings"
            case .pro, .fast: return "Add your OpenAI key in Settings"
            }
        }
        if !usesSelectedTranscriptionModel {
            return "Hold \(hotkeyConfiguration[.pushToTalk].displayText), or \(hotkeyConfiguration[.toggleDictation].displayText) to toggle"
        }
        switch modelState {
        case .starting: return "Preparing WhisprGo"
        case .notDownloaded:
            guard let progress = modelDownload?.progress else {
                return "\(selectedModel.name) is not downloaded"
            }
            return "\(Int(progress * 100))% downloaded"
        case .warming: return "Optimizing for this Mac"
        case .ready:
            return "Hold \(hotkeyConfiguration[.pushToTalk].displayText), or \(hotkeyConfiguration[.toggleDictation].displayText) to toggle"
        case .needsAPIKey: return "Add your OpenAI key in Settings"
        case let .failed(message): return message
        }
    }

    var menuBarSymbol: String {
        switch activity {
        case .recording: return "waveform.circle.fill"
        case .transcribing: return "ellipsis.circle"
        case .idle:
            return permissions.isComplete && pipelineIsReady
                ? "waveform.circle"
                : "exclamationmark.circle"
        }
    }

    /// Dictation is waiting for the user to download the selected model.
    var needsModelDownload: Bool {
        usesSelectedTranscriptionModel && modelState == .notDownloaded
    }

    private var pipelineIsReady: Bool {
        guard !needsProviderKey else { return false }
        return !usesSelectedTranscriptionModel || modelState == .ready
    }

    /// Fast Mode and Instruct Pro transcribe with the selected model. Gemini
    /// Pro and ChatGPT Mode send audio to the cloud and release it.
    private var usesSelectedTranscriptionModel: Bool {
        switch dictationMode {
        case .fast: return true
        case .pro: return proModeEngine == .instruct
        case .chatGPT: return false
        }
    }

    func start() {
        guard !hasStarted else { return }
        hasStarted = true
        audioDeviceMonitor.start { [weak self] in
            Task { @MainActor in
                self?.audioDevicesDidChange()
            }
        }
        refreshPermissions()
        prepareSelectedModel()
        Task.detached(priority: .background) { ModelCache.removeAbandonedDownloads() }

        if !permissions.isComplete {
            requestPermissions()
        }
    }

    func shutdown() {
        chatGPTSignInTask?.cancel()
        modelDownloadTask?.cancel()
        modelPreparationTask?.cancel()
        transcriptionTask?.cancel()
        cancelProPreparation()
        if activity == .recording {
            _ = capture.stop(keepActive: false)
        }
        recordingSessionID = nil
        audioDeviceMonitor.stop()
        capture.shutdown()
        hotkey.stop()
        history.stopPlayback()
        Task {
            await runtime.release()
        }
    }

    func refreshPermissions() {
        permissions = Permissions(
            microphone: AVCaptureDevice.authorizationStatus(for: .audio) == .authorized,
            accessibility: AXIsProcessTrusted()
        )
        if permissions.accessibility {
            startHotkeyIfPossible()
        } else {
            hotkey.stop()
        }
        if permissions.microphone, keepMicrophoneActive, activity == .idle {
            activateAudioCapture()
        }
    }

    func requestPermissions() {
        let promptKey = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
        _ = AXIsProcessTrustedWithOptions([promptKey: true] as CFDictionary)

        Task { [weak self] in
            let microphoneStatus = AVCaptureDevice.authorizationStatus(for: .audio)
            let microphoneGranted: Bool
            if microphoneStatus == .notDetermined {
                microphoneGranted = await withCheckedContinuation { continuation in
                    AVCaptureDevice.requestAccess(for: .audio) { granted in
                        continuation.resume(returning: granted)
                    }
                }
            } else {
                microphoneGranted = microphoneStatus == .authorized
            }
            guard let self else { return }
            self.permissions = Permissions(
                microphone: microphoneGranted,
                accessibility: AXIsProcessTrusted()
            )
            if self.permissions.accessibility {
                self.startHotkeyIfPossible()
            } else {
                self.hotkey.stop()
            }
            if microphoneGranted, self.keepMicrophoneActive, self.activity == .idle {
                self.activateAudioCapture()
            }
        }
    }

    func openAccessibilitySettings() {
        guard let url = URL(
            string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        ) else { return }
        NSWorkspace.shared.open(url)
    }

    func openMicrophoneSettings() {
        guard let url = URL(
            string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        ) else { return }
        NSWorkspace.shared.open(url)
    }

    func toggleDictation() {
        lastError = nil
        switch activity {
        case .recording:
            stopAndTranscribe()
        case .idle:
            guard canToggle else {
                if !permissions.isComplete {
                    requestPermissions()
                }
                return
            }
            startRecording(mode: .toggle)
        case .transcribing:
            break
        }
    }

    func rerunHistoryEntry(_ id: UUID) {
        guard canRerunHistory else { return }
        let insertionTarget = TextInjector.captureTarget()
        let dictationMode = self.dictationMode
        let proModeEngine = self.proModeEngine
        let proProfile = profileStore.selectedProfile
        lastError = nil
        activity = .transcribing
        overlay.show(.transcribing)
        history.setRerunning(id)
        let model = selectedModel

        transcriptionTask = Task { [weak self] in
            guard let self else { return }
            defer { history.setRerunning(nil) }

            do {
                // File mapping and PCM decoding happen before the inference
                // timer and away from the main actor in the history actor.
                let samples = try await history.samples(for: id)
                guard !Task.isCancelled else { return }
                let started = ProcessInfo.processInfo.systemUptime
                let result = try await transcribe(
                    samples: samples,
                    model: model,
                    mode: dictationMode,
                    proEngine: proModeEngine,
                    context: nil,
                    profile: proProfile
                )
                guard !Task.isCancelled else { return }
                let transcript = result.text
                lastCompletedTranscript = transcript

                var insertion = transcript
                if appendTrailingSpace, !insertion.isEmpty {
                    insertion.append(" ")
                }
                let insertionResult = await TextInjector.inject(
                    insertion,
                    into: insertionTarget
                )
                let latency = ProcessInfo.processInfo.systemUptime - started
                lastLatency = latency
                // The breakdown describes live dictation, not history replay.
                lastLatencyBreakdown = nil
                activity = .idle
                let warning = insertionResult.errorMessage ?? result.warning
                if let warning {
                    lastError = warning
                    overlay.show(.error)
                    overlay.hide(after: 0.9)
                } else {
                    overlay.hide()
                }
                announce(insertionResult, afterWarning: warning != nil)
                history.updateAfterRerun(
                    id: id,
                    transcript: transcript,
                    modelID: historyModelID(
                        model,
                        mode: dictationMode,
                        proEngine: proModeEngine
                    ),
                    modelName: historyModelName(
                        model,
                        mode: dictationMode,
                        proEngine: proModeEngine,
                        profile: proProfile
                    ),
                    latency: latency,
                    errorMessage: warning
                )
            } catch {
                guard !Task.isCancelled else { return }
                let message = error.localizedDescription
                lastError = message
                activity = .idle
                overlay.show(.error)
                overlay.hide(after: 0.9)
                history.updateAfterRerun(
                    id: id,
                    transcript: nil,
                    modelID: nil,
                    modelName: nil,
                    latency: nil,
                    errorMessage: message
                )
            }
        }
    }

    func selectModel(_ id: String) {
        guard canChangeModel, selectedModelID != id else { return }
        selectedModelID = id
        lastError = nil
        if usesSelectedTranscriptionModel {
            prepareSelectedModel()
        }
    }

    /// The only way the app downloads a model: the user pressed Download.
    func downloadModel(_ id: String) {
        let model = ModelCatalog.model(id: id)
        guard modelDownloadTask == nil, model.isLocal, !ModelCache.isDownloaded(id) else { return }
        lastError = nil
        modelDownload = ModelDownload(modelID: id, progress: 0)
        modelDownloadTask = Task { [weak self] in
            var failure: String?
            do {
                try await ModelInstaller.install(model) { progress in
                    Task { @MainActor in
                        guard let self, self.modelDownload?.modelID == id else { return }
                        self.modelDownload?.progress = progress
                    }
                }
            } catch {
                // Cancelling is a choice, not a failure worth reporting.
                if !Task.isCancelled { failure = error.localizedDescription }
            }
            self?.finishModelDownload(id, failure: failure)
        }
    }

    func cancelModelDownload() {
        modelDownloadTask?.cancel()
    }

    func downloadProgress(for id: String) -> Double? {
        modelDownload?.modelID == id ? modelDownload?.progress : nil
    }

    private func finishModelDownload(_ id: String, failure: String?) {
        modelDownloadTask = nil
        modelDownload = nil
        modelCacheRevision &+= 1
        if let failure { lastError = failure }
        guard ModelCache.isDownloaded(id) else { return }

        // Start using it when nothing else works yet. A working selection
        // stays; the new model is one click away.
        if selectedModelID != id, activity == .idle, !ModelCache.isDownloaded(selectedModelID),
           selectedModel.isLocal
        {
            selectedModelID = id
        }
        if selectedModelID == id, usesSelectedTranscriptionModel {
            prepareSelectedModel()
        }
    }

    func setTinyASRLanguage(_ language: TinyASRLanguage) {
        let id = ModelCatalog.tinyASRModelID
        guard activity == .idle, tinyASRLanguage != language, modelDownload?.modelID != id else { return }
        TinyASRLanguage.selected = language
        tinyASRLanguage = language
        modelCacheRevision &+= 1
        lastError = nil
        if selectedModelID == id, usesSelectedTranscriptionModel {
            prepareSelectedModel()
        }
    }

    func setDictationMode(_ mode: DictationMode) {
        guard activity == .idle, dictationMode != mode else { return }
        dictationMode = mode
        UserDefaults.standard.set(mode.rawValue, forKey: Self.dictationModeKey)
        lastError = nil
        if usesSelectedTranscriptionModel {
            prepareSelectedModel()
        } else {
            modelPreparationTask?.cancel()
            modelState = .ready
            Task { await runtime.release() }
        }
    }

    func setProModeEngine(_ engine: ProModeEngine) {
        guard activity == .idle, proModeEngine != engine else { return }
        proModeEngine = engine
        UserDefaults.standard.set(engine.rawValue, forKey: Self.proModeEngineKey)
        lastError = nil

        guard dictationMode == .pro else { return }
        if usesSelectedTranscriptionModel {
            prepareSelectedModel()
        } else {
            modelPreparationTask?.cancel()
            modelState = .ready
            Task { await runtime.release() }
        }
    }

    func setProContextEnabled(_ enabled: Bool) {
        guard activity == .idle, proContextEnabled != enabled else { return }
        proContextEnabled = enabled
        UserDefaults.standard.set(enabled, forKey: Self.proContextEnabledKey)
        if !enabled {
            lastContextSummary = "Context is turned off"
        }
        lastError = nil
    }

    func setPrepareProDuringRecording(_ enabled: Bool) {
        guard activity == .idle else { return }
        prepareProDuringRecording = enabled
        UserDefaults.standard.set(enabled, forKey: Self.prepareProDuringRecordingKey)
    }

    func pasteLastDictation() {
        guard activity == .idle else { return }
        let target = TextInjector.captureTarget()
        Task { [weak self] in
            guard let self else { return }
            let transcript: String?
            if let lastCompletedTranscript {
                transcript = lastCompletedTranscript
            } else {
                transcript = await history.latestTranscript()
            }
            guard let transcript, !transcript.isEmpty else {
                modeBadge.show("No dictation yet")
                return
            }
            let result = await TextInjector.inject(transcript, into: target)
            switch result {
            case let .failed(message):
                lastError = message
                modeBadge.show("Could not paste")
            case .inserted, .pasted:
                modeBadge.show("Pasted last dictation")
            case .copied, .ignored:
                announce(result, afterWarning: false)
            }
        }
    }

    // MARK: ChatGPT

    /// Opens the ChatGPT sign-in in the browser and waits for its redirect.
    func signInToChatGPT() {
        guard chatGPTSignInTask == nil else { return }
        isSigningInToChatGPT = true
        lastError = nil
        let auth = chatGPTAuth
        chatGPTSignInTask = Task { [weak self] in
            do {
                let account = try await auth.signIn { url in
                    await MainActor.run { _ = NSWorkspace.shared.open(url) }
                }
                guard let self else { return }
                chatGPTAccount = account
                lastError = nil
                modeBadge.show("ChatGPT connected")
            } catch is CancellationError {
                // The user cancelled; nothing to report.
            } catch {
                self?.lastError = error.localizedDescription
            }
            self?.isSigningInToChatGPT = false
            self?.chatGPTSignInTask = nil
        }
    }

    func cancelChatGPTSignIn() {
        chatGPTSignInTask?.cancel()
    }

    func signOutOfChatGPT() {
        guard activity == .idle else { return }
        chatGPTSignInTask?.cancel()
        chatGPTAccount = nil
        lastError = nil
        let auth = chatGPTAuth
        Task { await auth.signOut() }
    }

    /// Tells the user where the transcript went. Successful deliveries get a
    /// brief notice; a transcript left on the clipboard stays up longer
    /// because it asks for Command-V. After a warning, the notice waits for
    /// the error capsule to clear.
    private func announce(_ delivery: TextInjector.Result, afterWarning: Bool) {
        guard delivery.errorMessage == nil, let notice = delivery.notice else { return }
        let duration: TimeInterval = delivery.isManualPaste ? 3.2 : 1.1
        guard afterWarning else {
            modeBadge.show(notice, duration: duration)
            return
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) { [weak self] in
            self?.modeBadge.show(notice, duration: duration)
        }
    }

    func isModelDownloaded(_ id: String) -> Bool {
        _ = modelCacheRevision
        return ModelCache.isDownloaded(id)
    }

    func canRemoveDownloadedModel(_ id: String) -> Bool {
        guard activity == .idle,
              selectedModelID != id,
              modelDownload?.modelID != id,
              ModelCache.isDownloaded(id)
        else { return false }

        switch modelState {
        case .ready, .needsAPIKey, .notDownloaded, .failed:
            return true
        case .starting, .warming:
            return false
        }
    }

    func removeDownloadedModel(_ id: String) {
        guard canRemoveDownloadedModel(id) else { return }
        let preparation = modelPreparationTask

        Task { [weak self] in
            if let preparation {
                await preparation.value
            }
            guard let self,
                  self.activity == .idle,
                  self.selectedModelID != id
            else { return }

            do {
                try ModelCache.removeDownload(for: id)
                modelCacheRevision &+= 1
                lastError = nil
            } catch {
                lastError = error.localizedDescription
            }
        }
    }

    func removeRetiredProModelDownload() {
        guard activity == .idle, isRetiredProModelDownloaded else { return }
        do {
            try ModelCache.removeDownload(for: Self.retiredProModelCacheID)
            modelCacheRevision &+= 1
            lastError = nil
        } catch {
            lastError = error.localizedDescription
        }
    }

    func saveOpenAIAPIKey(_ key: String) -> Bool {
        do {
            try KeychainStore.saveOpenAIAPIKey(key)
            openAIKeyConfigured = KeychainStore.openAIAPIKey() != nil
            instructClient = nil
            instructClientKey = nil
            lastError = nil
            if usesSelectedTranscriptionModel {
                prepareSelectedModel()
            }
            return true
        } catch {
            lastError = error.localizedDescription
            return false
        }
    }

    func saveGoogleAPIKey(_ key: String) -> Bool {
        do {
            try KeychainStore.saveGoogleAPIKey(key)
            googleAPIKeyConfigured = KeychainStore.googleAPIKey() != nil
            geminiClient = nil
            geminiClientKey = nil
            lastError = nil
            return true
        } catch {
            lastError = error.localizedDescription
            return false
        }
    }

    func setLaunchAtLogin(_ enabled: Bool) {
        do {
            if enabled {
                try SMAppService.mainApp.register()
            } else {
                try SMAppService.mainApp.unregister()
            }
            launchAtLogin = enabled
            lastError = nil
        } catch {
            launchAtLogin = SMAppService.mainApp.status == .enabled
            lastError = "Launch at login could not be changed: \(error.localizedDescription)"
        }
    }

    func setKeepMicrophoneActive(_ enabled: Bool) {
        guard activity == .idle, keepMicrophoneActive != enabled else { return }
        keepMicrophoneActive = enabled
        UserDefaults.standard.set(enabled, forKey: Self.keepMicrophoneActiveKey)
        lastError = nil

        if enabled, permissions.microphone {
            activateAudioCapture()
        } else if !enabled {
            capture.shutdown()
        }
    }

    func refreshMicrophoneRoutes() {
        microphoneRoutes = AudioInputRouter.inputRoutes()
    }

    func setExternalMicrophoneAllowed(_ route: AudioInputRoute, allowed: Bool) {
        guard activity == .idle, !route.isBuiltIn, !route.isBluetooth else { return }
        if allowed {
            allowedExternalMicrophoneUIDs.insert(route.uid)
            knownExternalMicrophoneNames[route.uid] = route.name
        } else {
            allowedExternalMicrophoneUIDs.remove(route.uid)
            knownExternalMicrophoneNames.removeValue(forKey: route.uid)
        }
        persistMicrophoneExceptions()
        restartAudioCaptureForRoutingChange()
    }

    func removeDisconnectedMicrophoneException(_ uid: String) {
        guard activity == .idle else { return }
        allowedExternalMicrophoneUIDs.remove(uid)
        knownExternalMicrophoneNames.removeValue(forKey: uid)
        persistMicrophoneExceptions()
        restartAudioCaptureForRoutingChange()
    }

    private func persistMicrophoneExceptions() {
        let defaults = UserDefaults.standard
        defaults.set(
            allowedExternalMicrophoneUIDs.sorted(),
            forKey: Self.allowedExternalMicrophoneUIDsKey
        )
        defaults.set(knownExternalMicrophoneNames, forKey: Self.knownExternalMicrophoneNamesKey)
    }

    private func restartAudioCaptureForRoutingChange() {
        lastError = nil
        capture.shutdown()
        capture.setAllowedExternalMicrophoneUIDs(allowedExternalMicrophoneUIDs)
        if keepMicrophoneActive, permissions.microphone {
            activateAudioCapture()
        }
    }

    @discardableResult
    func setHotkey(_ shortcut: HotkeyShortcut, for action: HotkeyAction) -> HotkeyAction? {
        guard shortcut.validationMessage == nil else { return nil }
        if let conflict = hotkeyConfiguration.action(
            conflictingWith: shortcut,
            excluding: action
        ) {
            return conflict
        }
        guard hotkeyConfiguration[action] != shortcut else { return nil }
        hotkeyConfiguration[action] = shortcut
        hotkeyConfiguration.save()
        hotkey.update(configuration: hotkeyConfiguration)
        return nil
    }

    func resetHotkeys() {
        guard hotkeyConfiguration != .default else { return }
        hotkeyConfiguration = .default
        hotkeyConfiguration.save()
        hotkey.update(configuration: hotkeyConfiguration)
    }

    @discardableResult
    func beginRecordingHotkey() -> Bool {
        guard activity == .idle else { return false }
        hotkey.stop()
        return true
    }

    func endRecordingHotkey() {
        startHotkeyIfPossible()
    }

    var microphoneRouteDescription: String {
        capture.activeInputName ?? capture.preferredInputName() ?? "System default microphone"
    }

    private func startHotkeyIfPossible() {
        guard permissions.accessibility else { return }
        do {
            try hotkey.start(configuration: hotkeyConfiguration) { [weak self] event in
                self?.handleHotkey(event)
            }
        } catch {
            lastError = error.localizedDescription
        }
    }

    private func activateAudioCapture() {
        do {
            try capture.activate()
        } catch {
            lastError = error.localizedDescription
        }
    }

    private func prepareSelectedModel() {
        let previousPreparation = modelPreparationTask
        previousPreparation?.cancel()
        let model = selectedModel

        guard usesSelectedTranscriptionModel else {
            modelState = .ready
            modelPreparationTask = Task { [runtime] in
                if let previousPreparation {
                    await previousPreparation.value
                }
                await runtime.release()
            }
            return
        }

        if !model.isLocal && !openAIKeyConfigured {
            modelState = .needsAPIKey
            modelPreparationTask = Task { [runtime] in
                if let previousPreparation {
                    await previousPreparation.value
                }
                await runtime.release()
            }
            return
        }

        if model.isLocal, !ModelCache.isDownloaded(model.id) {
            modelState = .notDownloaded
            modelPreparationTask = Task { [runtime] in
                if let previousPreparation {
                    await previousPreparation.value
                }
                await runtime.release()
            }
            return
        }

        modelState = .warming

        modelPreparationTask = Task { [weak self] in
            guard let self else { return }
            // Core ML specialization is not always immediately cancellable.
            // Waiting here prevents two model graphs from loading at once.
            if let previousPreparation {
                await previousPreparation.value
            }
            guard !Task.isCancelled else { return }
            do {
                try await runtime.prepare(model: model)
                guard !Task.isCancelled,
                      usesSelectedTranscriptionModel,
                      selectedModelID == model.id
                else { return }
                modelState = .ready
            } catch is CancellationError {
                return
            } catch TranscriptionError.missingAPIKey {
                guard usesSelectedTranscriptionModel, selectedModelID == model.id else { return }
                modelState = .needsAPIKey
            } catch TranscriptionError.modelNotDownloaded {
                guard usesSelectedTranscriptionModel, selectedModelID == model.id else { return }
                modelState = .notDownloaded
            } catch {
                guard usesSelectedTranscriptionModel, selectedModelID == model.id else { return }
                modelState = .failed(error.localizedDescription)
                lastError = error.localizedDescription
            }
        }
    }

    private func handleHotkey(_ event: HotkeyMonitor.Event) {
        lastError = nil
        switch event {
        case .pushToTalkBegan:
            guard activity == .idle, canToggle else {
                showMissingModelNotice()
                return
            }
            startRecording(mode: .pushToTalk)

        case .pushToTalkEnded:
            guard activity == .recording, recordingMode == .pushToTalk else { return }
            stopAndTranscribe()

        case .pushToTalkCancelled:
            guard activity == .recording, recordingMode == .pushToTalk else { return }
            cancelProPreparation()
            let recording = capture.stop(keepActive: keepMicrophoneActive)
            applyPendingAudioRouteChangeIfNeeded()
            capture.recycle(recording.samples)
            recordingMode = nil
            recordingSessionID = nil
            insertionTarget = nil
            recordingContext = nil
            activity = .idle
            overlay.hide(after: 0)

        case .pushToTalkPromoted:
            guard activity == .recording, recordingMode == .pushToTalk else {
                // Push-to-talk never started (for example, missing
                // permissions), so treat the chord as a plain toggle.
                toggleDictation()
                return
            }
            recordingMode = .toggle
            overlay.setLocked(true)

        case .toggle:
            if activity == .idle { showMissingModelNotice() }
            toggleDictation()

        case .toggleMode:
            guard activity == .idle else { return }
            let nextMode = dictationMode.next
            setDictationMode(nextMode)
            let suffix: String
            if needsProviderKey {
                suffix = nextMode == .chatGPT ? " · Sign in needed" : " · Key needed"
            } else if needsModelDownload {
                suffix = " · No model downloaded"
            } else if nextMode == .pro,
                      proModeEngine == .instruct,
                      modelState != .ready {
                suffix = " · Preparing model"
            } else {
                suffix = ""
            }
            modeBadge.show("\(nextMode.title) Mode\(suffix)")

        case .cycleProfile:
            guard activity == .idle, dictationMode == .pro else { return }
            let profile = profileStore.selectNext()
            modeBadge.show("Profile · \(profile.name)")

        case .pasteLast:
            pasteLastDictation()
        }
    }

    /// Without this, a shortcut pressed before any model is downloaded would
    /// do nothing at all.
    private func showMissingModelNotice() {
        guard activity == .idle, permissions.isComplete, needsModelDownload else { return }
        modeBadge.show(
            modelDownload == nil ? "Download a model first" : "Model still downloading"
        )
    }

    private func startRecording(mode: RecordingMode) {
        let target = TextInjector.captureTarget()
        do {
            try capture.start(prepareProDrafts: canPrepareProDrafts)
            let sessionID = UUID()
            recordingSessionID = sessionID
            insertionTarget = target
            recordingMode = mode
            activity = .recording
            overlay.show(.recording, locked: mode == .toggle)
            recordingContext = nil

            // Let the recording overlay commit its first frame before the
            // bounded Accessibility read. Audio is already running, and Fast
            // Mode never creates this task at all.
            if dictationMode == .pro, proContextEnabled {
                lastContextSummary = "Reading context…"
                Task { @MainActor [weak self] in
                    await Task.yield()
                    guard let self, self.recordingSessionID == sessionID else { return }
                    let context = AccessibilityContextReader.capture(from: target)
                    guard self.recordingSessionID == sessionID else { return }
                    self.recordingContext = context
                    if let context {
                        let focusedCount = context.focusedTextCharacterCount
                        let nearbyCount = context.nearbyText.count
                        self.lastContextSummary = context.textCharacterCount > 0
                            ? "\(context.applicationName) · \(focusedCount.formatted()) in editor + \(nearbyCount.formatted()) nearby"
                            : "\(context.applicationName) · no readable text"
                    } else {
                        self.lastContextSummary = "No readable context found"
                    }
                }
            } else if dictationMode == .pro {
                lastContextSummary = "Context is turned off"
            }
            prewarmCloudConnections()
            startProPreparation(sessionID: sessionID)
        } catch {
            if !keepMicrophoneActive {
                capture.shutdown()
            }
            lastError = error.localizedDescription
            overlay.show(.error)
            overlay.hide(after: 0.8)
        }
    }

    /// Opens every connection the release will need while the user speaks,
    /// so the requests after release skip DNS, TCP and TLS setup. Nothing here
    /// sends audio, text or credentials.
    private func prewarmCloudConnections() {
        if usesSelectedTranscriptionModel, case .openAI = selectedModel.backend {
            let runtime = runtime
            Task.detached(priority: .userInitiated) { await runtime.prewarm() }
        }
        switch dictationMode {
        case .fast:
            break
        case .chatGPT:
            // Also renew a nearly expired token now, not after release.
            chatGPTClient.prewarm()
            let auth = chatGPTAuth
            Task.detached(priority: .userInitiated) { await auth.renewIfNeededSoon() }
        case .pro:
            switch proModeEngine {
            case .instruct: (try? openAITextClient())?.prewarm()
            case .geminiTranscribe: (try? geminiTranscriptionClient())?.prewarm()
            }
        }
    }

    private var canPrepareProDrafts: Bool {
        guard prepareProDuringRecording, dictationMode == .pro, proModeEngine == .instruct else {
            return false
        }
        switch selectedModel.backend {
        case .localPhonon, .localTinyASR, .localParakeet: return true
        case .localCohere, .localWhisper, .openAI: return false
        }
    }

    private func startProPreparation(sessionID: UUID) {
        cancelProPreparation()
        guard canPrepareProDrafts else { return }
        let draft = ProCleanupDraft()
        proCleanupDraft = draft
        let modelID = selectedModelID
        let deadline = ProcessInfo.processInfo.systemUptime + Double(ProPauseDetector.maximumSeconds)
        proPreparationTask = Task { [weak self] in
            var attempts = 0
            while !Task.isCancelled,
                  attempts < ProPauseDetector.maximumDrafts,
                  ProcessInfo.processInfo.systemUptime < deadline {
                do {
                    try await Task.sleep(for: .milliseconds(200))
                    guard let self, self.recordingSessionID == sessionID else { return }
                    guard let samples = self.capture.proDraftSnapshot() else { continue }
                    attempts += 1
                    let context = self.recordingContext
                    let profilePrompt = self.profileStore.selectedProfile.prompt
                    let raw = try await self.runtime.transcribe(samples: samples, modelID: modelID)
                    try Task.checkCancellation()
                    guard self.recordingSessionID == sessionID else { return }
                    let client = try self.openAITextClient()
                    let input = ProCleanupDraft.Input(
                        transcript: raw, context: context, profilePrompt: profilePrompt
                    )
                    draft.start(input) {
                        try await client.polish(raw, context: context, profilePrompt: profilePrompt)
                    }
                } catch {
                    // Speculation is optional. A failed decode never changes
                    // the recording or prevents the authoritative final pass.
                    if Task.isCancelled { return }
                }
            }
        }
    }

    private func cancelProPreparation() {
        proPreparationTask?.cancel()
        proPreparationTask = nil
        proCleanupDraft?.cancel()
        proCleanupDraft = nil
    }

    private func geminiTranscriptionClient() throws -> GeminiTranscriptionClient {
        guard let apiKey = KeychainStore.googleAPIKey(), !apiKey.isEmpty else {
            throw GeminiTranscriptionError.missingAPIKey
        }
        if geminiClient == nil || geminiClientKey != apiKey {
            geminiClient = GeminiTranscriptionClient(apiKey: apiKey)
            geminiClientKey = apiKey
        }
        guard let geminiClient else { throw GeminiTranscriptionError.invalidResponse }
        return geminiClient
    }

    private func openAITextClient() throws -> OpenAITextClient {
        guard let apiKey = KeychainStore.openAIAPIKey(), !apiKey.isEmpty else {
            throw ProTranscriptionError.missingAPIKey
        }
        if instructClient == nil || instructClientKey != apiKey {
            instructClient = OpenAITextClient(apiKey: apiKey)
            instructClientKey = apiKey
        }
        guard let instructClient else { throw ProTranscriptionError.invalidResponse }
        return instructClient
    }

    private func stopAndTranscribe() {
        let started = ProcessInfo.processInfo.systemUptime
        let recording = capture.stop(keepActive: keepMicrophoneActive)
        applyPendingAudioRouteChangeIfNeeded()
        let captureDuration = ProcessInfo.processInfo.systemUptime - started
        let preparationTask = proPreparationTask
        preparationTask?.cancel()
        proPreparationTask = nil
        let cleanupDraft = proCleanupDraft
        recordingMode = nil
        recordingSessionID = nil
        let insertionTarget = self.insertionTarget
        self.insertionTarget = nil
        let context = recordingContext
        recordingContext = nil
        let model = selectedModel
        let dictationMode = self.dictationMode
        let proModeEngine = self.proModeEngine
        let proProfile = profileStore.selectedProfile

        if let integrityIssue = recording.integrityIssue {
            cancelProPreparation()
            capture.recycle(recording.samples)
            lastError = integrityIssue
            activity = .idle
            overlay.show(.error)
            overlay.hide(after: 0.9)
            return
        }

        guard recording.duration >= 0.16, recording.rms >= 0.0025 else {
            cancelProPreparation()
            capture.recycle(recording.samples)
            activity = .idle
            overlay.hide()
            return
        }

        activity = .transcribing
        overlay.show(.transcribing)

        transcriptionTask = Task { [weak self] in
            guard let self else { return }
            defer {
                capture.recycle(recording.samples)
                cleanupDraft?.cancel()
                if proCleanupDraft === cleanupDraft { proCleanupDraft = nil }
            }
            do {
                let waitStarted = ProcessInfo.processInfo.systemUptime
                // Do not run two decodes against the same local backend.
                await preparationTask?.value
                try Task.checkCancellation()
                let preparationDuration = ProcessInfo.processInfo.systemUptime - waitStarted
                let result = try await transcribe(
                    samples: recording.samples,
                    model: model,
                    mode: dictationMode,
                    proEngine: proModeEngine,
                    context: context,
                    profile: proProfile,
                    cleanupDraft: cleanupDraft
                )
                guard !Task.isCancelled else { return }
                let transcript = result.text
                lastCompletedTranscript = transcript
                var insertion = transcript
                if appendTrailingSpace, !insertion.isEmpty {
                    insertion.append(" ")
                }
                let insertionStarted = ProcessInfo.processInfo.systemUptime
                let insertionResult = await TextInjector.inject(
                    insertion,
                    into: insertionTarget
                )
                let latency = ProcessInfo.processInfo.systemUptime - started
                lastLatency = latency
                let breakdown = DictationLatency(
                    total: latency,
                    capture: captureDuration,
                    preparation: preparationDuration,
                    transcription: result.transcriptionDuration,
                    cleanup: result.cleanupDuration,
                    insertion: ProcessInfo.processInfo.systemUptime - insertionStarted,
                    reusedCleanup: result.reusedCleanup
                )
                lastLatencyBreakdown = breakdown
                breakdown.log()
                let warning = insertionResult.errorMessage
                    ?? result.warning
                    ?? (recording.wasTruncated
                    ? "The five-minute recording limit was reached."
                    : nil)
                if let warning {
                    lastError = warning
                }
                activity = .idle
                if warning != nil {
                    overlay.show(.error)
                    overlay.hide(after: 0.9)
                } else {
                    overlay.hide()
                }
                announce(insertionResult, afterWarning: warning != nil)
                // Persistence is deliberately enqueued only after the result
                // has been injected and the latency-sensitive work is over.
                history.enqueue(
                    samples: recording.samples,
                    transcript: transcript,
                    modelID: historyModelID(
                        model,
                        mode: dictationMode,
                        proEngine: proModeEngine
                    ),
                    modelName: historyModelName(
                        model,
                        mode: dictationMode,
                        proEngine: proModeEngine,
                        profile: proProfile
                    ),
                    duration: recording.duration,
                    latency: latency,
                    errorMessage: warning
                )
            } catch {
                guard !Task.isCancelled else { return }
                let message = error.localizedDescription
                lastError = message
                activity = .idle
                overlay.show(.error)
                overlay.hide(after: 0.9)
                history.enqueue(
                    samples: recording.samples,
                    transcript: "",
                    modelID: historyModelID(
                        model,
                        mode: dictationMode,
                        proEngine: proModeEngine
                    ),
                    modelName: historyModelName(
                        model,
                        mode: dictationMode,
                        proEngine: proModeEngine,
                        profile: proProfile
                    ),
                    duration: recording.duration,
                    latency: nil,
                    errorMessage: message
                )
            }
        }
    }

    private func transcribe(
        samples: [Float],
        model: TranscriptionModel,
        mode: DictationMode,
        proEngine: ProModeEngine,
        context: AccessibilityContextSnapshot?,
        profile: ProProfile,
        cleanupDraft: ProCleanupDraft? = nil
    ) async throws -> DictationTranscriptionResult {
        let started = ProcessInfo.processInfo.systemUptime
        switch mode {
        case .fast:
            let transcript = try await runtime.transcribe(samples: samples, modelID: model.id)
            return DictationTranscriptionResult(
                text: transcript,
                transcriptionDuration: ProcessInfo.processInfo.systemUptime - started
            )
        case .chatGPT:
            do {
                let transcript = try await chatGPTClient.transcribe(samples: samples)
                return DictationTranscriptionResult(
                    text: transcript,
                    transcriptionDuration: ProcessInfo.processInfo.systemUptime - started
                )
            } catch let error as ChatGPTError
                where error == .sessionExpired || error == .signInRequired {
                chatGPTAccount = nil
                throw error
            }
        case .pro:
            break
        }

        switch proEngine {
        case .instruct:
            let rawTranscript = try await runtime.transcribe(
                samples: samples,
                modelID: model.id
            )
            try Task.checkCancellation()
            let transcriptionDuration = ProcessInfo.processInfo.systemUptime - started
            let instructClient = try openAITextClient()
            let cleanupStarted = ProcessInfo.processInfo.systemUptime
            do {
                let input = ProCleanupDraft.Input(
                    transcript: rawTranscript, context: context, profilePrompt: profile.prompt
                )
                let polished = try await (cleanupDraft ?? ProCleanupDraft()).resolve(input) {
                    try await instructClient.polish(
                        rawTranscript, context: context, profilePrompt: profile.prompt
                    )
                }
                return DictationTranscriptionResult(
                    text: polished.text,
                    transcriptionDuration: transcriptionDuration,
                    cleanupDuration: ProcessInfo.processInfo.systemUptime - cleanupStarted,
                    reusedCleanup: polished.reused
                )
            } catch {
                if Task.isCancelled { throw CancellationError() }
                return DictationTranscriptionResult(
                    text: rawTranscript,
                    warning: "Instruct Pro cleanup was unavailable, so the Fast transcript was inserted. \(error.localizedDescription)",
                    transcriptionDuration: transcriptionDuration,
                    cleanupDuration: ProcessInfo.processInfo.systemUptime - cleanupStarted
                )
            }

        case .geminiTranscribe:
            let transcript = try await geminiTranscriptionClient().transcribe(
                samples: samples,
                customVocabulary: GeminiVocabulary.terms(
                    profileText: profile.prompt,
                    context: context
                )
            )
            return DictationTranscriptionResult(
                text: transcript,
                transcriptionDuration: ProcessInfo.processInfo.systemUptime - started
            )
        }
    }

    private func audioDevicesDidChange() {
        refreshMicrophoneRoutes()
        guard !capture.isUsingPreferredInput() else { return }
        guard activity == .recording else {
            if keepMicrophoneActive { restartAudioCaptureForRoutingChange() }
            return
        }
        hasPendingAudioRouteChange = true
    }

    private func applyPendingAudioRouteChangeIfNeeded() {
        guard hasPendingAudioRouteChange else { return }
        hasPendingAudioRouteChange = false
        if keepMicrophoneActive {
            restartAudioCaptureForRoutingChange()
        }
    }

    private func historyModelID(
        _ model: TranscriptionModel,
        mode: DictationMode,
        proEngine: ProModeEngine
    ) -> String {
        switch mode {
        case .fast: return model.id
        case .chatGPT: return ChatGPTTranscriptionClient.modelIdentifier
        case .pro: break
        }
        switch proEngine {
        case .instruct:
            return "\(model.id)+openai.\(OpenAITextClient.model)"
        case .geminiTranscribe:
            return "google.\(GeminiTranscriptionClient.model)"
        }
    }

    private func historyModelName(
        _ model: TranscriptionModel,
        mode: DictationMode,
        proEngine: ProModeEngine,
        profile: ProProfile
    ) -> String {
        switch mode {
        case .fast: return model.name
        case .chatGPT: return ChatGPTTranscriptionClient.displayName
        case .pro: break
        }
        switch proEngine {
        case .instruct:
            return "\(model.name) · Instruct Pro · \(profile.name)"
        case .geminiTranscribe:
            return "Gemini 3.5 Transcribe · Pro · \(profile.name)"
        }
    }
}
