use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DictationLatency {
    pub total: Duration,
    pub capture: Duration,
    pub preparation: Duration,
    pub transcription: Duration,
    pub cleanup: Duration,
    pub insertion: Duration,
    pub reused_cleanup: bool,
}

impl DictationLatency {
    pub fn detail(&self) -> String {
        let ms = |d: Duration| d.as_secs_f64() * 1_000.0;
        format!(
            "Capture {:.0} ms · Draft wait {:.0} ms · Transcription {:.0} ms · Cleanup {:.0} ms · Insertion {:.0} ms{}",
            ms(self.capture),
            ms(self.preparation),
            ms(self.transcription),
            ms(self.cleanup),
            ms(self.insertion),
            if self.reused_cleanup {
                " · Prepared cleanup reused"
            } else {
                ""
            }
        )
    }

    /// Durations only: transcripts, context, and credentials never enter logs.
    pub fn log(&self) {
        log::info!(target: "latency", "Dictation {:.0} ms: {}", self.total.as_secs_f64() * 1_000.0, self.detail());
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DictationTranscriptionResult {
    pub text: String,
    pub warning: Option<String>,
    pub transcription_duration: Duration,
    pub cleanup_duration: Duration,
    pub reused_cleanup: bool,
}
