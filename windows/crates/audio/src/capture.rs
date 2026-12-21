//! WASAPI shared-mode capture converted to 16 kHz mono `f32`.
//!
//! Threading: the WASAPI stream runs on its own MMCSS "Pro Audio" thread
//! (see `stream.rs`). Every packet is first checked against an atomic
//! recording gate; while idle ("keep microphone active") the packet is
//! released back to Windows before any conversion, metering, locking or
//! buffer writes. While recording, the converted block is appended under a
//! short lock and the level meter gets one relaxed atomic store.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::SAMPLE_RATE;
use crate::level::AudioLevel;
use crate::stream::StreamHandle;

/// One finished recording.
#[derive(Debug, Default)]
pub struct Recording {
    /// 16 kHz mono samples.
    pub samples: Vec<f32>,
    pub duration: Duration,
    /// Root-mean-square level of the whole buffer (linear, 0..1).
    pub rms: f32,
    /// Set when delivered and retained audio disagree (dropped buffers, a
    /// device that vanished mid-recording, a failed conversion). Such audio
    /// never reaches a speech model.
    pub integrity_issue: Option<String>,
    /// The five-minute cap was reached and later audio was dropped.
    pub was_truncated: bool,
}

/// Linear RMS at and above which a block counts as speech for the pause
/// detector (the Mac app's `ProPauseDetector` threshold). The same value is
/// the Mac app's "silence" rejection threshold for whole recordings.
pub const SPEECH_RMS_THRESHOLD: f32 = 0.0025;

const MAX_SAMPLES: usize = SAMPLE_RATE as usize * 5 * 60;
/// Initial reservation for a new recording (~15 s), grown only when needed.
const INITIAL_RESERVATION: usize = SAMPLE_RATE as usize * 15;
/// Buffers up to this size (30 s) are kept for reuse by [`AudioCapture::recycle`].
const MAX_RETAINED_SAMPLES: usize = SAMPLE_RATE as usize * 30;
/// How long `start`/`activate` wait for the capture thread to open the device.
const OPEN_TIMEOUT: Duration = Duration::from_secs(4);

/// Microphone capture. All methods are cheap to call from the UI thread; the
/// stream runs on its own high-priority (MMCSS "Pro Audio") thread.
pub struct AudioCapture {
    shared: Arc<Shared>,
    /// Serializes open/close/start/stop. Never taken by the capture thread.
    control: Mutex<Option<StreamHandle>>,
    /// Endpoint of the open stream, readable without waiting for `control`.
    status: Mutex<Option<StreamStatus>>,
}

#[derive(Clone)]
struct StreamStatus {
    endpoint_id: String,
    description: String,
    alive: Arc<AtomicBool>,
}

/// State shared with the capture thread.
pub(crate) struct Shared {
    /// Checked first for every packet; false while idle.
    pub(crate) gate: AtomicBool,
    /// ID of the stream allowed to write into recordings (0 = none).
    pub(crate) owner: AtomicU64,
    /// Incremented for every recording so the capture thread resets its
    /// converter and gap tracking at the start of each one.
    pub(crate) generation: AtomicU64,
    pub(crate) level: Arc<AudioLevel>,
    pub(crate) session: Mutex<Session>,
}

