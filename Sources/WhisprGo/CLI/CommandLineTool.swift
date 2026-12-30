import Foundation

/// `whisprgo` on the command line. Runs inside the app's own executable so it
/// shares the Keychain items, model downloads, and settings of the app.
enum CommandLineTool {
    static func handles(_ arguments: [String]) -> Bool {
        guard let first = arguments.first else { return false }
        return CommandLineArguments.subcommands.contains(first)
    }

    static func runAndExit(arguments: [String]) -> Never {
        relaunchFromAppBundleIfSymlinked()
        // Progress lines must reach a terminal immediately.
        setvbuf(stdout, nil, _IOLBF, 0)
        Task {
            let status = await run(arguments: arguments)
            exit(status)
        }
        dispatchMain()
    }

    static func run(arguments: [String]) async -> Int32 {
        let request: CommandLineRequest
        do {
            request = try CommandLineArguments.parse(arguments)
        } catch {
            Console.error("whisprgo: \(error.localizedDescription)")
            Console.error("Run 'whisprgo help' for usage.")
            return 64
        }

        switch request {
        case .help:
            print(CommandLineArguments.helpText)
            return 0
        case .version:
            print("WhisprGo \(appVersion)")
            return 0
        case .modes:
            await printModes()
            return 0
        case let .transcribe(options):
            return await FileTranscriptionJob(options: options).run()
        }
    }

    /// `whisprgo` is normally a symlink into WhisprGo.app. MLX locates its
    /// Metal kernels relative to the unresolved executable path, so run the
    /// real executable inside the bundle instead.
    private static func relaunchFromAppBundleIfSymlinked() {
        var size = UInt32(PATH_MAX)
        var buffer = [CChar](repeating: 0, count: Int(size))
        guard _NSGetExecutablePath(&buffer, &size) == 0,
              let resolved = realpath(buffer, nil)
        else { return }
        defer { free(resolved) }
        let launched = String(cString: buffer)
        let real = String(cString: resolved)
        guard (launched as NSString).standardizingPath != real,
              real.hasSuffix(".app/Contents/MacOS/WhisprGo")
        else { return }

        let argv = ([real] + CommandLine.arguments.dropFirst()).map { strdup($0) } + [nil]
        execv(real, argv)
        // execv only returns on failure; continue in this process.
    }

    static var appVersion: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "dev"
    }

    private static func printModes() async {
        let settings = await AppSettingsSnapshot.load()
        let account = await ChatGPTAuth.shared.account
        let openAIKey = KeychainStore.openAIAPIKey()?.isEmpty == false
        let googleKey = KeychainStore.googleAPIKey()?.isEmpty == false

        func marker(_ ready: Bool) -> String { ready ? "ready" : "not set up" }
        let chatGPTStatus = account.map { summary in
            ["signed in", summary.email, summary.planTitle].compactMap { $0 }.joined(separator: " · ")
        } ?? "not signed in (WhisprGo Settings → ChatGPT)"

        print("""
        MODES (app default: \(settings.mode.title.lowercased()))
          fast      \(settings.model.name)\(settings.model.isLocal ? " on device" : " (OpenAI API: \(marker(openAIKey)))")
          pro       Pro engine: \(settings.proEngine.title) (app default)
            instruct  \(settings.model.name) + \(OpenAITextClient.model) cleanup · OpenAI key: \(marker(openAIKey))
            gemini    \(GeminiTranscriptionClient.model) · Google key: \(marker(googleKey))
          chatgpt   \(chatGPTStatus)

        PRO PROFILES
        """)
        for profile in settings.profiles {
            let selected = profile.id == settings.profile.id ? " (selected)" : ""
            print("  \(profile.name)\(selected)")
        }
        print("\nMODELS (--model, for fast and instruct; --download fetches a missing one)")
        for model in ModelCatalog.all {
            let state: String
            if model.isLocal {
                state = ModelCache.isDownloaded(model.id) ? "downloaded" : "not downloaded · \(model.sizeLabel ?? "")"
            } else {
                state = "OpenAI API key"
            }
            let selected = model.id == settings.model.id ? "  ← app default" : ""
            print("  \(model.id.padding(toLength: 30, withPad: " ", startingAt: 0)) \(model.name) · \(state)\(selected)")
        }
    }
}

