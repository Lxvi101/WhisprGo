//! Bounded UI Automation read of the text around the caret (Pro Mode context).

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use whisprgo_core::ContextSnapshot;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::VT_BSTR;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationElement, IUIAutomationTextPattern, IUIAutomationTextPattern2,
    IUIAutomationTextRange, IUIAutomationTreeWalker, IUIAutomationValuePattern,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
    UIA_CONTROLTYPE_ID, UIA_ControlTypePropertyId, UIA_IsPasswordPropertyId, UIA_NamePropertyId,
    UIA_ProcessIdPropertyId, UIA_TextPattern2Id, UIA_TextPatternId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows::core::Interface;

use crate::inject::InsertionTarget;
use crate::win;

/// Total time `capture_context` may take.
const BUDGET: Duration = Duration::from_millis(150);
/// Nearby-text walk bounds (the Mac reader visits at most 140 elements).
const NEARBY_NODE_LIMIT: usize = 140;
const NEARBY_DEPTH_LIMIT: usize = 8;
const NEARBY_FRAGMENT_LIMIT: usize = 320;
/// Ancestors of the focused element that seed the nearby-text walk.
const ANCESTOR_LIMIT: usize = 6;
/// How far up the focused element a web document (its URL) is searched.
const DOCUMENT_SEARCH_LIMIT: usize = 24;

const BROWSERS: [&str; 12] = [
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "arc.exe",
    "chromium.exe",
    "waterfox.exe",
    "librewolf.exe",
    "floorp.exe",
    "zen.exe",
];

/// Reads the focused element of `target` with UI Automation: text before and
/// after the caret and the selection (TextPattern / TextPattern2 / ValuePattern),
/// the window title, a browser address when exposed, and nearby static text
/// from the same window, each truncated to the `ContextSnapshot` limits.
///
/// Bounded in time (about 150 ms total); returns whatever was read, or `None`
/// if the target is gone. Blocking: call it off the UI thread. Runs UI
/// Automation on a dedicated MTA thread.
pub fn capture_context(target: &InsertionTarget) -> Option<ContextSnapshot> {
    capture_context_within(target, BUDGET)
}

/// [`capture_context`] with an explicit time budget.
pub fn capture_context_within(
    target: &InsertionTarget,
    budget: Duration,
) -> Option<ContextSnapshot> {
    let window = win::hwnd(target.window);
    if !unsafe { IsWindow(Some(window)) }.as_bool() {
        return None;
    }
    let deadline = Instant::now() + budget;
    let base = ContextSnapshot {
        application_name: target
            .app_name
            .clone()
            .or_else(|| target.executable.clone())
            .unwrap_or_default(),
        executable: target.executable.clone(),
        window_title: win::window_title(window),
        ..ContextSnapshot::default()
    };
    // UIPI blocks UI Automation into elevated apps just like input.
    if target.blocked_by_elevation {
        return Some(base);
    }

    let snapshot = Arc::new(Mutex::new(base));
    let (done_tx, done_rx) = mpsc::channel();
    let request = Request {
        target: target.clone(),
        deadline,
        snapshot: snapshot.clone(),
        done: done_tx,
    };
    if worker::submit(request) {
        // On timeout the worker keeps going in the background; whatever it
        // has written so far is returned.
        let _ = done_rx.recv_timeout(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(5),
        );
    }
    let snapshot = snapshot.lock().clone();
    Some(snapshot)
}

struct Request {
    target: InsertionTarget,
    deadline: Instant,
    snapshot: Arc<Mutex<ContextSnapshot>>,
    done: mpsc::Sender<()>,
}

mod worker {
    use super::*;

    struct Handle {
        requests: mpsc::Sender<Request>,
        busy: Arc<AtomicBool>,
    }

    static WORKER: Mutex<Option<Handle>> = Mutex::new(None);

