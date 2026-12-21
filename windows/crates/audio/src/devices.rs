//! Capture endpoints and the route WhisprGo records from.

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_DeviceDesc, PKEY_Device_EnumeratorName, PKEY_Device_FriendlyName,
    PKEY_DeviceInterface_FriendlyName,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, eCapture, eConsole,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, STGM_READ};
use windows::core::{PCWSTR, implement};

use crate::com::{ComApartment, property_string, take_pwstr};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transport {
    /// Internal laptop/array microphone or onboard (HD Audio) input.
    BuiltIn,
    Usb,
    Bluetooth,
    /// Virtual drivers (VB-Cable, NVIDIA Broadcast, Voicemeeter, ...).
    Virtual,
    Other,
}

impl Transport {
    /// Short label for settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Transport::BuiltIn => "Built in",
            Transport::Usb => "USB",
            Transport::Bluetooth => "Bluetooth",
            Transport::Virtual => "Virtual device",
            Transport::Other => "External device",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AudioInputRoute {
    /// Stable WASAPI endpoint ID (IMMDevice::GetId).
    pub id: String,
    /// Friendly name, such as "Microphone (Realtek(R) Audio)".
    pub name: String,
    pub transport: Transport,
    /// Whether this is the Windows default capture endpoint (eConsole role).
    pub is_default: bool,
}

impl AudioInputRoute {
    pub fn is_bluetooth(&self) -> bool {
        self.transport == Transport::Bluetooth
    }
}

/// `{b3f8fa53-0004-438e-9003-51a46e139bfc},2`: the endpoint's parent device
/// instance path, such as `{1}.USB\VID_19F7&PID_0015&MI_00\...` or
/// `{1}.BTHHFENUM\BTHHFPAUDIO\...`.
const PKEY_ENDPOINT_PARENT_INSTANCE: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc),
    pid: 2,
};

/// Active capture endpoints. Never fails: returns an empty list on error.
pub fn list_input_routes() -> Vec<AudioInputRoute> {
    match enumerate() {
        Ok(routes) => routes,
        Err(error) => {
            log::warn!("Capture endpoint enumeration failed: {error}");
            Vec::new()
        }
    }
}

fn enumerate() -> windows::core::Result<Vec<AudioInputRoute>> {
    let _com = ComApartment::enter()?;
    // SAFETY: standard MMDevice API usage on a COM-initialized thread.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let default_id = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .and_then(|d| d.GetId())
            .map(take_pwstr)
            .ok();
        let collection = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        let count = collection.GetCount()?;
        let mut routes = Vec::with_capacity(count as usize);
        for index in 0..count {
            let Ok(device) = collection.Item(index) else {
                continue;
            };
            if let Some(route) = describe(&device, default_id.as_deref()) {
                routes.push(route);
            }
        }
        Ok(routes)
    }
}

unsafe fn describe(device: &IMMDevice, default_id: Option<&str>) -> Option<AudioInputRoute> {
    // SAFETY: caller guarantees a COM-initialized thread and a valid device.
    unsafe {
        let id = take_pwstr(device.GetId().ok()?);
        if id.is_empty() {
            return None;
        }
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let name = property_string(&store, &PKEY_Device_FriendlyName)
            .or_else(|| property_string(&store, &PKEY_Device_DeviceDesc))
            .unwrap_or_else(|| "Microphone".to_owned());
        let enumerator = property_string(&store, &PKEY_Device_EnumeratorName).unwrap_or_default();
        let instance = property_string(&store, &PKEY_ENDPOINT_PARENT_INSTANCE).unwrap_or_default();
        let adapter =
            property_string(&store, &PKEY_DeviceInterface_FriendlyName).unwrap_or_default();
        let transport = classify_transport(&enumerator, &instance, &format!("{name} {adapter}"));
        Some(AudioInputRoute {
            is_default: default_id == Some(id.as_str()),
            id,
            name,
            transport,
        })
    }
}

