//! `whisprgo` on the command line. Shares settings, profiles, model
//! downloads, API keys, and the ChatGPT sign-in with the WhisprGo app.

mod args;
mod engine;
mod splitter;

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use whisprgo_core::{ModelCatalog, ProProfile, ProProfileStore, Settings};

use crate::args::{Request, TranscribeOptions};
use crate::engine::{Configuration, FileEngine};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let status = match args::parse(&arguments) {
        Err(error) => {
            Console::error(&format!("whisprgo: {error}"));
            Console::error("Run 'whisprgo help' for usage.");
            64
        }
        Ok(Request::Help) => {
            print!("{}", args::HELP_TEXT);
            0
        }
        Ok(Request::Version) => {
            println!("WhisprGo {}", whisprgo_core::APP_VERSION);
            0
        }
        Ok(Request::Modes) => {
            print_modes();
            0
        }
        Ok(Request::Transcribe(options)) => whisprgo_core::rt::block_on(Job { options }.run()),
    };
    let _ = std::io::stdout().flush();
    std::process::exit(status);
}

fn print_modes() {
    let settings = Settings::load();
    let profiles = ProProfileStore::load();
    let model = settings.selected_model();
    let openai = whisprgo_core::secrets::openai_api_key().is_some();
    let google = whisprgo_core::secrets::google_api_key().is_some();
    let marker = |ready: bool| if ready { "ready" } else { "not set up" };
    let chatgpt = match whisprgo_cloud::ChatGptAuth::new().account() {
        Some(account) => ["signed in".to_owned()]
            .into_iter()
            .chain(account.email)
            .chain(account.plan_type)
            .collect::<Vec<_>>()
            .join(" · "),
        None => "not signed in (WhisprGo Settings → Accounts)".to_owned(),
    };
    let fast = if model.is_local() {
        format!("{} on device", model.name)
    } else {
        format!("{} (OpenAI API: {})", model.name, marker(openai))
    };
    println!(
        "MODES (app default: {})",
        settings.dictation_mode.title().to_lowercase()
    );
    println!("  fast      {fast}");
    println!(
        "  pro       Pro engine: {} (app default)",
        settings.pro_mode_engine.title()
    );
    println!(
        "    instruct  {} + {} cleanup · OpenAI key: {}",
        model.name,
        whisprgo_cloud::instruct::MODEL,
        marker(openai)
    );
    println!(
        "    gemini    {} · Google key: {}",
        whisprgo_cloud::gemini::MODEL,
        marker(google)
    );
    println!("  chatgpt   {chatgpt}");
    println!();
    println!("PRO PROFILES");
    let selected = profiles.selected_profile_id();
    for profile in profiles.profiles() {
        let mark = if profile.id == selected {
            " (selected)"
        } else {
            ""
        };
        println!("  {}{mark}", profile.name);
    }
    println!();
    println!("MODELS (--model, for fast and instruct)");
    for candidate in ModelCatalog::ALL {
        let state = if !candidate.is_local() {
            "OpenAI API key"
        } else if whisprgo_asr::store::is_downloaded(candidate) {
            "downloaded"
        } else {
            "not downloaded (--download fetches it)"
        };
        let default = if candidate.id == model.id {
            "  ← app default"
        } else {
            ""
        };
        println!(
            "  {:<30} {} · {state}{default}",
            candidate.id, candidate.name
        );
    }
}

// MARK: Console

struct Console;

