//! The WASAPI capture thread behind [`AudioCapture`](crate::AudioCapture).
//!
//! One thread per open stream: it joins the MTA, registers with MMCSS
//! ("Pro Audio"), opens the endpoint in shared, event-driven mode and pumps
//! packets until told to quit or the device goes away. Windows converts to
//! 16 kHz mono `f32` (`AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`) when it can;
//! otherwise the thread downmixes and resamples the mix format itself.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use windows::Win32::Foundation::{E_ACCESSDENIED, HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_IN_USE,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient,
    IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture,
    eConsole,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, WaitForMultipleObjects,
};
use windows::core::{GUID, HRESULT, HSTRING, w};

use crate::SAMPLE_RATE;
use crate::capture::{Shared, sum_of_squares};
use crate::com::{ComApartment, Event, take_pwstr};
use crate::resample::Resampler;

/// Shared-mode buffer size. Capture events still arrive every device period
/// (10 ms); the larger buffer only adds headroom if the thread is delayed.
const BUFFER_DURATION_HNS: i64 = 2_000_000; // 200 ms
const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
/// Environment switch to test the mix-format + own-resampler path.
const FORCE_MIX_FORMAT_ENV: &str = "WHISPRGO_AUDIO_FORCE_MIX_FORMAT";

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

/// Control-side handle of a running capture thread.
pub(crate) struct StreamHandle {
    /// Ownership token: the thread only touches the recording while
    /// `Shared::owner` holds this ID, so a stream that is still shutting down
    /// can never write into the next recording.
    id: u64,
    requested: Option<String>,
    endpoint_id: String,
    description: String,
    alive: Arc<AtomicBool>,
    quit: Arc<Event>,
    thread: Option<JoinHandle<()>>,
}

struct OpenInfo {
    endpoint_id: String,
    description: String,
}