/// Names of well-known virtual capture drivers (lower case).
const VIRTUAL_NAME_HINTS: &[&str] = &[
    "virtual",
    "vb-audio",
    "voicemeeter",
    "cable output",
    "nvidia broadcast",
    "steam streaming",
    "voicemod",
    "krisp",
    "wave link",
    "obs ",
];

/// Classifies an endpoint from its bus enumerator (`PKEY_Device_EnumeratorName`,
/// e.g. `USB`, `HDAUDIO`, `BTHHFENUM`, `ROOT`), its parent device instance
/// path, and its names.
pub(crate) fn classify_transport(enumerator: &str, instance_path: &str, names: &str) -> Transport {
    let enumerator = enumerator.trim().to_ascii_uppercase();
    let path = instance_path.to_ascii_uppercase();
    // The instance path looks like "{1}.USB\VID_..."; its bus is the part
    // before the first backslash.
    let path_bus = path
        .split('\\')
        .next()
        .map(|head| head.rsplit('.').next().unwrap_or(head).to_owned())
        .unwrap_or_default();
    let bus = if enumerator.is_empty() {
        path_bus.as_str()
    } else {
        enumerator.as_str()
    };

    // Bluetooth: classic hands-free (BTHHFENUM), A2DP/AVRCP (BTHENUM), LE Audio
    // (BTHLEDEVICE / BTHLE), or any path mentioning Bluetooth.
    if bus.starts_with("BTH")
        || path.contains("BTHHFENUM")
        || path.contains("BTHENUM")
        || path.contains("BTHLE")
        || path.contains("BLUETOOTH")
    {
        return Transport::Bluetooth;
    }
    if bus == "ROOT" {
        return Transport::Virtual;
    }
    if bus == "USB" || bus == "USBAUDIO" {
        return Transport::Usb;
    }
    let names = names.to_lowercase();
    if VIRTUAL_NAME_HINTS.iter().any(|hint| names.contains(hint)) {
        return Transport::Virtual;
    }
    match bus {
        "HDAUDIO" | "INTELAUDIO" | "ACPI" | "PCI" | "SOUNDWIRE" | "SDCA" | "ACP" | "QCAUDIO" => {
            Transport::BuiltIn
        }
        _ => Transport::Other,
    }
}

/// Chooses the endpoint to record from, mirroring the Mac app's policy that
/// Bluetooth headset microphones are never used implicitly (opening them
/// drops headphones into the low-quality hands-free profile):
///
/// 1. `preferred` (a pinned endpoint ID) if it is connected and either not
///    Bluetooth or listed in `allowed`.
/// 2. A connected endpoint listed in `allowed` (explicit exceptions win).
/// 3. The Windows default capture endpoint unless it is Bluetooth.
/// 4. The first non-Bluetooth endpoint, preferring built-in, then USB.
///
/// Returns `None` when only Bluetooth (or no) inputs are available.
///
/// In step 2 an allowed endpoint that is also the Windows default wins over
/// other allowed endpoints; otherwise the enumeration order decides. In step 4
/// the order is built-in, USB, other, then virtual drivers last.
pub fn select_route(
    routes: &[AudioInputRoute],
    preferred: Option<&str>,
    allowed: &BTreeMap<String, String>,
) -> Option<AudioInputRoute> {
    if let Some(preferred) = preferred
        && let Some(route) = routes.iter().find(|r| r.id == preferred)
        && (!route.is_bluetooth() || allowed.contains_key(&route.id))
    {
        return Some(route.clone());
    }

    let mut allowed_routes = routes.iter().filter(|r| allowed.contains_key(&r.id));
    if let Some(route) = routes
        .iter()
        .find(|r| r.is_default && allowed.contains_key(&r.id))
        .or_else(|| allowed_routes.next())
    {
        return Some(route.clone());
    }

    if let Some(route) = routes.iter().find(|r| r.is_default && !r.is_bluetooth()) {
        return Some(route.clone());
    }

    let rank = |t: Transport| match t {
        Transport::BuiltIn => 0,
        Transport::Usb => 1,
        Transport::Other => 2,
        Transport::Virtual => 3,
        Transport::Bluetooth => 4,
    };
    routes
        .iter()
        .filter(|r| !r.is_bluetooth())
        .min_by_key(|r| rank(r.transport)) // min_by_key keeps the first of equals
        .cloned()
}

