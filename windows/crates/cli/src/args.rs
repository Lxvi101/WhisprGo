//! Command line parsing, mirroring the Mac app's `whisprgo` command.

use whisprgo_core::{DictationMode, ModelCatalog, ProModeEngine};

#[derive(Debug, PartialEq)]
pub enum Request {
    Help,
    Version,
    Modes,
    Transcribe(TranscribeOptions),
}

#[derive(Debug, PartialEq)]
pub struct TranscribeOptions {
    pub inputs: Vec<String>,
    /// `None` uses the app's current mode.
    pub mode: Option<DictationMode>,
    /// `None` uses the app's Pro engine.
    pub pro_engine: Option<ProModeEngine>,
    /// `None` uses the app's model.
    pub model_id: Option<String>,
    /// Models are only downloaded when asked for.
    pub download_model: bool,
    /// `None` uses the app's selected profile.
    pub profile_name: Option<String>,
    pub output_directory: Option<String>,
    pub timestamps: bool,
    pub chunk_seconds: f64,
    /// `None` picks a default for the mode.
    pub jobs: Option<usize>,
    pub overwrite: bool,
    pub quiet: bool,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            mode: None,
            pro_engine: None,
            model_id: None,
            download_model: false,
            profile_name: None,
            output_directory: None,
            timestamps: false,
            chunk_seconds: DEFAULT_CHUNK_SECONDS,
            jobs: None,
            overwrite: false,
            quiet: false,
        }
    }
}

pub const DEFAULT_CHUNK_SECONDS: f64 = 120.0;

#[derive(Debug, PartialEq)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn usage(message: impl Into<String>) -> UsageError {
    UsageError(message.into())
}

pub fn parse(arguments: &[String]) -> Result<Request, UsageError> {
    let Some(command) = arguments.first() else {
        return Ok(Request::Help);
    };
    let rest = &arguments[1..];
    match command.as_str() {
        "help" | "--help" | "-h" | "/?" => Ok(Request::Help),
        "version" | "--version" => Ok(Request::Version),
        "modes" => {
            if rest.is_empty() {
                Ok(Request::Modes)
            } else {
                Err(usage("'modes' takes no arguments."))
            }
        }
        "transcribe" => parse_transcribe(rest).map(Request::Transcribe),
        other => Err(usage(format!("Unknown command '{other}'."))),
    }
}

fn parse_transcribe(arguments: &[String]) -> Result<TranscribeOptions, UsageError> {
    let mut options = TranscribeOptions::default();
    let mut index = 0;
    let mut only_inputs = false;

    while index < arguments.len() {
        let argument = &arguments[index];
        if only_inputs || !argument.starts_with('-') || argument == "-" {
            options.inputs.push(argument.clone());
            index += 1;
            continue;
        }

        // Accept --flag=value as well as --flag value.
        let (flag, inline_value) = match argument.split_once('=') {
            Some((flag, value)) if argument.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (argument.clone(), None),
        };
        let value = |index: &mut usize| -> Result<String, UsageError> {
            if let Some(value) = inline_value.clone() {
                return Ok(value);
            }
            *index += 1;
            arguments
                .get(*index)
                .cloned()
                .ok_or_else(|| usage(format!("{flag} needs a value.")))
        };

        match flag.as_str() {
            "--" => only_inputs = true,
            "-m" | "--mode" => {
                let (mode, engine) = parse_mode(&value(&mut index)?)?;
                options.mode = Some(mode);
                if engine.is_some() {
                    options.pro_engine = engine;
                }
            }
            "--pro-engine" | "--engine" => {
                options.pro_engine = Some(parse_pro_engine(&value(&mut index)?)?)
            }
            "--model" => {
                let id = value(&mut index)?;
                if ModelCatalog::exact(&id).is_none() {
                    return Err(usage(format!(
                        "Unknown model '{id}'. Run 'whisprgo modes' to list models."
                    )));
                }
                options.model_id = Some(id);
            }
            "--download" => options.download_model = true,
            "-p" | "--profile" => options.profile_name = Some(value(&mut index)?),
            "-o" | "--output" => options.output_directory = Some(value(&mut index)?),
            "-t" | "--timestamps" => options.timestamps = true,
            "--chunk" => {
                let raw = value(&mut index)?;
                match raw.parse::<f64>() {
                    Ok(seconds) if (15.0..=600.0).contains(&seconds) => {
                        options.chunk_seconds = seconds
                    }
                    _ => return Err(usage("--chunk must be between 15 and 600 seconds.")),
                }
            }
            "-j" | "--jobs" => {
                let raw = value(&mut index)?;
                match raw.parse::<usize>() {
                    Ok(jobs) if (1..=16).contains(&jobs) => options.jobs = Some(jobs),
                    _ => return Err(usage("--jobs must be between 1 and 16.")),
                }
            }
            "-f" | "--overwrite" | "--force" => options.overwrite = true,
            "-q" | "--quiet" => options.quiet = true,
            _ => return Err(usage(format!("Unknown option '{argument}'."))),
        }
        index += 1;
    }

    if options.inputs.is_empty() {
        return Err(usage("Give at least one audio or video file, or a folder."));
    }
    Ok(options)
}