    /// Hands `request` to the UI Automation thread. A worker still stuck on
    /// an earlier, unresponsive app is abandoned for a fresh one (it exits
    /// once that call returns).
    pub(super) fn submit(request: Request) -> bool {
        let mut worker = WORKER.lock();
        let mut request = request;
        if let Some(handle) = worker.as_ref()
            && !handle.busy.load(Ordering::Acquire)
        {
            match handle.requests.send(request) {
                Ok(()) => return true,
                Err(mpsc::SendError(returned)) => request = returned,
            }
        }
        let (requests, receiver) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(false));
        let thread_busy = busy.clone();
        let spawned = std::thread::Builder::new()
            .name("whisprgo-uia".into())
            .spawn(move || run(receiver, thread_busy));
        if let Err(error) = spawned {
            log::warn!("could not start the UI Automation thread: {error}");
            return false;
        }
        let _ = requests.send(request);
        *worker = Some(Handle { requests, busy });
        true
    }

    fn run(requests: mpsc::Receiver<Request>, busy: Arc<AtomicBool>) {
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let reader = match com.ok().and_then(|()| Reader::new()) {
            Ok(reader) => Some(reader),
            Err(error) => {
                log::warn!("UI Automation is unavailable: {error}");
                None
            }
        };
        for request in requests {
            if let Some(reader) = &reader
                && Instant::now() < request.deadline
            {
                busy.store(true, Ordering::Release);
                if catch_unwind(AssertUnwindSafe(|| reader.read(&request))).is_err() {
                    log::error!("reading UI Automation context panicked");
                }
                busy.store(false, Ordering::Release);
            }
            let _ = request.done.send(());
        }
        // COM stays initialized until the thread exits; the reader's
        // interfaces are released first by going out of scope.
        drop(reader);
    }
}

struct Reader {
    automation: IUIAutomation,
    automation2: Option<IUIAutomation2>,
    walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
}

fn expired(deadline: Instant) -> bool {
    Instant::now() >= deadline
}