/// Delay that coalesces the burst of notifications Windows sends for one
/// change (added + state changed + default changed).
const DEBOUNCE: Duration = Duration::from_millis(200);
/// Upper bound on how long a continuous burst can postpone the callback.
const DEBOUNCE_MAX: Duration = Duration::from_secs(1);

enum WatchMessage {
    Changed,
    Quit,
}

/// Registered IMMNotificationClient. Dropping it unregisters the callback.
pub struct DeviceWatcher {
    tx: Sender<WatchMessage>,
    thread: Option<JoinHandle<()>>,
}

impl DeviceWatcher {
    /// Calls `on_change` (from a COM thread) whenever a capture endpoint is
    /// added, removed, changes state, or the default capture device changes.
    ///
    /// Bursts of notifications are coalesced (200 ms) and `on_change` is
    /// always called from the watcher's own background thread, never while
    /// Windows holds its notification lock.
    pub fn start(on_change: impl Fn() + Send + Sync + 'static) -> anyhow::Result<Self> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<()>>(1);
        let notify_tx = tx.clone();
        let thread = std::thread::Builder::new()
            .name("whisprgo-device-watcher".into())
            .spawn(move || watch_thread(notify_tx, rx, ready_tx, on_change))
            .context("Could not start the microphone watcher thread.")?;
        let watcher = Self {
            tx,
            thread: Some(thread),
        };
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(watcher),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(anyhow::anyhow!("The microphone watcher did not start.")),
        }
    }
}

impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        let _ = self.tx.send(WatchMessage::Quit);
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

fn watch_thread(
    notify_tx: Sender<WatchMessage>,
    rx: Receiver<WatchMessage>,
    ready: mpsc::SyncSender<anyhow::Result<()>>,
    on_change: impl Fn(),
) {
    let registration = (|| -> anyhow::Result<_> {
        let com = ComApartment::enter()?;
        // SAFETY: COM is initialized on this thread for the whole registration.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IMMNotificationClient = Notifier { tx: notify_tx }.into();
            enumerator.RegisterEndpointNotificationCallback(&client)?;
            Ok((com, enumerator, client))
        }
    })();
    let (com, enumerator, client) = match registration {
        Ok(parts) => {
            let _ = ready.send(Ok(()));
            parts
        }
        Err(error) => {
            let _ = ready.send(Err(error.context("Could not watch for microphone changes.")));
            return;
        }
    };

    'outer: while let Ok(WatchMessage::Changed) = rx.recv() {
        // Coalesce the rest of the burst.
        let first = Instant::now();
        loop {
            let left = DEBOUNCE_MAX.saturating_sub(first.elapsed());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(DEBOUNCE.min(left)) {
                Ok(WatchMessage::Changed) => continue,
                Ok(WatchMessage::Quit) | Err(RecvTimeoutError::Disconnected) => break 'outer,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
        on_change();
    }

    // SAFETY: unregisters the client registered above on the same thread.
    unsafe {
        let _ = enumerator.UnregisterEndpointNotificationCallback(&client);
    }
    drop(client);
    drop(enumerator);
    drop(com);
}

#[implement(IMMNotificationClient)]
struct Notifier {
    tx: Sender<WatchMessage>,
}

impl Notifier {
    fn notify_if_capture(&self, id: &PCWSTR) {
        if is_capture_endpoint_id(id) {
            let _ = self.tx.send(WatchMessage::Changed);
        }
    }
}

