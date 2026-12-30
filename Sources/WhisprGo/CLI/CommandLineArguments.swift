import Foundation

enum CommandLineRequest: Equatable {
    case help
    case version
    case modes
    case transcribe(TranscribeOptions)
}

struct TranscribeOptions: Equatable {
    static let defaultChunkSeconds = 120.0

    var inputs: [String] = []
    /// nil uses the mode selected in the app.
    var mode: DictationMode?
    /// nil uses the Pro engine selected in the app.
    var proEngine: ProModeEngine?
    /// nil uses the transcription model selected in the app.
    var modelID: String?
    /// Models are only downloaded when asked for.
    var downloadsModel = false
    /// nil uses the Pro profile selected in the app.
    var profileName: String?
    var outputDirectory: String?
    var timestamps = false
    var chunkSeconds = defaultChunkSeconds
    /// nil picks a default for the mode.
    var jobs: Int?
    var overwrite = false
    var quiet = false
}

struct CommandLineUsageError: LocalizedError, Equatable {
    let message: String
    var errorDescription: String? { message }
}

enum CommandLineArguments {
    static let subcommands: Set<String> = [
        "transcribe", "modes", "help", "version", "--help", "-h", "--version",
    ]

    static func parse(_ arguments: [String]) throws -> CommandLineRequest {
        guard let command = arguments.first else { return .help }
        let rest = Array(arguments.dropFirst())
        switch command {
        case "help", "--help", "-h":
            return .help
        case "version", "--version":
            return .version
        case "modes":
            guard rest.isEmpty else { throw usage("'modes' takes no arguments.") }
            return .modes
        case "transcribe":
            return .transcribe(try parseTranscribe(rest))
        default:
            throw usage("Unknown command '\(command)'.")
        }
    }

    private static func parseTranscribe(_ arguments: [String]) throws -> TranscribeOptions {
        var options = TranscribeOptions()
        var index = 0
        var onlyInputs = false

        func value(for flag: String) throws -> String {
            index += 1
            guard index < arguments.count else { throw usage("\(flag) needs a value.") }
            return arguments[index]
        }

        while index < arguments.count {
            let argument = arguments[index]
            if onlyInputs || !argument.hasPrefix("-") || argument == "-" {
                options.inputs.append(argument)
                index += 1
                continue
            }

            // Accept --flag=value as well as --flag value.
            var flag = argument
            var inlineValue: String?
            if argument.hasPrefix("--"), let equals = argument.firstIndex(of: "=") {
                flag = String(argument[..<equals])
                inlineValue = String(argument[argument.index(after: equals)...])
            }
            func flagValue() throws -> String {
                if let inlineValue { return inlineValue }
                return try value(for: flag)
            }

            switch flag {
            case "--":
                onlyInputs = true
            case "-m", "--mode":
                let (mode, engine) = try parseMode(flagValue())
                options.mode = mode
                if let engine { options.proEngine = engine }
            case "--pro-engine", "--engine":
                options.proEngine = try parseProEngine(flagValue())
            case "--model":
                let id = try flagValue()
                guard ModelCatalog.all.contains(where: { $0.id == id }) else {
                    throw usage("Unknown model '\(id)'. Run 'whisprgo modes' to list models.")
                }
                options.modelID = id
            case "--download":
                options.downloadsModel = true
            case "-p", "--profile":
                options.profileName = try flagValue()
            case "-o", "--output":
                options.outputDirectory = try flagValue()
            case "-t", "--timestamps":
                options.timestamps = true
            case "--chunk":
                let raw = try flagValue()
                guard let seconds = Double(raw), seconds >= 15, seconds <= 600 else {
                    throw usage("--chunk must be between 15 and 600 seconds.")
                }
                options.chunkSeconds = seconds
            case "-j", "--jobs":
                let raw = try flagValue()
                guard let jobs = Int(raw), (1...16).contains(jobs) else {
                    throw usage("--jobs must be between 1 and 16.")
                }
                options.jobs = jobs
            case "-f", "--overwrite", "--force":
                options.overwrite = true
            case "-q", "--quiet":
                options.quiet = true
            default:
                throw usage("Unknown option '\(argument)'.")
            }
            index += 1
        }

        guard !options.inputs.isEmpty else {
            throw usage("Give at least one audio or video file, or a folder.")
        }
        return options
    }

    /// `instruct` and `gemini` are shortcuts for Pro with that engine.
    static func parseMode(_ raw: String) throws -> (DictationMode, ProModeEngine?) {
        switch raw.lowercased() {
        case "fast": return (.fast, nil)
        case "pro": return (.pro, nil)
        case "chatgpt", "gpt": return (.chatGPT, nil)
        case "instruct": return (.pro, .instruct)
        case "gemini": return (.pro, .geminiTranscribe)
        default:
            throw usage("Unknown mode '\(raw)'. Use fast, pro, chatgpt, instruct, or gemini.")
        }
    }

    static func parseProEngine(_ raw: String) throws -> ProModeEngine {
        switch raw.lowercased() {
        case "instruct": return .instruct
        case "gemini", "geminitranscribe": return .geminiTranscribe
        default: throw usage("Unknown Pro engine '\(raw)'. Use instruct or gemini.")
        }
    }

    private static func usage(_ message: String) -> CommandLineUsageError {
        CommandLineUsageError(message: message)
    }

    static let helpText = """
    WhisprGo command line

    USAGE
      whisprgo transcribe [options] <file or folder>...
      whisprgo modes
      whisprgo --version

    Transcribes audio and video files with the same modes as dictation. Folders
    are searched recursively. Long recordings are split at quiet moments.

    OPTIONS
      -m, --mode <mode>      fast, pro, chatgpt (or instruct / gemini for Pro
                             with that engine). Default: the app's current mode.
          --pro-engine <e>   instruct or gemini. Default: the app's Pro engine.
          --model <id>       Transcription model for Fast and Instruct Pro.
                             Default: the app's model. See 'whisprgo modes'.
          --download         Download the model first if this Mac lacks it.
      -p, --profile <name>   Pro profile. Default: the app's selected profile.
      -o, --output <dir>     Write <name>.txt files here (folder structure is
                             kept). Without it, one file prints to stdout and
                             several files get a .txt next to each source.
      -t, --timestamps       Start each section with [hh:mm:ss].
          --chunk <seconds>  Section length, 15 to 600. Default: 120.
      -j, --jobs <n>         Sections sent at once in cloud modes, 1 to 16.
      -f, --overwrite        Redo files that already have a transcript.
      -q, --quiet            No progress on stderr.

    ChatGPT mode uses the sign-in from WhisprGo Settings. Instruct Pro and
    Gemini use the API keys saved there (or OPENAI_API_KEY / GEMINI_API_KEY).
    Files AVFoundation cannot read (AVI, MKV, WebM...) are decoded with ffmpeg
    when it is installed.

    EXAMPLES
      whisprgo transcribe --mode chatgpt lecture.mp4 > lecture.txt
      whisprgo transcribe -m chatgpt -t -o ~/Transcripts ~/Desktop/Course
    """
}