impl AudioCapture {
    /// Maximum recording length.
    pub const MAX_DURATION: Duration = Duration::from_secs(5 * 60);

    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                gate: AtomicBool::new(false),
                owner: AtomicU64::new(0),
                generation: AtomicU64::new(0),
                level: Arc::new(AudioLevel::default()),
                session: Mutex::new(Session::default()),
            }),
            control: Mutex::new(None),
            status: Mutex::new(None),
        }
    }

    /// The live level meter (updated only while recording).
    pub fn level(&self) -> Arc<AudioLevel> {
        self.shared.level.clone()
    }

    /// Opens the stream on `route_id` (or the default endpoint when `None`)
    /// without recording, so a later [`start`](Self::start) is instant.
    /// While idle, an atomic gate discards callbacks before any conversion.
    ///
    /// While a recording is running this is a no-op.
    pub fn activate(&self, route_id: Option<&str>) -> anyhow::Result<()> {
        let mut control = self.control.lock();
        if self.is_recording() {
            return Ok(());
        }
        self.ensure_stream(&mut control, route_id)
    }

    /// Starts recording, opening the stream first if needed. If the stream is
    /// already open on a different endpoint it is reopened on `route_id`.
    ///
    /// `None` means "the Windows default endpoint": a stream opened with
    /// `None` is reused as is; one opened on an explicit ID is reopened.
    /// Calling `start` while already recording does nothing.
    pub fn start(&self, route_id: Option<&str>) -> anyhow::Result<()> {
        let mut control = self.control.lock();
        if self.is_recording() {
            return Ok(());
        }
        self.ensure_stream(&mut control, route_id)?;
        {
            let mut session = self.shared.session.lock();
            session.begin(Instant::now());
        }
        self.shared.level.reset();
        // The generation is published before the gate opens (release order),
        // so the first gated packet already sees the new recording.
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.shared.gate.store(true, Ordering::Release);
        Ok(())
    }

    /// Stops recording and returns the audio. With `keep_active` the stream
    /// keeps running behind the idle gate; otherwise the device is released.
    pub fn stop(&self, keep_active: bool) -> Recording {
        let mut control = self.control.lock();
        self.shared.gate.store(false, Ordering::Release);
        let recording = {
            let mut session = self.shared.session.lock();
            session.recording.then(|| session.finish(Instant::now()))
        };
        if !keep_active {
            // Privacy/default mode: release the input device while idle. The
            // capture thread finishes tearing down on its own; no packet can
            // reach the recording any more.
            self.close_stream(&mut control, false);
        }
        self.shared.level.reset();
        recording.unwrap_or_default()
    }

    /// Releases the stream and device entirely.
    pub fn shutdown(&self) {
        let mut control = self.control.lock();
        self.shared.gate.store(false, Ordering::Release);
        {
            let mut session = self.shared.session.lock();
            if session.recording {
                let _ = session.finish(Instant::now());
            }
        }
        self.close_stream(&mut control, true);
        self.shared.level.reset();
    }

    pub fn is_recording(&self) -> bool {
        self.shared.session.lock().recording
    }

    pub fn is_stream_open(&self) -> bool {
        self.status
            .lock()
            .as_ref()
            .is_some_and(|s| s.alive.load(Ordering::Acquire))
    }

    /// Endpoint ID of the open stream, if any.
    pub fn open_route_id(&self) -> Option<String> {
        self.status
            .lock()
            .as_ref()
            .filter(|s| s.alive.load(Ordering::Acquire))
            .map(|s| s.endpoint_id.clone())
    }

    /// Diagnostic description of the open stream (endpoint and format path),
    /// for logs.
    pub fn stream_description(&self) -> Option<String> {
        self.status
            .lock()
            .as_ref()
            .filter(|s| s.alive.load(Ordering::Acquire))
            .map(|s| s.description.clone())
    }

    /// Recorded audio so far (while recording).
    pub fn recorded_duration(&self) -> Duration {
        let session = self.shared.session.lock();
        if !session.recording {
            return Duration::ZERO;
        }
        samples_to_duration(session.samples.len())
    }

    /// How long the input has been quiet (RMS below the speech threshold),
    /// measured by the capture thread from its already-computed RMS. Zero
    /// while speech is ongoing or when not recording.
    ///
    /// `recorded_duration() - quiet_duration()` is where speech last ended
    /// (zero when nothing above [`SPEECH_RMS_THRESHOLD`] was heard yet).
    pub fn quiet_duration(&self) -> Duration {
        let session = self.shared.session.lock();
        if !session.recording {
            return Duration::ZERO;
        }
        samples_to_duration(session.quiet_samples())
    }

    /// A copy of the most recent `max` of audio while recording (Pro drafts).
    ///
    /// Empty when not recording or when the stream already failed integrity
    /// checks (such audio must not reach a model).
    pub fn snapshot(&self, max: Duration) -> Vec<f32> {
        let session = self.shared.session.lock();
        if !session.recording || !session.is_healthy() {
            return Vec::new();
        }
        let wanted = (max.as_secs_f64() * SAMPLE_RATE as f64).round() as usize;
        let start = session.samples.len().saturating_sub(wanted);
        session.samples[start..].to_vec()
    }

    /// Hands a finished recording's buffer back for the next recording.
    /// Buffers above 30 seconds are dropped so idle memory stays bounded.
    pub fn recycle(&self, buffer: Vec<f32>) {
        if buffer.capacity() > MAX_RETAINED_SAMPLES {
            return;
        }
        let mut session = self.shared.session.lock();
        if !session.recording && session.spare.capacity() < buffer.capacity() {
            session.spare = buffer;
        }
    }

    fn ensure_stream(
        &self,
        control: &mut Option<StreamHandle>,
        route_id: Option<&str>,
    ) -> anyhow::Result<()> {
        if let Some(handle) = control.as_ref() {
            let alive = handle.is_alive();
            let same_route = match route_id {
                None => handle.requested_route().is_none(),
                Some(id) => handle.endpoint_id().eq_ignore_ascii_case(id),
            };
            if alive && same_route {
                return Ok(());
            }
            // Dead (device lost) or on another endpoint: reopen.
            self.close_stream(control, !alive);
        }

        let handle = StreamHandle::open(route_id, self.shared.clone(), OPEN_TIMEOUT)?;
        self.shared.owner.store(handle.id(), Ordering::Release);
        *self.status.lock() = Some(StreamStatus {
            endpoint_id: handle.endpoint_id().to_owned(),
            description: handle.description().to_owned(),
            alive: handle.alive_flag(),
        });
        *control = Some(handle);
        Ok(())
    }

    fn close_stream(&self, control: &mut Option<StreamHandle>, wait: bool) {
        self.shared.owner.store(0, Ordering::Release);
        *self.status.lock() = None;
        if let Some(handle) = control.take() {
            handle.close(wait);
        }
    }
}