/// The app's persisted choices, read the same way `DictationEngine` reads
/// them, without starting the engine.
struct AppSettingsSnapshot: Sendable {
    let mode: DictationMode
    let proEngine: ProModeEngine
    let model: TranscriptionModel
    let profile: ProProfile
    let profiles: [ProProfile]

    static var defaults: UserDefaults {
        if Bundle.main.bundleIdentifier == "com.whisprgo.app" { return .standard }
        // Run outside the app bundle (for example from .build/release).
        return UserDefaults(suiteName: "com.whisprgo.app") ?? .standard
    }

    @MainActor
    static func load() -> AppSettingsSnapshot {
        let defaults = defaults
        let store = ProProfileStore(defaults: defaults)
        return AppSettingsSnapshot(
            mode: DictationMode(rawValue: defaults.string(forKey: "dictationMode") ?? "") ?? .fast,
            proEngine: ProModeEngine(rawValue: defaults.string(forKey: "proModeEngine") ?? "")
                ?? .defaultEngine,
            model: ModelCatalog.model(
                id: defaults.string(forKey: "selectedModelID") ?? ModelCatalog.defaultModelID
            ),
            profile: store.selectedProfile,
            profiles: store.profiles
        )
    }
}

enum Console {
    static let isInteractive = isatty(fileno(Darwin.stderr)) != 0
    private static let lock = NSLock()
    private static var statusVisible = false

    private static var seenWarnings = Set<String>()

    /// True the first time a warning is seen, so a batch does not repeat the
    /// same cleanup failure for every section.
    static func isFirstWarning(_ warning: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return seenWarnings.insert(warning).inserted
    }

    static func error(_ message: String) {
        lock.lock()
        defer { lock.unlock() }
        clearStatusLocked()
        FileHandle.standardError.write(Data((message + "\n").utf8))
    }

    /// A transient one-line status, redrawn in place on a terminal.
    static func status(_ message: String) {
        guard isInteractive else { return }
        lock.lock()
        defer { lock.unlock() }
        let width = 120
        let line = message.count > width ? String(message.prefix(width - 1)) + "…" : message
        FileHandle.standardError.write(Data("\r\u{1B}[2K\(line)".utf8))
        statusVisible = true
    }

    static func clearStatus() {
        lock.lock()
        defer { lock.unlock() }
        clearStatusLocked()
    }

    private static func clearStatusLocked() {
        guard statusVisible else { return }
        FileHandle.standardError.write(Data("\r\u{1B}[2K".utf8))
        statusVisible = false
    }
}

/// One `whisprgo transcribe` invocation.
struct FileTranscriptionJob {
    let options: TranscribeOptions

    private struct WorkItem {
        let source: URL
        /// nil prints to stdout.
        let destination: URL?
    }

    private enum FatalError: Error {
        case stop(String)
    }