impl StreamHandle {
    /// Starts the capture thread and waits until the device is running (or
    /// failed to open) so errors reach `start` synchronously.
    pub(crate) fn open(
        route: Option<&str>,
        shared: Arc<Shared>,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let started = Instant::now();
        let quit = Arc::new(Event::new(true).context("Could not create the capture stop event.")?);
        let alive = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<OpenInfo>>(1);
        let requested = route.map(str::to_owned);
        let id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        let thread = {
            let route = requested.clone();
            let quit = quit.clone();
            let alive = alive.clone();
            std::thread::Builder::new()
                .name("whisprgo-capture".into())
                .spawn(move || capture_thread(id, route, shared, alive, quit, ready_tx))
                .context("Could not start the microphone thread.")?
        };

        match ready_rx.recv_timeout(timeout) {
            Ok(Ok(info)) => {
                log::info!(
                    "Microphone stream open in {} ms: {}",
                    started.elapsed().as_millis(),
                    info.description
                );
                Ok(Self {
                    id,
                    requested,
                    endpoint_id: info.endpoint_id,
                    description: info.description,
                    alive,
                    quit,
                    thread: Some(thread),
                })
            }
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                // Leave the thread to finish opening and tear itself down.
                quit.set();
                Err(anyhow!("The microphone did not respond in time."))
            }
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn requested_route(&self) -> Option<&str> {
        self.requested.as_deref()
    }

    pub(crate) fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    pub(crate) fn description(&self) -> &str {
        &self.description
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub(crate) fn alive_flag(&self) -> Arc<AtomicBool> {
        self.alive.clone()
    }

    /// Stops the stream. With `wait` the call returns after the device was
    /// released; otherwise the thread finishes in the background.
    pub(crate) fn close(mut self, wait: bool) {
        self.quit.set();
        if let Some(thread) = self.thread.take()
            && wait
        {
            let _ = thread.join();
        }
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.quit.set();
    }
}

/// MMCSS registration for the capture thread.
struct Mmcss(HANDLE);

impl Mmcss {
    fn register() -> Option<Self> {
        let mut task_index = 0u32;
        // SAFETY: registers the current thread with MMCSS; reverted in Drop.
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) } {
            Ok(handle) => Some(Self(handle)),
            Err(error) => {
                log::warn!("MMCSS registration failed: {error}");
                None
            }
        }
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        // SAFETY: reverts the registration made on this same thread.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

fn capture_thread(
    id: u64,
    route: Option<String>,
    shared: Arc<Shared>,
    alive: Arc<AtomicBool>,
    quit: Arc<Event>,
    ready: mpsc::SyncSender<anyhow::Result<OpenInfo>>,
) {
    let _com = match ComApartment::enter() {
        Ok(com) => com,
        Err(error) => {
            let _ = ready.send(Err(anyhow!("COM initialization failed: {error}")));
            return;
        }
    };
    let _mmcss = Mmcss::register();
    let audio_event = match Event::new(false) {
        Ok(event) => event,
        Err(error) => {
            let _ = ready.send(Err(anyhow!("Could not create the capture event: {error}")));
            return;
        }
    };
    let stream = match open_stream(route.as_deref(), &audio_event) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    // SAFETY: the client was initialized by open_stream on this thread.
    if let Err(error) = unsafe { stream.client.Start() } {
        let _ = ready.send(Err(anyhow!(describe_error(error))));
        return;
    }
    alive.store(true, Ordering::Release);
    let info = OpenInfo {
        endpoint_id: stream.endpoint_id.clone(),
        description: stream.description(),
    };
    if ready.send(Ok(info)).is_ok()
        && let Some(error) = pump(id, &stream, &shared, &audio_event, &quit)
    {
        let message = if error.code() == AUDCLNT_E_DEVICE_INVALIDATED {
            "The microphone was disconnected during recording.".to_owned()
        } else {
            format!("The microphone stream failed during recording ({error}).")
        };
        log::warn!("Microphone stream ended: {error}");
        let mut session = shared.session.lock();
        if session.recording && shared.owner.load(Ordering::Acquire) == id {
            session.note_fault(message);
            shared.level.reset();
        }
    }
    alive.store(false, Ordering::Release);
    // SAFETY: stops the client started above; ignored if the device is gone.
    let _ = unsafe { stream.client.Stop() };
    drop(stream); // release COM objects before the apartment guard
}

/// Pumps packets until the quit event fires (`None`) or the stream fails.
fn pump(
    id: u64,
    stream: &OpenStream,
    shared: &Shared,
    audio_event: &Event,
    quit: &Event,
) -> Option<windows::core::Error> {
    let handles = [audio_event.handle(), quit.handle()];
    let mut converter = Converter::new(stream.format);
    let mut tracker = PacketTracker {
        position_rate: stream.position_rate,
        ..PacketTracker::default()
    };
    loop {
        // SAFETY: both handles stay valid for the duration of the wait.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, 2_000) };
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            return None;
        }
        if wait == WAIT_FAILED {
            return Some(windows::core::Error::from_thread());
        }
        // Signalled (or a 2 s timeout): drain every packet that is ready.
        loop {
            // SAFETY: GetNextPacketSize/GetBuffer/ReleaseBuffer follow the
            // documented sequence on the thread that owns the client.
            unsafe {
                let frames_ready = match stream.capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(error) => return Some(error),
                };
                if frames_ready == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut::<u8>();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut position = 0u64;
                if let Err(error) = stream.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut position),
                    None,
                ) {
                    return Some(error);
                }
                if frames == 0 {
                    let _ = stream.capture.ReleaseBuffer(0);
                    break;
                }
                // The idle gate: nothing below runs between dictations.
                if shared.gate.load(Ordering::Acquire) && shared.owner.load(Ordering::Acquire) == id
                {
                    process_packet(
                        shared,
                        &mut converter,
                        &mut tracker,
                        data,
                        frames,
                        flags,
                        position,
                    );
                }
                if let Err(error) = stream.capture.ReleaseBuffer(frames) {
                    return Some(error);
                }
            }
        }
    }
}

/// Per-recording packet continuity tracking on the capture thread.
#[derive(Default)]
struct PacketTracker {
    generation: Option<u64>,
    /// Expected device position of the next packet, in `position_rate` frames.
    next_position: Option<u64>,
    /// Rate of the device position counter. With Windows doing the
    /// conversion this is the engine (mix format) rate, not 16 kHz.
    position_rate: u32,
    packets: u32,
}