impl Default for AudioCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn samples_to_duration(samples: usize) -> Duration {
    Duration::from_secs_f64(samples as f64 / SAMPLE_RATE as f64)
}

/// Bookkeeping for one recording. Pure logic (no I/O) so the integrity rules
/// can be tested without hardware.
#[derive(Default)]
pub(crate) struct Session {
    pub(crate) recording: bool,
    pub(crate) samples: Vec<f32>,
    /// A recycled buffer for the next recording.
    spare: Vec<f32>,
    sum_of_squares: f64,
    /// Samples dropped because of the five-minute cap.
    capped: u64,
    truncated: bool,
    /// Source frames the device delivered while recording, at `source_rate`.
    delivered_frames: u64,
    /// Source frames the device reported as lost (glitch gaps).
    lost_frames: u64,
    source_rate: u32,
    conversion_failures: u32,
    /// A fatal stream error while recording (device unplugged, ...).
    fault: Option<String>,
    /// Retained sample count at the end of the most recent speech block.
    last_voice_end: usize,
    started: Option<Instant>,
}

impl Session {
    pub(crate) fn begin(&mut self, now: Instant) {
        // Reuse the larger of the recycled buffer and any leftover storage.
        let spare = std::mem::take(&mut self.spare);
        let mut samples = std::mem::take(&mut self.samples);
        if spare.capacity() > samples.capacity() {
            samples = spare;
        }
        samples.clear();
        samples.reserve(INITIAL_RESERVATION);
        *self = Session {
            recording: true,
            samples,
            started: Some(now),
            ..Session::default()
        };
    }