impl Reader {
    fn new() -> windows::core::Result<Self> {
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }.or_else(
                |_| unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) },
            )?;
        let automation2 = automation.cast::<IUIAutomation2>().ok();
        let walker = unsafe { automation.ControlViewWalker()? };
        let cache = unsafe { automation.CreateCacheRequest()? };
        for property in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_IsPasswordPropertyId,
            UIA_ProcessIdPropertyId,
        ] {
            unsafe { cache.AddProperty(property)? };
        }
        Ok(Self {
            automation,
            automation2,
            walker,
            cache,
        })
    }

    fn read(&self, request: &Request) {
        let deadline = request.deadline;
        let target = &request.target;
        // Calls into an unresponsive app fail instead of blocking past the budget.
        if let Some(automation2) = &self.automation2 {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis();
            let remaining = u32::try_from(remaining).unwrap_or(u32::MAX).max(20);
            unsafe {
                let _ = automation2.SetConnectionTimeout(remaining);
                let _ = automation2.SetTransactionTimeout(remaining);
            }
        }

        let browser = target.executable.as_deref().is_some_and(|exe| {
            BROWSERS
                .iter()
                .any(|browser| exe.eq_ignore_ascii_case(browser))
        });
        let focused = self.focused_element(target);
        let mut excluded: Vec<String> = request
            .snapshot
            .lock()
            .window_title
            .iter()
            .cloned()
            .collect();
        let mut url = None;

        if let Some(element) = &focused {
            let control_type = cached_control_type(element);
            let password = unsafe { element.CachedIsPassword() }.is_ok_and(|value| value.as_bool());
            request.snapshot.lock().focused_role =
                control_type.and_then(control_type_name).map(str::to_string);
            if password {
                // Never read a password field or anything around it.
                return;
            }
            if !expired(deadline) {
                let (before, selected, after) = self.text_around_caret(element);
                let mut snapshot = request.snapshot.lock();
                snapshot.text_before_cursor = before;
                snapshot.selected_text = selected;
                snapshot.text_after_cursor = after;
                excluded.extend(
                    [
                        &snapshot.text_before_cursor,
                        &snapshot.selected_text,
                        &snapshot.text_after_cursor,
                    ]
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .map(|text| text.trim().to_string()),
                );
            }
            if let Some(control_type) = control_type {
                url = self.url_candidate(element, control_type, browser);
            }
        }
        if expired(deadline) {
            return;
        }

        // Ancestors seed the nearby walk; the nearest web document gives the URL.
        let mut ancestors = Vec::new();
        if let Some(element) = &focused {
            let mut current = element.clone();
            for depth in 0..DOCUMENT_SEARCH_LIMIT {
                if expired(deadline) || (depth >= ANCESTOR_LIMIT && url.is_some()) {
                    break;
                }
                let Ok(parent) = (unsafe {
                    self.walker
                        .GetParentElementBuildCache(&current, &self.cache)
                }) else {
                    break;
                };
                if unsafe { parent.CachedProcessId() }.ok() != Some(target.process_id as i32) {
                    break;
                }
                if url.is_none()
                    && let Some(control_type) = cached_control_type(&parent)
                {
                    url = self.url_candidate(&parent, control_type, browser);
                }
                if depth < ANCESTOR_LIMIT {
                    ancestors.push(parent.clone());
                }
                current = parent;
            }
        }
        if url.is_some() {
            request.snapshot.lock().document_url = url.clone();
        }
        if expired(deadline) {
            return;
        }

        let mut roots = ancestors;
        if let Ok(window) = unsafe {
            self.automation
                .ElementFromHandleBuildCache(win::hwnd(target.window), &self.cache)
        } {
            roots.push(window);
        }
        let mut found_url = None;
        let nearby = self.collect_nearby(
            roots,
            focused.as_ref(),
            excluded,
            deadline,
            browser,
            if url.is_none() {
                Some(&mut found_url)
            } else {
                None
            },
        );
        let mut snapshot = request.snapshot.lock();
        snapshot.nearby_text = nearby;
        if snapshot.document_url.is_none() {
            snapshot.document_url = found_url;
        }
    }

    /// The system focus when it is inside the target; otherwise the target's
    /// focused child window.
    fn focused_element(&self, target: &InsertionTarget) -> Option<IUIAutomationElement> {
        let pid = target.process_id as i32;
        if let Ok(element) = unsafe { self.automation.GetFocusedElementBuildCache(&self.cache) }
            && unsafe { element.CachedProcessId() }.ok() == Some(pid)
        {
            return Some(element);
        }
        let focus = target.focus?;
        let element = unsafe {
            self.automation
                .ElementFromHandleBuildCache(win::hwnd(focus), &self.cache)
        }
        .ok()?;
        (unsafe { element.CachedProcessId() }.ok() == Some(pid)).then_some(element)
    }

    fn text_around_caret(&self, element: &IUIAutomationElement) -> (String, String, String) {
        if let Ok(pattern) =
            unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
            && let Some(selection) = selection_range(element, &pattern)
        {
            let selected = text_of(&selection, ContextSnapshot::SELECTED_CHARACTER_LIMIT * 2);
            let before = collapsed(&selection, true)
                .and_then(|range| {
                    move_endpoint(
                        &range,
                        true,
                        -(ContextSnapshot::BEFORE_CHARACTER_LIMIT as i32),
                    )?;
                    Some(text_of(&range, usize::MAX))
                })
                .unwrap_or_default();
            let after = collapsed(&selection, false)
                .and_then(|range| {
                    move_endpoint(&range, false, ContextSnapshot::AFTER_CHARACTER_LIMIT as i32)?;
                    Some(text_of(&range, ContextSnapshot::AFTER_CHARACTER_LIMIT * 2))
                })
                .unwrap_or_default();
            return (
                bounded_suffix(&clean(&before), ContextSnapshot::BEFORE_CHARACTER_LIMIT),
                bounded_prefix(&clean(&selected), ContextSnapshot::SELECTED_CHARACTER_LIMIT),
                bounded_prefix(&clean(&after), ContextSnapshot::AFTER_CHARACTER_LIMIT),
            );
        }
        // Plain value without a caret position: treat it as text before the caret.
        if let Ok(pattern) =
            unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
            && let Ok(value) = unsafe { pattern.CurrentValue() }
        {
            let value = clean(&value.to_string());
            return (
                bounded_suffix(&value, ContextSnapshot::BEFORE_CHARACTER_LIMIT),
                String::new(),
                String::new(),
            );
        }
        (String::new(), String::new(), String::new())
    }

    fn url_candidate(
        &self,
        element: &IUIAutomationElement,
        control_type: UIA_CONTROLTYPE_ID,
        browser: bool,
    ) -> Option<String> {
        const DOCUMENT: i32 = 50030;
        const EDIT: i32 = 50004;
        match control_type.0 {
            DOCUMENT => value_of(element).filter(|value| is_url(value)),
            EDIT if browser => {
                value_of(element).filter(|value| is_url(value) || looks_like_address(value))
            }
            _ => None,
        }
    }

    /// Breadth-first walk from the focused element's ancestors and the window,
    /// collecting visible text that is not the focused text itself (port of
    /// the Mac `collectNearbyText`).
    fn collect_nearby(
        &self,
        roots: Vec<IUIAutomationElement>,
        focused: Option<&IUIAutomationElement>,
        excluded: Vec<String>,
        deadline: Instant,
        browser: bool,
        mut url: Option<&mut Option<String>>,
    ) -> String {
        let limit = ContextSnapshot::NEARBY_CHARACTER_LIMIT;
        let mut seen: HashSet<String> = excluded
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect();
        let mut visited: HashSet<Vec<i32>> = HashSet::new();
        if let Some(id) = focused.and_then(runtime_id) {
            visited.insert(id);
        }
        let mut queue: VecDeque<(IUIAutomationElement, usize)> =
            roots.into_iter().map(|root| (root, 0)).collect();
        let mut fragments: Vec<String> = Vec::new();
        let mut characters = 0usize;
        let mut processed = 0usize;

        while let Some((element, depth)) = queue.pop_front() {
            if processed >= NEARBY_NODE_LIMIT || characters >= limit || expired(deadline) {
                break;
            }
            if let Some(id) = runtime_id(&element)
                && !visited.insert(id)
            {
                continue;
            }
            processed += 1;

            let password = unsafe { element.CachedIsPassword() }.is_ok_and(|value| value.as_bool());
            let control_type = cached_control_type(&element);
            if !password && let Some(control_type) = control_type {
                if let Some(slot) = url.as_deref_mut()
                    && slot.is_none()
                {
                    *slot = self.url_candidate(&element, control_type, browser);
                }
                for candidate in self.nearby_candidates(&element, control_type) {
                    let normalized = clean(&candidate).trim().to_string();
                    if normalized.chars().count() <= 1
                        || is_url(&normalized)
                        || seen.contains(&normalized)
                    {
                        continue;
                    }
                    let remaining = limit.saturating_sub(characters);
                    if remaining == 0 {
                        break;
                    }
                    let fragment =
                        bounded_prefix(&normalized, NEARBY_FRAGMENT_LIMIT.min(remaining));
                    characters += fragment.chars().count() + 1;
                    fragments.push(fragment);
                    seen.insert(normalized);
                }
            }

            if depth < NEARBY_DEPTH_LIMIT && queue.len() < NEARBY_NODE_LIMIT {
                let mut child = unsafe {
                    self.walker
                        .GetFirstChildElementBuildCache(&element, &self.cache)
                }
                .ok();
                while let Some(current) = child {
                    if queue.len() >= NEARBY_NODE_LIMIT || expired(deadline) {
                        break;
                    }
                    child = unsafe {
                        self.walker
                            .GetNextSiblingElementBuildCache(&current, &self.cache)
                    }
                    .ok();
                    queue.push_back((current, depth + 1));
                }
            }
        }
        bounded_prefix(&fragments.join("\n"), limit)
    }

    fn nearby_candidates(
        &self,
        element: &IUIAutomationElement,
        control_type: UIA_CONTROLTYPE_ID,
    ) -> Vec<String> {
        let name = || {
            unsafe { element.CachedName() }
                .map(|name| name.to_string())
                .ok()
        };
        match control_type.0 {
            // Edit, Document: their value (unless it is the focused text) and name.
            50004 | 50030 => value_of(element).into_iter().chain(name()).collect(),
            // Text, Hyperlink, ListItem, TreeItem, Group, DataItem, Header,
            // HeaderItem, TabItem: labels and content the user can see.
            50020 | 50005 | 50007 | 50024 | 50026 | 50029 | 50034 | 50035 | 50019 => {
                name().into_iter().collect()
            }
            _ => Vec::new(),
        }
    }
}