    func run() async -> Int32 {
        let items: [WorkItem]
        do {
            items = try plan()
        } catch {
            Console.error("whisprgo: \(error.localizedDescription)")
            return 66
        }
        guard !items.isEmpty else {
            Console.error("whisprgo: no audio or video files found.")
            return 66
        }

        let settings = await AppSettingsSnapshot.load()
        let profile: ProProfile
        if let name = options.profileName {
            guard let match = settings.profiles.first(where: {
                $0.name.compare(name, options: [.caseInsensitive, .diacriticInsensitive]) == .orderedSame
            }) else {
                let names = settings.profiles.map(\.name).joined(separator: ", ")
                Console.error("whisprgo: no Pro profile named '\(name)'. Profiles: \(names)")
                return 64
            }
            profile = match
        } else {
            profile = settings.profile
        }

        let engine = FileTranscriptionEngine(configuration: .init(
            mode: options.mode ?? settings.mode,
            proEngine: options.proEngine ?? settings.proEngine,
            model: options.modelID.map(ModelCatalog.model(id:)) ?? settings.model,
            profile: profile,
            allowsModelDownload: options.downloadsModel
        ))
        let jobs = options.jobs ?? engine.defaultJobs

        let pending = items.filter { item in
            guard let destination = item.destination, !options.overwrite else { return true }
            return !FileManager.default.fileExists(atPath: destination.path)
        }
        let skipped = items.count - pending.count
        if !options.quiet {
            var line = "WhisprGo \(engine.summary) · \(pending.count) file\(pending.count == 1 ? "" : "s")"
            if skipped > 0 { line += " (\(skipped) already transcribed, skipped; -f redoes them)" }
            Console.error(line)
        }
        guard !pending.isEmpty else { return 0 }

        do {
            try await engine.prepare { message in
                if !options.quiet { Console.status(message) }
            }
            Console.clearStatus()
        } catch {
            Console.clearStatus()
            Console.error("whisprgo: \(error.localizedDescription)")
            return 69
        }

        var failures = 0
        let started = Date()
        for (index, item) in pending.enumerated() {
            let label = "[\(index + 1)/\(pending.count)] \(displayName(item.source))"
            do {
                let transcript = try await transcribe(item.source, engine: engine, jobs: jobs, label: label)
                try deliver(transcript, to: item.destination)
                Console.clearStatus()
                if !options.quiet {
                    let target = item.destination.map { " → \(displayPath($0))" } ?? ""
                    Console.error("✓ \(label)\(target)")
                }
            } catch let FatalError.stop(message) {
                Console.error("✗ \(label): \(message)")
                Console.error("whisprgo: stopped. Fix the problem above and run the same command again; finished files are kept.")
                return 69
            } catch {
                failures += 1
                Console.error("✗ \(label): \(error.localizedDescription)")
            }
        }

        if !options.quiet, pending.count > 1 {
            let elapsed = Int(Date().timeIntervalSince(started))
            Console.error("Done: \(pending.count - failures) transcribed, \(failures) failed, \(elapsed / 60)m \(elapsed % 60)s.")
        }
        return failures == 0 ? 0 : 1
    }

    // MARK: - Planning

    private func plan() throws -> [WorkItem] {
        let fileManager = FileManager.default
        let outputRoot = options.outputDirectory.map {
            URL(fileURLWithPath: ($0 as NSString).expandingTildeInPath).standardizedFileURL
        }
        var sources: [(file: URL, relative: String)] = []

        for input in options.inputs {
            let url = URL(fileURLWithPath: (input as NSString).expandingTildeInPath).standardizedFileURL
            var isDirectory: ObjCBool = false
            guard fileManager.fileExists(atPath: url.path, isDirectory: &isDirectory) else {
                throw CommandLineUsageError(message: "No such file or folder: \(input)")
            }
            if isDirectory.boolValue {
                let found = mediaFiles(in: url)
                let folderName = url.lastPathComponent
                for file in found {
                    let relative = String(file.path.dropFirst(url.path.count + 1))
                    sources.append((file, folderName + "/" + relative))
                }
            } else {
                sources.append((url, url.lastPathComponent))
            }
        }

        let printsToStdout = outputRoot == nil && sources.count == 1 && !isDirectoryInput
        return sources.map { source in
            if printsToStdout { return WorkItem(source: source.file, destination: nil) }
            let destination: URL
            if let outputRoot {
                destination = outputRoot
                    .appendingPathComponent((source.relative as NSString).deletingPathExtension)
                    .appendingPathExtension("txt")
            } else {
                destination = source.file.deletingPathExtension().appendingPathExtension("txt")
            }
            return WorkItem(source: source.file, destination: destination)
        }
    }