/// Endpoint IDs are `{0.0.F.00000000}.{guid}` where F is the data flow
/// (0 = render, 1 = capture). Unknown formats are treated as capture so no
/// change is missed.
fn is_capture_endpoint_id(id: &PCWSTR) -> bool {
    if id.is_null() {
        return true;
    }
    // SAFETY: Windows passes a valid NUL-terminated string for the call's duration.
    let text = unsafe { id.to_string() }.unwrap_or_default();
    capture_flow_from_id(&text).unwrap_or(true)
}

fn capture_flow_from_id(id: &str) -> Option<bool> {
    let rest = id.strip_prefix("{0.0.")?;
    match rest.chars().next()? {
        '0' => Some(false),
        '1' => Some(true),
        _ => None,
    }
}

impl IMMNotificationClient_Impl for Notifier_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, _state: DEVICE_STATE) -> windows::core::Result<()> {
        self.notify_if_capture(id);
        Ok(())
    }

    fn OnDeviceAdded(&self, id: &PCWSTR) -> windows::core::Result<()> {
        self.notify_if_capture(id);
        Ok(())
    }

    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        self.notify_if_capture(id);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eCapture {
            let _ = self.tx.send(WatchMessage::Changed);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, id: &PCWSTR, key: &PROPERTYKEY) -> windows::core::Result<()> {
        // Only renames matter to the route list; other properties change often.
        if *key == PKEY_Device_FriendlyName {
            self.notify_if_capture(id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, transport: Transport, is_default: bool) -> AudioInputRoute {
        AudioInputRoute {
            id: id.into(),
            name: format!("Mic {id}"),
            transport,
            is_default,
        }
    }

    fn allow(ids: &[&str]) -> BTreeMap<String, String> {
        ids.iter()
            .map(|id| (id.to_string(), format!("Mic {id}")))
            .collect()
    }

    fn pick(
        routes: &[AudioInputRoute],
        preferred: Option<&str>,
        allowed: &[&str],
    ) -> Option<String> {
        select_route(routes, preferred, &allow(allowed)).map(|r| r.id)
    }

    #[test]
    fn preferred_wins_when_connected_and_safe() {
        let routes = [
            route("bi", Transport::BuiltIn, true),
            route("usb", Transport::Usb, false),
        ];
        assert_eq!(pick(&routes, Some("usb"), &[]).as_deref(), Some("usb"));
    }

    #[test]
    fn preferred_bluetooth_needs_explicit_allowance() {
        let routes = [
            route("bt", Transport::Bluetooth, true),
            route("bi", Transport::BuiltIn, false),
        ];
        assert_eq!(pick(&routes, Some("bt"), &[]).as_deref(), Some("bi"));
        assert_eq!(pick(&routes, Some("bt"), &["bt"]).as_deref(), Some("bt"));
    }

    #[test]
    fn disconnected_preferred_falls_through() {
        let routes = [route("usb", Transport::Usb, true)];
        assert_eq!(pick(&routes, Some("gone"), &[]).as_deref(), Some("usb"));
    }

    #[test]
    fn allowed_beats_default_and_prefers_allowed_default() {
        let routes = [
            route("bi", Transport::BuiltIn, true),
            route("rode", Transport::Usb, false),
            route("other", Transport::Usb, false),
        ];
        assert_eq!(pick(&routes, None, &["rode"]).as_deref(), Some("rode"));
        // Unconnected allowed entries are ignored.
        assert_eq!(pick(&routes, None, &["missing"]).as_deref(), Some("bi"));
        let routes = [
            route("a", Transport::Usb, false),
            route("b", Transport::Usb, true),
        ];
        assert_eq!(pick(&routes, None, &["a", "b"]).as_deref(), Some("b"));
    }

    #[test]
    fn allowed_bluetooth_is_usable() {
        let routes = [
            route("bt", Transport::Bluetooth, false),
            route("bi", Transport::BuiltIn, true),
        ];
        assert_eq!(pick(&routes, None, &["bt"]).as_deref(), Some("bt"));
    }

    #[test]
    fn default_used_unless_bluetooth() {
        let routes = [
            route("bi", Transport::BuiltIn, false),
            route("usb", Transport::Usb, true),
        ];
        assert_eq!(pick(&routes, None, &[]).as_deref(), Some("usb"));
        let routes = [
            route("virt", Transport::Virtual, false),
            route("usb", Transport::Usb, false),
            route("bt", Transport::Bluetooth, true),
            route("bi", Transport::BuiltIn, false),
        ];
        assert_eq!(pick(&routes, None, &[]).as_deref(), Some("bi"));
    }

    #[test]
    fn fallback_order_is_builtin_usb_other_virtual() {
        let routes = [
            route("virt", Transport::Virtual, false),
            route("other", Transport::Other, false),
            route("usb1", Transport::Usb, false),
            route("usb2", Transport::Usb, false),
            route("bt", Transport::Bluetooth, true),
        ];
        assert_eq!(pick(&routes, None, &[]).as_deref(), Some("usb1"));
        assert_eq!(pick(&routes[..2], None, &[]).as_deref(), Some("other"));
        assert_eq!(pick(&routes[..1], None, &[]).as_deref(), Some("virt"));
    }

    #[test]
    fn only_bluetooth_or_nothing_yields_none() {
        assert_eq!(pick(&[], None, &[]), None);
        let routes = [route("bt", Transport::Bluetooth, true)];
        assert_eq!(pick(&routes, None, &[]), None);
        assert_eq!(pick(&routes, Some("bt"), &[]), None);
    }

    #[test]
    fn transport_classification() {
        use Transport::*;
        // Values observed on a real Windows 11 machine.
        assert_eq!(
            classify_transport(
                "USB",
                r"{1}.USB\VID_19F7&PID_0015&MI_00\7&2F1C022B&1&0000",
                "Desktop Microphone (RØDE NT-USB Mini)"
            ),
            Usb
        );
        assert_eq!(
            classify_transport(
                "BTHHFENUM",
                r"{1}.BTHHFENUM\BTHHFPAUDIO\9&195B4653&0&97",
                "Headset (AirPods Max Hands-Free)"
            ),
            Bluetooth
        );
        assert_eq!(
            classify_transport(
                "ROOT",
                r"{1}.ROOT\STEAMSTREAMINGMICROPHONE\0000",
                "Microphone (Steam Streaming Microphone)"
            ),
            Virtual
        );
        assert_eq!(
            classify_transport(
                "HDAUDIO",
                r"{1}.HDAUDIO\FUNC_01&VEN_10EC&DEV_0892",
                "Microphone (Realtek(R) Audio)"
            ),
            BuiltIn
        );
        // Other buses and fallbacks.
        assert_eq!(classify_transport("BTHLEDEVICE", "", "Headset"), Bluetooth);
        assert_eq!(
            classify_transport("", r"{1}.BTHENUM\{0000111E}", "Headset"),
            Bluetooth
        );
        assert_eq!(classify_transport("", r"{1}.USB\VID_046D", "Webcam"), Usb);
        assert_eq!(
            classify_transport("INTELAUDIO", "", "Microphone Array (Intel® Smart Sound)"),
            BuiltIn
        );
        assert_eq!(
            classify_transport("SWD", "", "CABLE Output (VB-Audio Virtual Cable)"),
            Virtual
        );
        assert_eq!(
            classify_transport("SWD", "", "Microphone (Something)"),
            Other
        );
        assert_eq!(classify_transport("", "", ""), Other);
    }

    #[test]
    fn endpoint_flow_parsing() {
        assert_eq!(
            capture_flow_from_id("{0.0.1.00000000}.{089c63bf-14b6-4210-8f54-44b06781861a}"),
            Some(true)
        );
        assert_eq!(
            capture_flow_from_id("{0.0.0.00000000}.{089c63bf-14b6-4210-8f54-44b06781861a}"),
            Some(false)
        );
        assert_eq!(capture_flow_from_id("SWD\\something"), None);
    }
}