fn cached_control_type(element: &IUIAutomationElement) -> Option<UIA_CONTROLTYPE_ID> {
    unsafe { element.CachedControlType() }.ok()
}

fn value_of(element: &IUIAutomationElement) -> Option<String> {
    let value = unsafe { element.GetCurrentPropertyValue(UIA_ValueValuePropertyId) }.ok()?;
    // SAFETY: the union member read matches the checked variant type.
    let value = unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt != VT_BSTR {
            return None;
        }
        inner.Anonymous.bstrVal.to_string()
    };
    (!value.trim().is_empty()).then_some(value)
}

fn selection_range(
    element: &IUIAutomationElement,
    pattern: &IUIAutomationTextPattern,
) -> Option<IUIAutomationTextRange> {
    if let Ok(selection) = unsafe { pattern.GetSelection() }
        && unsafe { selection.Length() }.unwrap_or(0) > 0
        && let Ok(range) = unsafe { selection.GetElement(0) }
    {
        return Some(range);
    }
    let pattern2 =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
            .ok()?;
    let mut active = windows::core::BOOL(0);
    unsafe { pattern2.GetCaretRange(&mut active) }.ok()
}

/// A copy of `range` collapsed to its start (`true`) or end.
fn collapsed(range: &IUIAutomationTextRange, to_start: bool) -> Option<IUIAutomationTextRange> {
    let copy = unsafe { range.Clone() }.ok()?;
    let result = if to_start {
        unsafe {
            copy.MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                &copy,
                TextPatternRangeEndpoint_Start,
            )
        }
    } else {
        unsafe {
            copy.MoveEndpointByRange(
                TextPatternRangeEndpoint_Start,
                &copy,
                TextPatternRangeEndpoint_End,
            )
        }
    };
    result.ok().map(|()| copy)
}