/// # Safety
/// `data` must point to `frames` frames of the stream format (or be ignored
/// because the packet is flagged silent).
unsafe fn process_packet(
    shared: &Shared,
    converter: &mut Converter,
    tracker: &mut PacketTracker,
    data: *const u8,
    frames: u32,
    flags: u32,
    position: u64,
) {
    let generation = shared.generation.load(Ordering::Acquire);
    if tracker.generation != Some(generation) {
        // A new recording: drop resampler history and continuity state.
        tracker.generation = Some(generation);
        tracker.next_position = None;
        tracker.packets = 0;
        converter.reset();
    }
    if tracker.packets < 4 {
        tracker.packets += 1;
        log::trace!("packet: {frames} frames, flags {flags:#x}, device position {position}");
    }
    let rate = converter.format.rate as u64;
    let position_rate = (tracker.position_rate as u64).max(1);
    // WASAPI flags a glitch (overrun) with DATA_DISCONTINUITY; the device
    // position tells how many frames were lost. Positions are only consulted
    // for flagged packets, so drivers with odd position semantics cannot
    // invent losses.
    let mut lost = 0u64;
    if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0
        && let Some(expected) = tracker.next_position
        && position > expected
    {
        lost = ((position - expected) * rate / position_rate).min(rate * 10);
    }
    tracker.next_position = Some(position + (frames as u64 * position_rate).div_ceil(rate));

    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
    // SAFETY: forwarded from the caller.
    let block = unsafe { converter.convert(data, frames as usize, silent) };
    let sum = sum_of_squares(block);
    let rate = rate as u32;
    let rms = if block.is_empty() {
        0.0
    } else {
        (sum / block.len() as f64).sqrt() as f32
    };

    {
        let mut session = shared.session.lock();
        if !session.recording {
            return;
        }
        if !sum.is_finite() {
            session.note_conversion_failure();
            return;
        }
        if lost > 0 {
            log::warn!("Microphone glitch: {lost} frames lost");
            session.note_lost_frames(lost, rate);
        }
        session.push_block(frames as u64, rate, block, rms, sum);
        // Stored under the lock so it cannot land after stop() reset the meter.
        if !block.is_empty() {
            shared.level.store_rms(rms);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleKind {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Clone, Copy, Debug)]
struct SourceFormat {
    kind: SampleKind,
    channels: usize,
    rate: u32,
    block_align: usize,
}

impl SourceFormat {
    const TARGET: SourceFormat = SourceFormat {
        kind: SampleKind::F32,
        channels: 1,
        rate: SAMPLE_RATE,
        block_align: 4,
    };

    fn target_waveformat() -> WAVEFORMATEX {
        WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: 1,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 32,
            cbSize: 0,
        }
    }

    fn is_target(&self) -> bool {
        self.kind == SampleKind::F32 && self.channels == 1 && self.rate == SAMPLE_RATE
    }

    /// # Safety
    /// `format` must point to a valid WAVEFORMATEX (or WAVEFORMATEXTENSIBLE).
    unsafe fn parse(format: *const WAVEFORMATEX) -> Option<Self> {
        // SAFETY: WAVEFORMATEX is packed; read it unaligned.
        let wf = unsafe { std::ptr::read_unaligned(format) };
        let mut tag = wf.wFormatTag;
        if tag == WAVE_FORMAT_EXTENSIBLE_TAG && wf.cbSize >= 22 {
            // SubFormat follows WAVEFORMATEX (18 bytes), Samples (2) and the
            // channel mask (4).
            let sub: GUID =
                unsafe { std::ptr::read_unaligned((format as *const u8).add(24) as *const GUID) };
            tag = if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                WAVE_FORMAT_IEEE_FLOAT as u16
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                WAVE_FORMAT_PCM_TAG
            } else {
                return None;
            };
        }
        let kind = match (tag, wf.wBitsPerSample) {
            (t, 32) if t == WAVE_FORMAT_IEEE_FLOAT as u16 => SampleKind::F32,
            (WAVE_FORMAT_PCM_TAG, 16) => SampleKind::I16,
            (WAVE_FORMAT_PCM_TAG, 24) => SampleKind::I24,
            (WAVE_FORMAT_PCM_TAG, 32) => SampleKind::I32,
            _ => return None,
        };
        let channels = wf.nChannels as usize;
        let rate = wf.nSamplesPerSec;
        if channels == 0 || rate == 0 || (wf.nBlockAlign as usize) < channels {
            return None;
        }
        Some(Self {
            kind,
            channels,
            rate,
            block_align: wf.nBlockAlign as usize,
        })
    }
}

/// Converts packets to 16 kHz mono, reusing its buffers.
struct Converter {
    format: SourceFormat,
    mono: Vec<f32>,
    out: Vec<f32>,
    resampler: Option<Resampler>,
}

impl Converter {
    fn new(format: SourceFormat) -> Self {
        Self {
            format,
            mono: Vec::with_capacity(4_096),
            out: Vec::with_capacity(4_096),
            resampler: (format.rate != SAMPLE_RATE)
                .then(|| Resampler::new(format.rate, SAMPLE_RATE)),
        }
    }

    fn reset(&mut self) {
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
    }