    private var isDirectoryInput: Bool {
        options.inputs.contains { input in
            var isDirectory: ObjCBool = false
            let path = (input as NSString).expandingTildeInPath
            return FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory)
                && isDirectory.boolValue
        }
    }

    private func mediaFiles(in folder: URL) -> [URL] {
        guard let enumerator = FileManager.default.enumerator(
            at: folder,
            includingPropertiesForKeys: [.isRegularFileKey],
            options: [.skipsHiddenFiles, .skipsPackageDescendants]
        ) else { return [] }
        var files: [URL] = []
        for case let url as URL in enumerator
            where MediaAudioDecoder.mediaExtensions.contains(url.pathExtension.lowercased()) {
            files.append(url.standardizedFileURL)
        }
        return files.sorted {
            $0.path.localizedStandardCompare($1.path) == .orderedAscending
        }
    }

    // MARK: - Transcription

    private func transcribe(
        _ source: URL,
        engine: FileTranscriptionEngine,
        jobs: Int,
        label: String
    ) async throws -> String {
        if !options.quiet { Console.status("\(label) · decoding audio…") }
        let samples = try await MediaAudioDecoder.decode(source)
        let ranges = SectionSplitter.ranges(for: samples, targetSeconds: options.chunkSeconds)
        let total = ranges.count
        let duration = formatTimestamp(Double(samples.count) / Double(MediaAudioDecoder.sampleRate))

        var texts = [String?](repeating: nil, count: total)
        var completed = 0
        func report() {
            if !options.quiet {
                Console.status("\(label) · \(duration) · section \(completed)/\(total)")
            }
        }
        report()

        try await withThrowingTaskGroup(of: (Int, String).self) { group in
            var next = 0
            func enqueue() {
                guard next < total else { return }
                let index = next
                next += 1
                let range = ranges[index]
                let slice = samples[range]
                group.addTask {
                    if SectionSplitter.isSilent(slice) { return (index, "") }
                    return (index, try await transcribeSection(Array(slice), engine: engine, label: label, index: index))
                }
            }
            for _ in 0..<min(jobs, total) { enqueue() }
            while let (index, text) = try await group.next() {
                texts[index] = text
                completed += 1
                report()
                enqueue()
            }
        }

        var sections: [String] = []
        for (index, range) in ranges.enumerated() {
            let text = (texts[index] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { continue }
            if options.timestamps {
                let seconds = Double(range.lowerBound) / Double(MediaAudioDecoder.sampleRate)
                sections.append("[\(formatTimestamp(seconds))] \(text)")
            } else {
                sections.append(text)
            }
        }
        return sections.joined(separator: "\n\n") + "\n"
    }

    private func transcribeSection(
        _ samples: [Float],
        engine: FileTranscriptionEngine,
        label: String,
        index: Int
    ) async throws -> String {
        let maximumAttempts = 5
        var attempt = 1
        while true {
            do {
                let result = try await engine.transcribe(section: samples)
                if let warning = result.warning, !options.quiet, Console.isFirstWarning(warning) {
                    Console.error("  ! \(label) section \(index + 1): \(warning) (Repeats are not shown.)")
                }
                return result.text
            } catch {
                if Self.isFatal(error) {
                    throw FatalError.stop(error.localizedDescription)
                }
                guard attempt < maximumAttempts, FileTranscriptionEngine.isRetryable(error) else {
                    throw error
                }
                let delay = min(60, pow(2, Double(attempt)) * 2)
                if !options.quiet {
                    Console.error("  ! \(label) section \(index + 1): \(error.localizedDescription) Retrying in \(Int(delay))s.")
                }
                try await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
                attempt += 1
            }
        }
    }

    /// Errors that would fail every remaining file the same way.
    private static func isFatal(_ error: Error) -> Bool {
        if let error = error as? ChatGPTError {
            switch error {
            case .signInRequired, .sessionExpired, .service(401), .service(403): return true
            default: return false
            }
        }
        if let error = error as? TranscriptionError, case .missingAPIKey = error { return true }
        if let error = error as? GeminiTranscriptionError, case .missingAPIKey = error { return true }
        if let error = error as? ProTranscriptionError, case .missingAPIKey = error { return true }
        return false
    }

    // MARK: - Output

    private func deliver(_ transcript: String, to destination: URL?) throws {
        guard let destination else {
            Console.clearStatus()
            FileHandle.standardOutput.write(Data(transcript.utf8))
            return
        }
        try FileManager.default.createDirectory(
            at: destination.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data(transcript.utf8).write(to: destination, options: .atomic)
    }

    private func displayName(_ url: URL) -> String {
        url.lastPathComponent
    }

    private func displayPath(_ url: URL) -> String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        return url.path.hasPrefix(home) ? "~" + url.path.dropFirst(home.count) : url.path
    }
}

func formatTimestamp(_ seconds: Double) -> String {
    let total = max(0, Int(seconds))
    return String(format: "%02d:%02d:%02d", total / 3600, total % 3600 / 60, total % 60)
}