/// Moves the start (`true`) or end endpoint by `count` characters.
fn move_endpoint(range: &IUIAutomationTextRange, start: bool, count: i32) -> Option<()> {
    let endpoint = if start {
        TextPatternRangeEndpoint_Start
    } else {
        TextPatternRangeEndpoint_End
    };
    unsafe { range.MoveEndpointByUnit(endpoint, TextUnit_Character, count) }
        .ok()
        .map(|_| ())
}

fn text_of(range: &IUIAutomationTextRange, limit: usize) -> String {
    let limit = i32::try_from(limit).unwrap_or(-1);
    unsafe { range.GetText(limit) }
        .map(|text| text.to_string())
        .unwrap_or_default()
}

fn runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
    let array = unsafe { element.GetRuntimeId() }.ok()?;
    if array.is_null() {
        return None;
    }
    let ids = unsafe {
        (|| {
            let lower = SafeArrayGetLBound(array, 1).ok()?;
            let upper = SafeArrayGetUBound(array, 1).ok()?;
            let mut data: *mut c_void = std::ptr::null_mut();
            SafeArrayAccessData(array, &mut data).ok()?;
            let length = usize::try_from(upper - lower + 1).unwrap_or(0);
            let ids = if data.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(data as *const i32, length).to_vec()
            };
            let _ = SafeArrayUnaccessData(array);
            Some(ids)
        })()
    };
    unsafe {
        let _ = SafeArrayDestroy(array);
    }
    ids.filter(|ids| !ids.is_empty())
}