static STATUS_VISIBLE: Mutex<usize> = Mutex::new(0);
static SEEN_WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl Console {
    fn interactive() -> bool {
        std::io::stderr().is_terminal()
    }

    fn error(message: &str) {
        let mut visible = STATUS_VISIBLE.lock();
        let mut stderr = std::io::stderr().lock();
        clear_locked(&mut visible, &mut stderr);
        let _ = writeln!(stderr, "{message}");
    }

    /// A transient one-line status, redrawn in place on a terminal.
    fn status(message: &str) {
        if !Self::interactive() {
            return;
        }
        let line: String = if message.chars().count() > 110 {
            message
                .chars()
                .take(109)
                .chain(std::iter::once('…'))
                .collect()
        } else {
            message.to_owned()
        };
        let mut visible = STATUS_VISIBLE.lock();
        let mut stderr = std::io::stderr().lock();
        let width = line.chars().count();
        let padding = visible.saturating_sub(width);
        let _ = write!(stderr, "\r{line}{}", " ".repeat(padding));
        let _ = stderr.flush();
        *visible = width;
    }

    fn clear_status() {
        let mut visible = STATUS_VISIBLE.lock();
        let mut stderr = std::io::stderr().lock();
        clear_locked(&mut visible, &mut stderr);
    }

    /// True the first time a warning is seen, so a batch does not repeat the
    /// same cleanup failure for every section.
    fn is_first_warning(warning: &str) -> bool {
        let mut seen = SEEN_WARNINGS.lock();
        if seen.iter().any(|w| w == warning) {
            false
        } else {
            seen.push(warning.to_owned());
            true
        }
    }
}

fn clear_locked(visible: &mut usize, stderr: &mut std::io::StderrLock<'_>) {
    if *visible > 0 {
        let _ = write!(stderr, "\r{}\r", " ".repeat(*visible));
        let _ = stderr.flush();
        *visible = 0;
    }
}

// MARK: Job

struct Job {
    options: TranscribeOptions,
}

struct WorkItem {
    source: PathBuf,
    /// `None` prints to stdout.
    destination: Option<PathBuf>,
}

enum Failure {
    /// Would fail every remaining file the same way.
    Fatal(String),
    File(String),
}

impl Job {
    async fn run(self) -> i32 {
        let items = match self.plan() {
            Ok(items) => items,
            Err(message) => {
                Console::error(&format!("whisprgo: {message}"));
                return 66;
            }
        };
        if items.is_empty() {
            Console::error("whisprgo: no audio or video files found.");
            return 66;
        }

        let settings = Settings::load();
        let store = ProProfileStore::load();
        let profile: ProProfile = match &self.options.profile_name {
            Some(name) => match store
                .profiles()
                .iter()
                .find(|p| p.name.to_lowercase() == name.to_lowercase())
            {
                Some(profile) => profile.clone(),
                None => {
                    let names: Vec<&str> =
                        store.profiles().iter().map(|p| p.name.as_str()).collect();
                    Console::error(&format!(
                        "whisprgo: no Pro profile named '{name}'. Profiles: {}",
                        names.join(", ")
                    ));
                    return 64;
                }
            },
            None => store.selected_profile().clone(),
        };

        let mut engine = FileEngine::new(Configuration {
            mode: self.options.mode.unwrap_or(settings.dictation_mode),
            pro_engine: self.options.pro_engine.unwrap_or(settings.pro_mode_engine),
            model: self
                .options
                .model_id
                .as_deref()
                .map(ModelCatalog::model)
                .unwrap_or_else(|| settings.selected_model()),
            profile,
            download_model: self.options.download_model,
        });
        let jobs = self.options.jobs.unwrap_or_else(|| engine.default_jobs());

        let pending: Vec<WorkItem> = items
            .into_iter()
            .filter(|item| {
                self.options.overwrite || item.destination.as_ref().is_none_or(|d| !d.exists())
            })
            .collect();
        let quiet = self.options.quiet;
        if !quiet {
            let count = pending.len();
            let mut line = format!(
                "WhisprGo {} · {count} file{}",
                engine.summary(),
                if count == 1 { "" } else { "s" }
            );
            let skipped = self.skipped_count(&pending);
            if skipped > 0 {
                line.push_str(&format!(
                    " ({skipped} already transcribed, skipped; -f redoes them)"
                ));
            }
            Console::error(&line);
        }
        if pending.is_empty() {
            return 0;
        }

        let prepared = engine
            .prepare(move |message| {
                if !quiet {
                    Console::status(&message);
                }
            })
            .await;
        Console::clear_status();
        if let Err(error) = prepared {
            Console::error(&format!("whisprgo: {error:#}"));
            return 69;
        }

        let engine = Arc::new(engine);
        let mut failures = 0;
        let started = Instant::now();
        let total = pending.len();
        for (index, item) in pending.iter().enumerate() {
            let label = format!("[{}/{total}] {}", index + 1, file_name(&item.source));
            let result = match self.transcribe(&item.source, &engine, jobs, &label).await {
                Ok(transcript) => deliver(&transcript, item.destination.as_deref())
                    .map_err(|e| Failure::File(format!("{e:#}"))),
                Err(failure) => Err(failure),
            };
            Console::clear_status();
            match result {
                Ok(()) => {
                    if !quiet {
                        let target = item
                            .destination
                            .as_ref()
                            .map(|d| format!(" → {}", d.display()))
                            .unwrap_or_default();
                        Console::error(&format!("✓ {label}{target}"));
                    }
                }
                Err(Failure::Fatal(message)) => {
                    Console::error(&format!("✗ {label}: {message}"));
                    Console::error(
                        "whisprgo: stopped. Fix the problem above and run the same command again; finished files are kept.",
                    );
                    return 69;
                }
                Err(Failure::File(message)) => {
                    failures += 1;
                    Console::error(&format!("✗ {label}: {message}"));
                }
            }
        }

        if !quiet && total > 1 {
            let elapsed = started.elapsed().as_secs();
            Console::error(&format!(
                "Done: {} transcribed, {failures} failed, {}m {}s.",
                total - failures,
                elapsed / 60,
                elapsed % 60
            ));
        }
        if failures == 0 { 0 } else { 1 }
    }