    /// # Safety
    /// Unless `silent`, `data` must point to `frames` frames of `self.format`.
    unsafe fn convert(&mut self, data: *const u8, frames: usize, silent: bool) -> &[f32] {
        let format = self.format;
        self.mono.clear();
        if silent || data.is_null() {
            self.mono.resize(frames, 0.0);
        } else if format.is_target() && (data as usize).is_multiple_of(std::mem::align_of::<f32>())
        {
            // Windows already delivers 16 kHz mono f32: no conversion at all.
            // SAFETY: aligned f32 data of `frames` samples, valid until ReleaseBuffer.
            return unsafe { std::slice::from_raw_parts(data as *const f32, frames) };
        } else {
            // SAFETY: the caller guarantees `frames * block_align` readable bytes.
            let bytes = unsafe { std::slice::from_raw_parts(data, frames * format.block_align) };
            let width = format.block_align / format.channels;
            let scale = 1.0 / format.channels as f32;
            for frame in bytes.chunks_exact(format.block_align) {
                let mut sum = 0.0f32;
                for sample in frame.chunks_exact(width).take(format.channels) {
                    sum += decode_sample(format.kind, sample);
                }
                self.mono.push(sum * scale);
            }
        }
        match &mut self.resampler {
            None => &self.mono,
            Some(resampler) => {
                self.out.clear();
                resampler.process(&self.mono, &mut self.out);
                &self.out
            }
        }
    }
}

fn decode_sample(kind: SampleKind, b: &[u8]) -> f32 {
    match kind {
        SampleKind::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        SampleKind::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
        SampleKind::I24 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
        SampleKind::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
    }
}

struct OpenStream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    endpoint_id: String,
    format: SourceFormat,
    /// Rate of GetBuffer's device position counter.
    position_rate: u32,
    converted_by_windows: bool,
}

impl OpenStream {
    fn description(&self) -> String {
        let f = &self.format;
        if self.converted_by_windows {
            format!(
                "{} (16 kHz mono f32, converted by Windows from {} Hz)",
                self.endpoint_id, self.position_rate
            )
        } else {
            format!(
                "{} (mix format {} Hz, {} ch, {:?}; resampled to 16 kHz mono)",
                self.endpoint_id, f.rate, f.channels, f.kind
            )
        }
    }
}

fn open_stream(route: Option<&str>, event: &Event) -> anyhow::Result<OpenStream> {
    // SAFETY: MMDevice/WASAPI calls on a COM-initialized thread; the mix
    // format allocation is freed with CoTaskMemFree.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| anyhow!("The Windows audio device list is unavailable ({e})."))?;
        let device: IMMDevice = match route {
            Some(id) => enumerator
                .GetDevice(&HSTRING::from(id))
                .map_err(|_| anyhow!("The selected microphone is not connected."))?,
            None => enumerator
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .map_err(|_| anyhow!("No microphone is connected."))?,
        };
        if device.GetState().map_err(|e| anyhow!(describe_error(e)))? != DEVICE_STATE_ACTIVE {
            return Err(anyhow!("The selected microphone is not connected."));
        }
        let endpoint_id = take_pwstr(device.GetId().map_err(|e| anyhow!(describe_error(e)))?);

        if std::env::var_os(FORCE_MIX_FORMAT_ENV).is_none() {
            let target = SourceFormat::target_waveformat();
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            match initialize(&device, &target, flags) {
                Ok(client) => {
                    return finish_open(client, event, endpoint_id, SourceFormat::TARGET, true);
                }
                Err(error) if is_fatal_open_error(error.code()) => {
                    return Err(anyhow!(describe_error(error)));
                }
                Err(error) => {
                    log::info!(
                        "Windows cannot convert this microphone to 16 kHz ({error}); using its mix format"
                    );
                }
            }
        }

        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| anyhow!(describe_error(e)))?;
        let mix = client
            .GetMixFormat()
            .map_err(|e| anyhow!(describe_error(e)))?;
        let format = SourceFormat::parse(mix);
        let result = match format {
            Some(_) => client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                BUFFER_DURATION_HNS,
                0,
                mix,
                None,
            ),
            None => Ok(()),
        };
        CoTaskMemFree(Some(mix as *const _));
        let format =
            format.ok_or_else(|| anyhow!("The microphone uses an unsupported audio format."))?;
        result.map_err(|e| anyhow!(describe_error(e)))?;
        finish_open(client, event, endpoint_id, format, false)
    }
}