/// English name of a UI Automation control type (stable, not localized).
fn control_type_name(control_type: UIA_CONTROLTYPE_ID) -> Option<&'static str> {
    const NAMES: [&str; 41] = [
        "Button",
        "Calendar",
        "CheckBox",
        "ComboBox",
        "Edit",
        "Hyperlink",
        "Image",
        "ListItem",
        "List",
        "Menu",
        "MenuBar",
        "MenuItem",
        "ProgressBar",
        "RadioButton",
        "ScrollBar",
        "Slider",
        "Spinner",
        "StatusBar",
        "Tab",
        "TabItem",
        "Text",
        "ToolBar",
        "ToolTip",
        "Tree",
        "TreeItem",
        "Custom",
        "Group",
        "Thumb",
        "DataGrid",
        "DataItem",
        "Document",
        "SplitButton",
        "Window",
        "Pane",
        "Header",
        "HeaderItem",
        "Table",
        "TitleBar",
        "Separator",
        "SemanticZoom",
        "AppBar",
    ];
    usize::try_from(control_type.0 - 50000)
        .ok()
        .and_then(|index| NAMES.get(index).copied())
}

/// Normalizes line breaks (`\r\n`, `\r` → `\n`) and drops NULs.
fn clean(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "")
}

fn bounded_prefix(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((index, _)) => text[..index].to_string(),
        None => text.to_string(),
    }
}

fn bounded_suffix(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_string();
    }
    text.chars().skip(count - limit).collect()
}

fn is_url(text: &str) -> bool {
    let text = text.trim();
    [
        "http://",
        "https://",
        "file:///",
        "about:",
        "chrome://",
        "edge://",
        "chrome-extension://",
        "moz-extension://",
    ]
    .iter()
    .any(|scheme| text.len() > scheme.len() && text[..scheme.len()].eq_ignore_ascii_case(scheme))
}

/// A browser address bar shows "example.com/path" without the scheme.
fn looks_like_address(text: &str) -> bool {
    let text = text.trim();
    let host = text.split('/').next().unwrap_or_default();
    !text.is_empty()
        && text.len() < 4096
        && !text.chars().any(char::is_whitespace)
        && host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_and_cleanup() {
        assert_eq!(bounded_prefix("héllo", 2), "hé");
        assert_eq!(bounded_prefix("hi", 5), "hi");
        assert_eq!(bounded_suffix("héllo", 3), "llo");
        assert_eq!(bounded_suffix("😀ab", 2), "ab");
        assert_eq!(clean("a\r\nb\rc\0"), "a\nb\nc");
    }

    #[test]
    fn urls() {
        assert!(is_url("https://example.com/a"));
        assert!(is_url("FILE:///C:/x.txt"));
        assert!(!is_url("https://"));
        assert!(!is_url("hello world"));
        assert!(looks_like_address("github.com/Lxvi101/WhisprGo"));
        assert!(!looks_like_address("search for this"));
        assert!(!looks_like_address("notes"));
    }

    #[test]
    fn control_type_names() {
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(50004)), Some("Edit"));
        assert_eq!(
            control_type_name(UIA_CONTROLTYPE_ID(50030)),
            Some("Document")
        );
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(50040)), Some("AppBar"));
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(49999)), None);
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(50041)), None);
    }

    #[test]
    fn gone_window_has_no_context() {
        let target = InsertionTarget {
            window: 0x7FFF_0001,
            focus: None,
            process_id: 1,
            app_name: None,
            executable: None,
            blocked_by_elevation: false,
        };
        assert_eq!(capture_context(&target), None);
    }
}