    /// Adds one converted block. `source_frames` is what the device delivered
    /// for it (at `source_rate`); `converted` is the same audio at 16 kHz.
    pub(crate) fn push_block(
        &mut self,
        source_frames: u64,
        source_rate: u32,
        converted: &[f32],
        block_rms: f32,
        block_sum_of_squares: f64,
    ) {
        self.delivered_frames += source_frames;
        self.source_rate = source_rate;
        let available = MAX_SAMPLES.saturating_sub(self.samples.len());
        let accepted = available.min(converted.len());
        if accepted > 0 {
            self.samples.extend_from_slice(&converted[..accepted]);
            self.sum_of_squares += if accepted == converted.len() {
                block_sum_of_squares
            } else {
                sum_of_squares(&converted[..accepted])
            };
            if block_rms >= SPEECH_RMS_THRESHOLD {
                self.last_voice_end = self.samples.len();
            }
        }
        if accepted < converted.len() {
            self.truncated = true;
            self.capped += (converted.len() - accepted) as u64;
        }
    }

    pub(crate) fn note_lost_frames(&mut self, frames: u64, source_rate: u32) {
        self.lost_frames += frames;
        self.source_rate = source_rate;
    }

    pub(crate) fn note_conversion_failure(&mut self) {
        self.conversion_failures += 1;
    }

    pub(crate) fn note_fault(&mut self, message: String) {
        if self.fault.is_none() {
            self.fault = Some(message);
        }
    }

    fn is_healthy(&self) -> bool {
        self.conversion_failures == 0 && self.fault.is_none()
    }

    fn quiet_samples(&self) -> usize {
        self.samples.len().saturating_sub(self.last_voice_end)
    }

    pub(crate) fn finish(&mut self, now: Instant) -> Recording {
        self.recording = false;
        let samples = std::mem::take(&mut self.samples);
        let count = samples.len();
        let rms = if count > 0 {
            (self.sum_of_squares / count as f64).sqrt() as f32
        } else {
            0.0
        };
        let elapsed = self
            .started
            .map(|start| now.saturating_duration_since(start))
            .unwrap_or_default();
        let integrity_issue = integrity_issue(&Accounting {
            conversion_failures: self.conversion_failures,
            fault: self.fault.clone(),
            delivered_frames: self.delivered_frames,
            lost_frames: self.lost_frames,
            source_rate: self.source_rate,
            accounted_samples: count as u64 + self.capped,
            elapsed,
        });
        Recording {
            duration: samples_to_duration(count),
            samples,
            rms,
            integrity_issue,
            was_truncated: self.truncated,
        }
    }
}

pub(crate) fn sum_of_squares(block: &[f32]) -> f64 {
    let mut acc = [0f32; 8];
    let (chunks, rest) = block.as_chunks::<8>();
    for chunk in chunks {
        for (a, v) in acc.iter_mut().zip(chunk) {
            *a += v * v;
        }
    }
    acc.iter().map(|&v| v as f64).sum::<f64>() + rest.iter().map(|&v| (v * v) as f64).sum::<f64>()
}

/// What the device delivered versus what the recording retained.
pub(crate) struct Accounting {
    pub conversion_failures: u32,
    pub fault: Option<String>,
    pub delivered_frames: u64,
    pub lost_frames: u64,
    pub source_rate: u32,
    /// Retained samples plus samples dropped by the five-minute cap.
    pub accounted_samples: u64,
    /// Wall-clock time between `start` and `stop`.
    pub elapsed: Duration,
}

/// Recordings shorter than this may legitimately contain no packet yet.
const MIN_ELAPSED_FOR_SILENCE_CHECK: Duration = Duration::from_millis(500);
/// Recordings at least this long must have delivered half their wall time.
const MIN_ELAPSED_FOR_STALL_CHECK: Duration = Duration::from_secs(2);
/// Tolerated conversion latency (resampler look-ahead) in samples.
const COVERAGE_SLACK_SAMPLES: f64 = 320.0;