    fn skipped_count(&self, pending: &[WorkItem]) -> usize {
        self.plan()
            .map(|all| all.len().saturating_sub(pending.len()))
            .unwrap_or(0)
    }

    // MARK: Planning

    fn plan(&self) -> Result<Vec<WorkItem>, String> {
        let output_root = self
            .options
            .output_directory
            .as_ref()
            .map(|dir| absolute(Path::new(dir)));
        let mut sources: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut directory_input = false;
        for input in &self.options.inputs {
            let path = absolute(Path::new(input));
            if path.is_dir() {
                directory_input = true;
                let folder_name = path.file_name().map(PathBuf::from).unwrap_or_default();
                for file in media_files(&path) {
                    let relative = file
                        .strip_prefix(&path)
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|_| file.clone());
                    sources.push((file, folder_name.join(relative)));
                }
            } else if path.is_file() {
                let name = path.file_name().map(PathBuf::from).unwrap_or_default();
                sources.push((path, name));
            } else {
                return Err(format!("No such file or folder: {input}"));
            }
        }

        let prints_to_stdout = output_root.is_none() && sources.len() == 1 && !directory_input;
        Ok(sources
            .into_iter()
            .map(|(source, relative)| {
                if prints_to_stdout {
                    return WorkItem {
                        source,
                        destination: None,
                    };
                }
                let destination = match &output_root {
                    Some(root) => root.join(relative).with_extension("txt"),
                    None => source.with_extension("txt"),
                };
                WorkItem {
                    source,
                    destination: Some(destination),
                }
            })
            .collect())
    }

    // MARK: Transcription

    async fn transcribe(
        &self,
        source: &Path,
        engine: &Arc<FileEngine>,
        jobs: usize,
        label: &str,
    ) -> Result<String, Failure> {
        let quiet = self.options.quiet;
        if !quiet {
            Console::status(&format!("{label} · decoding audio…"));
        }
        let path = source.to_path_buf();
        let samples =
            whisprgo_core::rt::spawn_blocking(move || whisprgo_audio::media::decode_file(&path))
                .await
                .map_err(|e| Failure::File(e.to_string()))?
                .map_err(|e| Failure::File(format!("{e:#}")))?;
        let samples = Arc::new(samples);
        let ranges = splitter::ranges(&samples, self.options.chunk_seconds);
        let total = ranges.len();
        let duration =
            splitter::format_timestamp(samples.len() as f64 / whisprgo_audio::SAMPLE_RATE as f64);

        let report = |completed: usize| {
            if !quiet {
                Console::status(&format!(
                    "{label} · {duration} · section {completed}/{total}"
                ));
            }
        };
        report(0);

        let mut texts: Vec<Option<String>> = vec![None; total];
        let mut set = tokio::task::JoinSet::new();
        let mut next = 0;
        let mut completed = 0;
        let enqueue = |set: &mut tokio::task::JoinSet<(usize, Result<String, Failure>)>,
                       next: &mut usize| {
            if *next >= total {
                return;
            }
            let index = *next;
            *next += 1;
            let range = ranges[index].clone();
            let samples = samples.clone();
            let engine = engine.clone();
            let label = label.to_owned();
            set.spawn(async move {
                let slice = &samples[range];
                if splitter::is_silent(slice) {
                    return (index, Ok(String::new()));
                }
                (
                    index,
                    transcribe_section(slice, &engine, &label, index, quiet).await,
                )
            });
        };
        for _ in 0..jobs.min(total) {
            enqueue(&mut set, &mut next);
        }
        while let Some(joined) = set.join_next().await {
            let (index, result) = joined.map_err(|e| Failure::File(e.to_string()))?;
            match result {
                Ok(text) => texts[index] = Some(text),
                Err(failure) => {
                    set.abort_all();
                    return Err(failure);
                }
            }
            completed += 1;
            report(completed);
            enqueue(&mut set, &mut next);
        }

        let sections: Vec<String> = ranges
            .iter()
            .zip(texts)
            .filter_map(|(range, text)| {
                let text = text.unwrap_or_default().trim().to_owned();
                if text.is_empty() {
                    return None;
                }
                Some(if self.options.timestamps {
                    let seconds = range.start as f64 / whisprgo_audio::SAMPLE_RATE as f64;
                    format!("[{}] {text}", splitter::format_timestamp(seconds))
                } else {
                    text
                })
            })
            .collect();
        Ok(sections.join("\n\n") + "\n")
    }
}