unsafe fn initialize(
    device: &IMMDevice,
    format: &WAVEFORMATEX,
    extra_flags: u32,
) -> windows::core::Result<IAudioClient> {
    // SAFETY: caller guarantees a COM-initialized thread.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | extra_flags,
            BUFFER_DURATION_HNS,
            0,
            format,
            None,
        )?;
        Ok(client)
    }
}

unsafe fn finish_open(
    client: IAudioClient,
    event: &Event,
    endpoint_id: String,
    format: SourceFormat,
    converted_by_windows: bool,
) -> anyhow::Result<OpenStream> {
    // SAFETY: the client is initialized for event-driven capture.
    unsafe {
        client
            .SetEventHandle(event.handle())
            .map_err(|e| anyhow!(describe_error(e)))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| anyhow!(describe_error(e)))?;
        // With AUTOCONVERTPCM the position counts engine frames.
        let position_rate = if converted_by_windows {
            match client.GetMixFormat() {
                Ok(mix) => {
                    let rate = std::ptr::read_unaligned(mix).nSamplesPerSec;
                    CoTaskMemFree(Some(mix as *const _));
                    if rate > 0 { rate } else { format.rate }
                }
                Err(_) => format.rate,
            }
        } else {
            format.rate
        };
        Ok(OpenStream {
            client,
            capture,
            endpoint_id,
            format,
            position_rate,
            converted_by_windows,
        })
    }
}

/// Errors that a different stream format cannot fix.
fn is_fatal_open_error(code: HRESULT) -> bool {
    code == E_ACCESSDENIED
        || code == AUDCLNT_E_DEVICE_INVALIDATED
        || code == AUDCLNT_E_DEVICE_IN_USE
        || code == AUDCLNT_E_SERVICE_NOT_RUNNING
}

fn describe_error(error: windows::core::Error) -> String {
    let code = error.code();
    if code == E_ACCESSDENIED {
        "Windows blocked microphone access. Turn on \u{201c}Let desktop apps access your microphone\u{201d} in Settings \u{203a} Privacy & security \u{203a} Microphone.".to_owned()
    } else if code == AUDCLNT_E_DEVICE_INVALIDATED || code == HRESULT(0x8007_0490_u32 as i32) {
        "The microphone is no longer connected.".to_owned()
    } else if code == AUDCLNT_E_DEVICE_IN_USE {
        "The microphone is in use by another app in exclusive mode.".to_owned()
    } else if code == AUDCLNT_E_SERVICE_NOT_RUNNING {
        "The Windows Audio service is not running.".to_owned()
    } else {
        format!("The microphone could not be opened ({error}).")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converter_downmixes_and_resamples_int16_stereo() {
        let format = SourceFormat {
            kind: SampleKind::I16,
            channels: 2,
            rate: 48_000,
            block_align: 4,
        };
        let mut converter = Converter::new(format);
        // 10 ms of a 1 kHz tone, left = right.
        let mut bytes = Vec::new();
        for i in 0..480 {
            let v = (0.5
                * (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / 48_000.0).sin()
                * 32_767.0) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let mut total = 0;
        for _ in 0..10 {
            // SAFETY: bytes holds 480 stereo i16 frames.
            let block = unsafe { converter.convert(bytes.as_ptr(), 480, false) };
            total += block.len();
            assert!(block.iter().all(|v| v.abs() <= 0.51));
        }
        // 100 ms in → ~1600 samples out (minus the look-ahead still held back).
        assert!((1_500..=1_600).contains(&total), "{total}");
        // Silent packets produce zeros without reading the data pointer.
        converter.reset();
        let block = unsafe { converter.convert(std::ptr::null(), 480, true) };
        assert!(block.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn converter_fast_path_borrows_target_format() {
        let mut converter = Converter::new(SourceFormat::TARGET);
        let samples = vec![0.25f32; 160];
        let block = unsafe { converter.convert(samples.as_ptr() as *const u8, 160, false) };
        assert_eq!(block.as_ptr(), samples.as_ptr());
        assert_eq!(block.len(), 160);
    }

    #[test]
    fn parses_extensible_float_mix_format() {
        #[repr(C, packed(1))]
        struct Extensible {
            format: WAVEFORMATEX,
            samples: u16,
            mask: u32,
            sub: GUID,
        }
        let ext = Extensible {
            format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 384_000,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            samples: 32,
            mask: 3,
            sub: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        let parsed = unsafe { SourceFormat::parse(&ext.format) }.unwrap();
        assert_eq!(parsed.kind, SampleKind::F32);
        assert_eq!(
            (parsed.channels, parsed.rate, parsed.block_align),
            (2, 48_000, 8)
        );
    }
}