/// The Mac app's integrity rules, extended with WASAPI's own loss reporting:
/// a fatal stream error, a failed conversion, no audio at all, audio gaps or
/// conversion loss beyond 10 %, or a stream that stalled.
pub(crate) fn integrity_issue(a: &Accounting) -> Option<String> {
    if let Some(fault) = &a.fault {
        return Some(fault.clone());
    }
    if a.conversion_failures > 0 {
        return Some("The microphone stream could not be captured reliably.".to_owned());
    }
    if a.delivered_frames == 0 || a.source_rate == 0 {
        // A very short tap may end before the first 10 ms packet arrives;
        // that is an empty recording, not a broken microphone.
        return (a.elapsed >= MIN_ELAPSED_FOR_SILENCE_CHECK)
            .then(|| "The microphone did not deliver any audio.".to_owned());
    }

    let rate = a.source_rate as f64;
    let source_frames = (a.delivered_frames + a.lost_frames) as f64;
    let expected = source_frames * SAMPLE_RATE as f64 / rate;
    let difference = (a.accounted_samples as f64 - expected).abs();
    if difference > expected * 0.10 + COVERAGE_SLACK_SAMPLES {
        let coverage = (a.accounted_samples as f64 / expected * 100.0).round() as i64;
        return Some(format!(
            "The microphone stream was incomplete ({coverage}% audio coverage)."
        ));
    }

    let source_seconds = source_frames / rate;
    let elapsed = a.elapsed.as_secs_f64();
    if a.elapsed >= MIN_ELAPSED_FOR_STALL_CHECK && source_seconds < elapsed * 0.5 {
        let coverage = (source_seconds / elapsed * 100.0).round() as i64;
        return Some(format!(
            "The microphone stopped delivering audio ({coverage}% of the recording time)."
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accounting() -> Accounting {
        Accounting {
            conversion_failures: 0,
            fault: None,
            delivered_frames: 48_000 * 3,
            lost_frames: 0,
            source_rate: 48_000,
            accounted_samples: 16_000 * 3,
            elapsed: Duration::from_millis(3_020),
        }
    }

    #[test]
    fn healthy_stream_passes() {
        assert_eq!(integrity_issue(&accounting()), None);
        // Resampler look-ahead keeps a few samples back.
        let a = Accounting {
            accounted_samples: 16_000 * 3 - 30,
            ..accounting()
        };
        assert_eq!(integrity_issue(&a), None);
    }

    #[test]
    fn faults_and_failures_are_reported() {
        let a = Accounting {
            fault: Some("unplugged".into()),
            ..accounting()
        };
        assert_eq!(integrity_issue(&a).as_deref(), Some("unplugged"));
        let a = Accounting {
            conversion_failures: 1,
            ..accounting()
        };
        assert!(integrity_issue(&a).unwrap().contains("reliably"));
    }

    #[test]
    fn no_audio_is_an_issue_only_after_a_real_wait() {
        let a = Accounting {
            delivered_frames: 0,
            accounted_samples: 0,
            source_rate: 0,
            elapsed: Duration::from_millis(80),
            ..accounting()
        };
        assert_eq!(integrity_issue(&a), None);
        let a = Accounting {
            elapsed: Duration::from_secs(1),
            ..a
        };
        assert!(integrity_issue(&a).unwrap().contains("did not deliver"));
    }

    #[test]
    fn lost_frames_reduce_coverage() {
        // 20 % of the device's audio was lost in glitches.
        let a = Accounting {
            delivered_frames: 48_000 * 4,
            lost_frames: 48_000,
            accounted_samples: 16_000 * 4,
            elapsed: Duration::from_secs(5),
            ..accounting()
        };
        assert_eq!(
            integrity_issue(&a).as_deref(),
            Some("The microphone stream was incomplete (80% audio coverage).")
        );
        // A single 10 ms glitch is tolerated.
        let a = Accounting {
            lost_frames: 480,
            delivered_frames: 48_000 * 3 - 480,
            ..accounting()
        };
        assert_eq!(integrity_issue(&a), None);
    }

    #[test]
    fn conversion_loss_is_reported() {
        let a = Accounting {
            accounted_samples: 16_000,
            ..accounting()
        };
        assert!(integrity_issue(&a).unwrap().contains("33% audio coverage"));
    }

    #[test]
    fn stalled_stream_is_reported() {
        let a = Accounting {
            delivered_frames: 48_000,
            accounted_samples: 16_000,
            elapsed: Duration::from_secs(4),
            ..accounting()
        };
        assert!(integrity_issue(&a).unwrap().contains("stopped delivering"));
    }

    #[test]
    fn session_caps_at_five_minutes_without_integrity_issue() {
        let mut session = Session::default();
        let start = Instant::now();
        session.begin(start);
        assert!(session.samples.capacity() >= INITIAL_RESERVATION);
        let block = vec![0.1f32; 16_000];
        let block_sum = sum_of_squares(&block);
        for _ in 0..301 {
            session.push_block(16_000, 16_000, &block, 0.1, block_sum);
        }
        // A block that straddles the cap.
        session.push_block(8_000, 16_000, &block[..8_000], 0.1, block_sum / 2.0);
        let recording = session.finish(start + Duration::from_secs(302));
        assert_eq!(recording.samples.len(), MAX_SAMPLES);
        assert_eq!(recording.duration, AudioCapture::MAX_DURATION);
        assert!(recording.was_truncated);
        assert_eq!(recording.integrity_issue, None);
        assert!((recording.rms - 0.1).abs() < 1e-4);
    }

    #[test]
    fn session_straddling_block_is_split_at_the_cap() {
        let mut session = Session::default();
        let start = Instant::now();
        session.begin(start);
        session.samples.resize(MAX_SAMPLES - 10, 0.0);
        let block = vec![0.5f32; 160];
        session.push_block(160, 16_000, &block, 0.5, sum_of_squares(&block));
        assert_eq!(session.samples.len(), MAX_SAMPLES);
        assert_eq!(session.capped, 150);
        assert!(session.truncated);
        assert!((session.sum_of_squares - 10.0 * 0.25).abs() < 1e-6);
    }

    #[test]
    fn pause_detector_tracks_last_voice() {
        let mut session = Session::default();
        session.begin(Instant::now());
        let loud = vec![0.1f32; 160];
        let quiet = vec![0.0001f32; 160];
        for _ in 0..50 {
            session.push_block(160, 16_000, &loud, 0.1, sum_of_squares(&loud));
        }
        assert_eq!(session.quiet_samples(), 0);
        for _ in 0..30 {
            session.push_block(160, 16_000, &quiet, 0.0001, sum_of_squares(&quiet));
        }
        assert_eq!(session.quiet_samples(), 30 * 160); // 300 ms
        session.push_block(160, 16_000, &loud, 0.1, sum_of_squares(&loud));
        assert_eq!(session.quiet_samples(), 0);
    }

    #[test]
    fn recycled_buffer_is_reused() {
        let capture = AudioCapture::new();
        let mut buffer = Vec::with_capacity(INITIAL_RESERVATION);
        buffer.push(1.0);
        let pointer = buffer.as_ptr();
        capture.recycle(buffer);
        let mut session = capture.shared.session.lock();
        session.begin(Instant::now());
        assert_eq!(session.samples.as_ptr(), pointer);
        assert!(session.samples.is_empty());
        drop(session);
        // Oversized buffers are not retained.
        capture.shared.session.lock().recording = false;
        capture.recycle(Vec::with_capacity(MAX_RETAINED_SAMPLES + 1));
        assert!(capture.shared.session.lock().spare.capacity() <= MAX_RETAINED_SAMPLES);
    }

    #[test]
    fn public_types_are_thread_safe() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AudioCapture>();
        assert_send_sync::<crate::DeviceWatcher>();
        assert_send_sync::<crate::AudioLevel>();
    }

    #[test]
    fn idle_capture_reports_nothing() {
        let capture = AudioCapture::new();
        assert!(!capture.is_recording());
        assert!(!capture.is_stream_open());
        assert_eq!(capture.open_route_id(), None);
        assert_eq!(capture.recorded_duration(), Duration::ZERO);
        assert_eq!(capture.quiet_duration(), Duration::ZERO);
        assert!(capture.snapshot(Duration::from_secs(30)).is_empty());
        let recording = capture.stop(false);
        assert!(recording.samples.is_empty() && recording.integrity_issue.is_none());
    }
}