/// `instruct` and `gemini` are shortcuts for Pro with that engine.
pub fn parse_mode(raw: &str) -> Result<(DictationMode, Option<ProModeEngine>), UsageError> {
    match raw.to_lowercase().as_str() {
        "fast" => Ok((DictationMode::Fast, None)),
        "pro" => Ok((DictationMode::Pro, None)),
        "chatgpt" | "gpt" => Ok((DictationMode::ChatGpt, None)),
        "instruct" => Ok((DictationMode::Pro, Some(ProModeEngine::Instruct))),
        "gemini" => Ok((DictationMode::Pro, Some(ProModeEngine::GeminiTranscribe))),
        _ => Err(usage(format!(
            "Unknown mode '{raw}'. Use fast, pro, chatgpt, instruct, or gemini."
        ))),
    }
}

pub fn parse_pro_engine(raw: &str) -> Result<ProModeEngine, UsageError> {
    match raw.to_lowercase().as_str() {
        "instruct" => Ok(ProModeEngine::Instruct),
        "gemini" | "geminitranscribe" => Ok(ProModeEngine::GeminiTranscribe),
        _ => Err(usage(format!(
            "Unknown Pro engine '{raw}'. Use instruct or gemini."
        ))),
    }
}

pub const HELP_TEXT: &str = r#"WhisprGo command line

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
      --download         Download the model first if this PC lacks it.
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
Gemini use the API keys saved there (or WHISPRGO_OPENAI_API_KEY /
WHISPRGO_GOOGLE_API_KEY). Media Foundation decodes MP4, M4A, MP3, WAV, WMA,
and similar files; MKV, WebM, OGG, FLAC, and other formats are decoded with
ffmpeg when it is on PATH.

EXAMPLES
  whisprgo transcribe --mode chatgpt lecture.mp4 > lecture.txt
  whisprgo transcribe -m chatgpt -t -o %USERPROFILE%\Transcripts D:\Course
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_transcribe_options() {
        let Request::Transcribe(options) = parse(&args(&[
            "transcribe",
            "-m",
            "gemini",
            "--chunk=60",
            "-j",
            "3",
            "-t",
            "--download",
            "a.mp4",
            "--",
            "-b.wav",
        ]))
        .unwrap() else {
            panic!("expected transcribe");
        };
        assert_eq!(options.mode, Some(DictationMode::Pro));
        assert_eq!(options.pro_engine, Some(ProModeEngine::GeminiTranscribe));
        assert_eq!(options.chunk_seconds, 60.0);
        assert_eq!(options.jobs, Some(3));
        assert!(options.timestamps);
        assert!(options.download_model);
        assert_eq!(options.inputs, vec!["a.mp4", "-b.wav"]);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&args(&["transcribe"])).is_err());
        assert!(parse(&args(&["transcribe", "--chunk", "5", "a.wav"])).is_err());
        assert!(parse(&args(&["transcribe", "--model", "nope", "a.wav"])).is_err());
        assert!(parse(&args(&["frobnicate"])).is_err());
        assert_eq!(parse(&args(&[])), Ok(Request::Help));
    }
}