async fn transcribe_section(
    samples: &[f32],
    engine: &FileEngine,
    label: &str,
    index: usize,
    quiet: bool,
) -> Result<String, Failure> {
    const MAXIMUM_ATTEMPTS: u32 = 5;
    let mut attempt = 1;
    loop {
        match engine.transcribe(samples).await {
            Ok(result) => {
                if let Some(warning) = result.warning
                    && !quiet
                    && Console::is_first_warning(&warning)
                {
                    Console::error(&format!(
                        "  ! {label} section {}: {warning} (Repeats are not shown.)",
                        index + 1
                    ));
                }
                return Ok(result.text);
            }
            Err(error) => {
                if engine::is_fatal(&error) {
                    return Err(Failure::Fatal(format!("{error:#}")));
                }
                if attempt >= MAXIMUM_ATTEMPTS || !engine::is_retryable(&error) {
                    return Err(Failure::File(format!("{error:#}")));
                }
                let delay = (2f64.powi(attempt as i32) * 2.0).min(60.0);
                if !quiet {
                    Console::error(&format!(
                        "  ! {label} section {}: {error:#} Retrying in {}s.",
                        index + 1,
                        delay as u64
                    ));
                }
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                attempt += 1;
            }
        }
    }
}

// MARK: Output

fn deliver(transcript: &str, destination: Option<&Path>) -> anyhow::Result<()> {
    let Some(destination) = destination else {
        Console::clear_status();
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(transcript.as_bytes())?;
        stdout.flush()?;
        return Ok(());
    };
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    whisprgo_core::paths::write_atomic(destination, transcript.as_bytes())?;
    Ok(())
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn media_files(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            if hidden {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .is_some_and(|e| whisprgo_audio::media::SUPPORTED_EXTENSIONS.contains(&e.as_str()))
            {
                files.push(path);
            }
        }
    }
    files.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    files
}
