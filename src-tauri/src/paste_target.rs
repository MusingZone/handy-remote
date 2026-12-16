//! Protects a dictation's paste destination from a foreground-window change.
//!
//! Windows captures the top-level window at recording start and enriches it
//! with the focused UI Automation element on a bounded worker. Missing or
//! unstable UIA identity fails closed; a recreated UIA node is accepted only
//! when stable attributes and its bounding rectangle identify the same
//! control.

use std::time::Duration;

use tauri::AppHandle;

pub(crate) const CAPTURE_TIMEOUT: Duration = Duration::from_millis(75);
const INITIAL_CAPTURE_TIMEOUT: Duration = Duration::from_millis(250);
pub(crate) const PENDING_TTL: Duration = Duration::from_secs(10 * 60);
#[cfg(target_os = "windows")]
const FOCUS_RESTORE_TIMEOUT: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetMatch {
    Same,
    MovedWindow,
    MovedElement,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowIdentity {
    hwnd: isize,
    process_id: u32,
    executable: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ElementIdentity {
    runtime_id: Option<Vec<i32>>,
    control_type: Option<i32>,
    automation_id: Option<String>,
    bounds: Option<ElementRect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ElementRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

fn overlap_ratio(a: ElementRect, b: ElementRect) -> f64 {
    let left = a.left.max(b.left);
    let top = a.top.max(b.top);
    let right = a.right.min(b.right);
    let bottom = a.bottom.min(b.bottom);
    let intersection = (right - left).max(0) as i64 * (bottom - top).max(0) as i64;
    let a_area = (a.right - a.left).max(0) as i64 * (a.bottom - a.top).max(0) as i64;
    let b_area = (b.right - b.left).max(0) as i64 * (b.bottom - b.top).max(0) as i64;
    let union = a_area + b_area - intersection;
    if union <= 0 {
        0.0
    } else {
        intersection as f64 / union as f64
    }
}

fn fingerprint_usable(identity: &ElementIdentity) -> bool {
    identity.control_type.is_some() && identity.automation_id.is_some() && identity.bounds.is_some()
}

fn fingerprint_matches(expected: &ElementIdentity, current: &ElementIdentity) -> bool {
    let control_type_matches =
        expected.control_type.is_some() && expected.control_type == current.control_type;
    let automation_id_matches = match (&expected.automation_id, &current.automation_id) {
        (Some(expected), Some(current)) => !expected.trim().is_empty() && expected == current,
        _ => false,
    };
    let geometry_matches = expected
        .bounds
        .zip(current.bounds)
        .is_some_and(|(a, b)| overlap_ratio(a, b) >= 0.65);

    control_type_matches
        && geometry_matches
        && (automation_id_matches || {
            // Chromium/Electron often exposes an empty automation id and recreates
            // the UIA node. A stable control type plus substantially overlapping
            // bounds is enough, while a different editor pane will normally have a
            // disjoint rectangle.
            expected.automation_id.as_deref().is_some_and(str::is_empty)
                && current.automation_id.as_deref().is_some_and(str::is_empty)
        })
}

fn inserted_text_confirmed(before: &str, after: &str, inserted: &str) -> bool {
    if inserted.is_empty() || after == before {
        return false;
    }
    let before_occurrences = before.match_indices(inserted).count();
    let after_occurrences = after.match_indices(inserted).count();
    after_occurrences > before_occurrences
}

fn active_target_valid(
    active_session: Option<u64>,
    expected_session: u64,
    has_element_identity: bool,
) -> bool {
    recording_session_matches(active_session, expected_session) && has_element_identity
}

fn recording_session_matches(active_session: Option<u64>, expected_session: u64) -> bool {
    active_session == Some(expected_session)
}

fn restore_reuses_unambiguous_element(same_window: bool, current_match: TargetMatch) -> bool {
    !same_window || current_match != TargetMatch::Same
}

fn compare(
    expected_window: &WindowIdentity,
    expected_element: Option<&ElementIdentity>,
    current_window: &WindowIdentity,
    current_element: Option<&ElementIdentity>,
) -> TargetMatch {
    let same_executable = expected_window.executable.is_empty()
        || current_window.executable.is_empty()
        || expected_window
            .executable
            .eq_ignore_ascii_case(&current_window.executable);
    if expected_window.hwnd != current_window.hwnd
        || expected_window.process_id != current_window.process_id
        || !same_executable
    {
        return TargetMatch::MovedWindow;
    }
    let (Some(expected), Some(current)) = (expected_element, current_element) else {
        return TargetMatch::MovedElement;
    };
    if expected
        .runtime_id
        .as_ref()
        .zip(current.runtime_id.as_ref())
        .is_some_and(|(a, b)| a == b)
    {
        return TargetMatch::Same;
    }
    if fingerprint_usable(expected)
        && fingerprint_usable(current)
        && fingerprint_matches(expected, current)
    {
        TargetMatch::Same
    } else {
        TargetMatch::MovedElement
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingStatus {
    Missing,
    Available,
    Expired,
}

#[cfg(test)]
fn pending_status(pending_id: Option<u64>, id: u64, expired: bool) -> PendingStatus {
    if pending_id != Some(id) {
        PendingStatus::Missing
    } else if expired {
        PendingStatus::Expired
    } else {
        PendingStatus::Available
    }
}

#[cfg(any(target_os = "windows", test))]
fn expiry_belongs_to_session(
    pending_id: u64,
    pending_session: u64,
    active_session: Option<u64>,
    expiring_id: u64,
    expiring_session: u64,
) -> bool {
    pending_id == expiring_id
        && pending_session == expiring_session
        && active_session == Some(expiring_session)
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use crate::clipboard::PasteOutcome;
    use crate::notices::{Notice, NoticeCode, NoticeSource};
    use std::any::Any;
    use std::ffi::c_void;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::time::Instant;
    use windows::Win32::Foundation::{CloseHandle, HWND};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED, SAFEARRAY,
    };
    use windows::Win32::System::Ole::{
        SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
        SafeArrayUnaccessData,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
        IUIAutomationTreeWalker, IUIAutomationValuePattern, SetWinEventHook, UIA_TextPatternId,
        UIA_ValuePatternId, HWINEVENTHOOK,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SetForegroundWindow, ShowWindow,
        EVENT_OBJECT_FOCUS, SW_RESTORE, WINEVENT_OUTOFCONTEXT,
    };

    struct Target {
        window: WindowIdentity,
        element: Mutex<Option<ElementIdentity>>,
        focus_generation: AtomicU64,
    }

    impl Target {
        fn new(window: WindowIdentity, focus_generation: u64) -> Self {
            Self {
                window,
                element: Mutex::new(None),
                focus_generation: AtomicU64::new(focus_generation),
            }
        }

        fn element(&self) -> Option<ElementIdentity> {
            self.element
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn set_element(&self, element: ElementIdentity) {
            *self
                .element
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(element);
        }

        fn focus_generation(&self) -> u64 {
            self.focus_generation.load(Ordering::Acquire)
        }

        fn refresh_focus_generation(&self) {
            self.focus_generation
                .store(FOCUS_GENERATION.load(Ordering::Acquire), Ordering::Release);
        }
    }

    struct ActiveTarget {
        session: u64,
        target: Arc<Target>,
        clipboard_at_start: Option<crate::clipboard::ClipboardGuardToken>,
    }

    struct PendingPaste {
        id: u64,
        session: u64,
        target: Arc<Target>,
        clipboard_text: String,
        clipboard_token: Option<crate::clipboard::ClipboardGuardToken>,
        remaining: String,
        expires_at: Instant,
        restore_safe: bool,
    }

    #[derive(Default)]
    struct TargetState {
        active: Option<ActiveTarget>,
        pending: Option<PendingPaste>,
    }

    static STATE: Mutex<TargetState> = Mutex::new(TargetState {
        active: None,
        pending: None,
    });
    static NEXT_PENDING_ID: AtomicU64 = AtomicU64::new(1);
    static FOCUS_GENERATION: AtomicU64 = AtomicU64::new(0);
    static FOCUS_HOOK_INIT: std::sync::Once = std::sync::Once::new();
    static FOCUS_HOOK_RAW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

    unsafe extern "system" fn focus_changed(
        _hook: HWINEVENTHOOK,
        _event: u32,
        _window: HWND,
        _object: i32,
        _child: i32,
        _thread: u32,
        _time: u32,
    ) {
        FOCUS_GENERATION.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn init_focus_monitor() {
        FOCUS_HOOK_INIT.call_once(|| unsafe {
            let hook = SetWinEventHook(
                EVENT_OBJECT_FOCUS,
                EVENT_OBJECT_FOCUS,
                None,
                Some(focus_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            FOCUS_HOOK_RAW.store(hook.0 as isize, Ordering::Release);
        });
    }

    struct ComGuard(bool);

    impl ComGuard {
        unsafe fn new() -> Self {
            Self(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok())
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    fn lock_state() -> std::sync::MutexGuard<'static, TargetState> {
        STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn hwnd(isize: isize) -> HWND {
        HWND(isize as *mut c_void)
    }

    unsafe fn runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
        let array = element.GetRuntimeId().ok()?;
        if array.is_null() {
            return None;
        }
        let value = safe_array_i32(array);
        let _ = SafeArrayDestroy(array);
        value
    }

    unsafe fn safe_array_i32(array: *mut SAFEARRAY) -> Option<Vec<i32>> {
        let lower = SafeArrayGetLBound(array, 1).ok()?;
        let upper = SafeArrayGetUBound(array, 1).ok()?;
        let length = upper.checked_sub(lower)?.checked_add(1)?;
        if length <= 0 {
            return None;
        }
        let mut data = std::ptr::null_mut();
        SafeArrayAccessData(array, &mut data).ok()?;
        let values = std::slice::from_raw_parts(data.cast::<i32>(), length as usize).to_vec();
        let _ = SafeArrayUnaccessData(array);
        Some(values)
    }

    unsafe fn element_identity(
        element: &IUIAutomationElement,
        process_id: u32,
    ) -> Option<ElementIdentity> {
        if element.CurrentProcessId().ok()? as u32 != process_id {
            return None;
        }
        let bounds = element
            .CurrentBoundingRectangle()
            .ok()
            .map(|rect| ElementRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            });
        Some(ElementIdentity {
            runtime_id: runtime_id(element),
            control_type: element.CurrentControlType().ok().map(|id| id.0),
            automation_id: element
                .CurrentAutomationId()
                .ok()
                .map(|value| value.to_string()),
            bounds,
        })
    }

    unsafe fn process_executable(process_id: u32) -> String {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) else {
            return String::new();
        };
        let mut buffer = [0u16; 32 * 1024];
        let mut length = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            ::windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
        .ok()
        .map(|()| String::from_utf16_lossy(&buffer[..length as usize]));
        let _ = CloseHandle(process);
        result.unwrap_or_default()
    }

    unsafe fn capture_window_now() -> Option<WindowIdentity> {
        let window = GetForegroundWindow();
        if window.is_invalid() {
            return None;
        }
        let mut process_id = 0;
        if GetWindowThreadProcessId(window, Some(&mut process_id)) == 0 {
            return None;
        }
        Some(WindowIdentity {
            hwnd: window.0 as isize,
            process_id,
            executable: process_executable(process_id),
        })
    }

    unsafe fn capture_element_now(window: &WindowIdentity) -> Option<ElementIdentity> {
        if capture_window_now()?.hwnd != window.hwnd {
            return None;
        }
        let _com = ComGuard::new();
        let focused = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .ok()
            .and_then(|uia: IUIAutomation| uia.GetFocusedElement().ok());
        focused
            .as_ref()
            .and_then(|element| element_identity(element, window.process_id))
    }

    unsafe fn element_text(element: &IUIAutomationElement) -> Option<String> {
        if let Ok(value) =
            element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        {
            return value.CurrentValue().ok().map(|value| value.to_string());
        }
        let text = element
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .ok()?;
        text.DocumentRange()
            .and_then(|range| range.GetText(64 * 1024))
            .ok()
            .map(|value| value.to_string())
    }

    struct ConfirmationSnapshot {
        element: ElementIdentity,
        text: String,
    }

    unsafe fn capture_confirmation_now(target: &Target) -> Option<ConfirmationSnapshot> {
        let window = capture_window_now()?;
        if window != target.window {
            return None;
        }
        let expected = target.element()?;
        let _com = ComGuard::new();
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
        let focused = uia.GetFocusedElement().ok()?;
        let element = element_identity(&focused, window.process_id)?;
        if compare(&target.window, Some(&expected), &window, Some(&element)) != TargetMatch::Same {
            return None;
        }
        Some(ConfirmationSnapshot {
            element,
            text: element_text(&focused)?,
        })
    }

    fn capture_confirmation_bounded(target: Arc<Target>) -> Option<ConfirmationSnapshot> {
        bounded_call("paste-confirmation", CAPTURE_TIMEOUT, move || unsafe {
            capture_confirmation_now(&target)
        })
        .flatten()
    }

    pub(crate) fn prepare_confirmation(
        session: u64,
        inserted: &str,
    ) -> Option<crate::clipboard::PasteConfirmation> {
        let target = active_target(session)?;
        let before = capture_confirmation_bounded(Arc::clone(&target))?;
        if inserted.is_empty() {
            return None;
        }
        let inserted = inserted.to_string();
        Some(Arc::new(move || {
            let active = {
                let state = lock_state();
                state.active.as_ref().is_some_and(|active| {
                    active.session == session && Arc::ptr_eq(&active.target, &target)
                })
            };
            if !active {
                return false;
            }
            let Some(after) = capture_confirmation_bounded(Arc::clone(&target)) else {
                return false;
            };
            let same_element = compare(
                &target.window,
                Some(&before.element),
                &target.window,
                Some(&after.element),
            ) == TargetMatch::Same;
            let text_confirmed = inserted_text_confirmed(&before.text, &after.text, &inserted);
            same_element && text_confirmed
        }))
    }

    type UiaResult = Box<dyn Any + Send>;

    struct UiaJob {
        operation: Box<dyn FnOnce() -> UiaResult + Send>,
        result: mpsc::SyncSender<Option<UiaResult>>,
    }

    pub(super) struct UiaWorker {
        jobs: mpsc::SyncSender<UiaJob>,
        busy: Arc<AtomicBool>,
        healthy: AtomicBool,
    }

    impl UiaWorker {
        pub(super) fn start() -> Self {
            let (jobs, incoming) = mpsc::sync_channel::<UiaJob>(1);
            let busy = Arc::new(AtomicBool::new(false));
            let worker_busy = Arc::clone(&busy);
            let healthy = AtomicBool::new(true);
            if std::thread::Builder::new()
                .name("paste-target-uia".into())
                .spawn(move || {
                    while let Ok(job) = incoming.recv() {
                        let output = catch_unwind(AssertUnwindSafe(|| (job.operation)())).ok();
                        worker_busy.store(false, Ordering::Release);
                        let _ = job.result.send(output);
                    }
                })
                .is_err()
            {
                healthy.store(false, Ordering::Release);
            }
            Self {
                jobs,
                busy,
                healthy,
            }
        }

        pub(super) fn run<T: Send + 'static>(
            &self,
            name: &str,
            timeout: Duration,
            operation: impl FnOnce() -> T + Send + 'static,
        ) -> Option<T> {
            if !self.healthy.load(Ordering::Acquire) {
                return None;
            }
            if self
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                log::warn!("Skipping {name}: UIA worker is already occupied");
                return None;
            }
            let (result, incoming) = mpsc::sync_channel(1);
            let job = UiaJob {
                operation: Box::new(move || Box::new(operation()) as UiaResult),
                result,
            };
            if self.jobs.try_send(job).is_err() {
                self.busy.store(false, Ordering::Release);
                log::warn!("Skipping {name}: UIA worker queue is unavailable");
                return None;
            }
            match incoming.recv_timeout(timeout) {
                Ok(Some(value)) => value.downcast::<T>().ok().map(|value| *value),
                Ok(None) => {
                    self.healthy.store(false, Ordering::Release);
                    log::warn!("Disabling UIA after {name} panicked");
                    None
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self
                        .healthy
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        log::warn!(
                            "Disabling further UIA requests after {name} exceeded {:?}",
                            timeout
                        );
                    }
                    None
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.healthy.store(false, Ordering::Release);
                    log::warn!("Disabling UIA after {name} worker disconnected");
                    None
                }
            }
        }
    }

    static UIA_WORKER: OnceLock<UiaWorker> = OnceLock::new();

    pub(super) fn bounded_call<T: Send + 'static>(
        name: &str,
        timeout: Duration,
        operation: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        UIA_WORKER
            .get_or_init(UiaWorker::start)
            .run(name, timeout, operation)
    }

    fn enrich_target_element(target: Arc<Target>, session: u64, focus_generation: u64) {
        let _ = std::thread::Builder::new()
            .name("paste-target-uia".into())
            .spawn(move || {
                let Some(element) =
                    bounded_call("initial-paste-target", INITIAL_CAPTURE_TIMEOUT, {
                        let target = Arc::clone(&target);
                        move || unsafe { capture_element_now(&target.window) }
                    })
                    .flatten()
                else {
                    return;
                };
                let still_same_window =
                    unsafe { capture_window_now() }.is_some_and(|now| now == target.window);
                if !initial_focus_stable(
                    focus_generation,
                    FOCUS_GENERATION.load(Ordering::Acquire),
                    still_same_window,
                ) {
                    return;
                }
                let state = lock_state();
                let owned = state.active.as_ref().is_some_and(|active| {
                    active.session == session && Arc::ptr_eq(&active.target, &target)
                });
                if owned {
                    target.set_element(element);
                }
            });
    }

    pub(super) fn initial_focus_stable(
        before_epoch: u64,
        after_epoch: u64,
        same_window: bool,
    ) -> bool {
        before_epoch == after_epoch && same_window
    }

    fn target_matches_now(target: &Target) -> bool {
        if target.focus_generation() != FOCUS_GENERATION.load(Ordering::Acquire) {
            return false;
        }
        let Some(expected_element) = target.element() else {
            return false;
        };
        let Some(window) = (unsafe { capture_window_now() }) else {
            return false;
        };
        if window != target.window {
            return false;
        }
        let Some(current_element) = bounded_call("paste-target-guard", CAPTURE_TIMEOUT, {
            let window = window.clone();
            move || unsafe { capture_element_now(&window) }
        })
        .flatten() else {
            return false;
        };
        compare(
            &target.window,
            Some(&expected_element),
            &window,
            Some(&current_element),
        ) == TargetMatch::Same
    }

    fn restoration_is_provable(target: &Target) -> bool {
        let Some(window) = (unsafe { capture_window_now() }) else {
            // A closed original window will fail safely at click time; keep the
            // button so the user gets the explicit unavailable notice.
            return true;
        };
        if window != target.window {
            return true;
        }
        let Some(expected) = target.element() else {
            return false;
        };
        let Some(current) = bounded_call("paste-target-restore-check", CAPTURE_TIMEOUT, {
            let window = window.clone();
            move || unsafe { capture_element_now(&window) }
        })
        .flatten() else {
            return false;
        };
        // If focus changed but the same reusable UIA node is still reported,
        // Handy cannot prove which tab/document owns it (common in Notepad and
        // some Electron shells). Keep the text, but do not allow blind restore.
        let same_window_match = compare(&target.window, Some(&expected), &window, Some(&current));
        restore_reuses_unambiguous_element(true, same_window_match)
    }

    unsafe fn find_target_element(
        uia: &IUIAutomation,
        target: &Target,
    ) -> Option<IUIAutomationElement> {
        let expected = target.element()?;
        let root = uia.ElementFromHandle(hwnd(target.window.hwnd)).ok()?;
        let walker: IUIAutomationTreeWalker = uia.RawViewWalker().ok()?;
        let mut stack = vec![root];
        let mut visited = 0;
        while let Some(element) = stack.pop() {
            visited += 1;
            if visited > 2048 {
                break;
            }
            if let Some(current) = element_identity(&element, target.window.process_id) {
                if compare(
                    &target.window,
                    Some(&expected),
                    &target.window,
                    Some(&current),
                ) == TargetMatch::Same
                {
                    return Some(element);
                }
            }
            if let Ok(sibling) = walker.GetNextSiblingElement(&element) {
                stack.push(sibling);
            }
            if let Ok(child) = walker.GetFirstChildElement(&element) {
                stack.push(child);
            }
        }
        None
    }

    pub(crate) fn begin_session(_app: &AppHandle, session: u64) {
        let focus_generation = FOCUS_GENERATION.load(Ordering::Acquire);
        let window = unsafe { capture_window_now() };
        let target = window
            .as_ref()
            .map(|window| Arc::new(Target::new(window.clone(), focus_generation)));
        let mut state = lock_state();
        let had_pending = state.pending.take().is_some();
        state.active = target.as_ref().map(|target| ActiveTarget {
            session,
            target: Arc::clone(target),
            // Publish the new session before any clipboard snapshot can block.
            // An older result must see the replacement and fail closed.
            clipboard_at_start: None,
        });
        if had_pending {
            crate::overlay::hide_recording_overlay(_app);
        }
        drop(state);

        if let Some(token) = target
            .as_ref()
            .and_then(|_| crate::clipboard::capture_guard_token(_app))
        {
            let mut state = lock_state();
            if let Some(active) = state.active.as_mut().filter(|active| {
                active.session == session
                    && target
                        .as_ref()
                        .is_some_and(|target| Arc::ptr_eq(&active.target, target))
            }) {
                active.clipboard_at_start = Some(token);
            }
        }

        if let Some(target) = target {
            enrich_target_element(target, session, focus_generation);
        }
    }

    pub(crate) fn current_session_matches(session: u64) -> bool {
        let target = {
            let state = lock_state();
            let Some(active) = state.active.as_ref() else {
                return false;
            };
            if !active_target_valid(
                Some(active.session),
                session,
                active.target.element().is_some(),
            ) {
                return false;
            }
            Arc::clone(&active.target)
        };
        target_matches_now(&target)
    }

    pub(crate) fn guard_for_session(session: u64) -> crate::clipboard::PasteGuard {
        crate::clipboard::PasteGuard::new(
            move || current_session_matches(session),
            move |text| prepare_confirmation(session, text),
        )
        .with_session_gate(move |operation| {
            let state = lock_state();
            operation(recording_session_matches(
                state.active.as_ref().map(|active| active.session),
                session,
            ));
        })
    }

    pub(crate) fn guard_for_deferred(
        session: u64,
        token: Option<&crate::clipboard::ClipboardGuardToken>,
    ) -> crate::clipboard::PasteGuard {
        let guard = guard_for_session(session);
        match token {
            #[cfg(target_os = "windows")]
            Some(token) => guard.with_clipboard_sequence(token.sequence()),
            #[cfg(not(target_os = "windows"))]
            Some(_) => guard,
            None => guard,
        }
    }

    fn active_target(session: u64) -> Option<Arc<Target>> {
        lock_state()
            .active
            .as_ref()
            .filter(|active| active.session == session)
            .map(|active| Arc::clone(&active.target))
    }

    fn retain_session_transcript(
        app: &AppHandle,
        session: u64,
        text: &str,
    ) -> Result<bool, String> {
        let paste = crate::clipboard::lock_paste();
        let state = lock_state();
        let Some(active) = state.active.as_ref() else {
            log::info!(
                "Not rewriting the clipboard for session {session}; the session was replaced"
            );
            return Ok(false);
        };
        if !recording_session_matches(Some(active.session), session) {
            log::info!(
                "Not rewriting the clipboard for session {session}; the session was replaced"
            );
            return Ok(false);
        }
        let Some(expected) = active.clipboard_at_start.as_ref() else {
            log::info!(
                "Not rewriting the clipboard for session {session}; no original clipboard token is available"
            );
            return Ok(false);
        };
        crate::clipboard::keep_on_clipboard_marked_if_unchanged_locked(app, text, expected, &paste)
            .map(|token| token.is_some())
    }

    fn publish_session_transcript(
        app: &AppHandle,
        session: u64,
        target: &Arc<Target>,
        text: &str,
    ) -> Result<Option<crate::clipboard::ClipboardGuardToken>, String> {
        let paste = crate::clipboard::lock_paste();
        let state = lock_state();
        let Some(active) = state
            .active
            .as_ref()
            .filter(|active| active.session == session && Arc::ptr_eq(&active.target, target))
        else {
            return Ok(None);
        };
        let Some(expected) = active.clipboard_at_start.as_ref() else {
            return Ok(None);
        };
        crate::clipboard::keep_on_clipboard_marked_if_unchanged_locked(app, text, expected, &paste)
    }

    pub(crate) fn retain_transcript(
        app: &AppHandle,
        session: u64,
        text: &str,
    ) -> Result<bool, String> {
        retain_session_transcript(app, session, text)
    }

    pub(crate) fn defer(
        app: &AppHandle,
        session: u64,
        clipboard_text: String,
        remaining: String,
    ) -> Result<(), String> {
        defer_with_ttl(app, session, clipboard_text, remaining, PENDING_TTL)
    }

    fn defer_with_ttl(
        app: &AppHandle,
        session: u64,
        clipboard_text: String,
        remaining: String,
        ttl: Duration,
    ) -> Result<(), String> {
        if remaining.is_empty() {
            return Ok(());
        }
        let Some(target) = active_target(session) else {
            retain_session_transcript(app, session, &clipboard_text)?;
            show_clipboard_notice(app, session);
            return Ok(());
        };
        if target.element().is_none() {
            retain_session_transcript(app, session, &clipboard_text)?;
            show_clipboard_notice(app, session);
            return Ok(());
        }
        let clipboard_token = publish_session_transcript(app, session, &target, &clipboard_text)?;
        let restore_safe = restoration_is_provable(&target);

        let id = NEXT_PENDING_ID.fetch_add(1, Ordering::Relaxed);
        {
            let mut state = lock_state();
            if state.active.as_ref().is_none_or(|active| {
                active.session != session || !Arc::ptr_eq(&active.target, &target)
            }) {
                drop(state);
                show_clipboard_notice(app, session);
                return Ok(());
            }
            state.pending = Some(PendingPaste {
                id,
                session,
                target,
                clipboard_text,
                clipboard_token,
                remaining,
                expires_at: Instant::now() + ttl,
                restore_safe,
            });
            crate::overlay::show_deferred_overlay(app);
        }

        let app = app.clone();
        std::thread::Builder::new()
            .name("paste-target-expiry".into())
            .spawn(move || {
                std::thread::sleep(ttl);
                let expired = {
                    let mut state = lock_state();
                    let active_session = state.active.as_ref().map(|active| active.session);
                    let current = state.pending.as_ref();
                    let expired = current.is_some_and(|pending| {
                        expiry_belongs_to_session(
                            pending.id,
                            pending.session,
                            active_session,
                            id,
                            session,
                        )
                    });
                    if expired {
                        state.pending = None;
                    }
                    // Hold the state lock through the hide event so a new
                    // recording cannot replace the active session between
                    // validation and UI cancellation.
                    if expired {
                        crate::overlay::hide_recording_overlay(&app);
                    }
                    expired
                };
                if !expired {
                    log::debug!("Ignoring stale deferred-paste expiry for session {session}");
                }
            })
            .map(|_| ())
            .map_err(|error| format!("Failed to schedule deferred paste expiry: {error}"))
    }

    fn pending_available(pending: &PendingPaste, now: Instant) -> bool {
        pending.expires_at > now
    }

    pub(crate) fn dismiss_pending(app: &AppHandle) {
        let mut state = lock_state();
        if state.pending.take().is_some() {
            // Keep new recording state from being installed and shown between
            // removing this button and hiding its overlay.
            crate::overlay::hide_recording_overlay(app);
        }
    }

    fn request_foreground(target: &Target) -> bool {
        let window = hwnd(target.window.hwnd);
        unsafe {
            if !IsWindow(Some(window)).as_bool() {
                return false;
            }
            let _ = ShowWindow(window, SW_RESTORE);
            SetForegroundWindow(window).as_bool() || GetForegroundWindow() == window
        }
    }

    fn restore_and_verify(target: &Target, foreground_requested: bool) -> bool {
        let window = hwnd(target.window.hwnd);
        unsafe {
            if !IsWindow(Some(window)).as_bool() {
                return false;
            }
            if !foreground_requested {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            std::thread::sleep(Duration::from_millis(50));
            let search = Target::new(target.window.clone(), target.focus_generation());
            if let Some(identity) = target.element() {
                search.set_element(identity);
            } else {
                return false;
            }
            let focused = bounded_call("paste-target-focus", FOCUS_RESTORE_TIMEOUT, move || {
                let _com = ComGuard::new();
                let uia: windows::core::Result<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER);
                let Ok(uia) = uia else {
                    return false;
                };
                find_target_element(&uia, &search).is_some_and(|element| element.SetFocus().is_ok())
            })
            .unwrap_or(false);
            if !focused {
                return false;
            }
            std::thread::sleep(Duration::from_millis(80));
            if GetForegroundWindow() != window {
                log::warn!(
                    "Deferred paste could not verify foreground ownership for HWND {:?}",
                    target.window.hwnd
                );
                return false;
            }
            target.refresh_focus_generation();
        }
        target_matches_now(target)
    }

    fn show_clipboard_notice(app: &AppHandle, session: u64) {
        let notice = Notice::new(NoticeCode::PasteTargetUnavailable, NoticeSource::Dictation);
        let owns_ui = lock_state()
            .active
            .as_ref()
            .is_some_and(|active| active.session == session);
        if owns_ui {
            crate::notices::raise(app, notice);
        } else {
            crate::notices::raise_without_overlay(app, notice);
        }
    }

    fn retain_pending_clipboard(pending: &PendingPaste, app: &AppHandle) {
        let Some(token) = pending.clipboard_token.as_ref() else {
            log::info!(
                "Deferred paste left the clipboard unchanged for session {}",
                pending.session
            );
            return;
        };
        let paste = crate::clipboard::lock_paste();
        let state = lock_state();
        let active_matches = state.active.as_ref().is_some_and(|active| {
            active.session == pending.session && Arc::ptr_eq(&active.target, &pending.target)
        });
        if !active_matches {
            log::info!(
                "Deferred paste did not rewrite the clipboard after session {} was replaced",
                pending.session
            );
            return;
        }
        match crate::clipboard::keep_on_clipboard_if_unchanged_locked(
            app,
            &pending.clipboard_text,
            token,
            &paste,
        ) {
            Ok(true) => log::info!(
                "Deferred paste remained on clipboard for session {}",
                pending.session
            ),
            Ok(false) => log::info!(
                "Deferred paste did not overwrite a newer clipboard change for session {}",
                pending.session
            ),
            Err(error) => {
                log::error!(
                    "Failed to preserve deferred paste clipboard for session {}: {error}",
                    pending.session
                );
            }
        }
    }

    pub(crate) fn insert_pending(app: &AppHandle) -> Result<(), String> {
        let pending = {
            let mut state = lock_state();
            let Some(pending) = state.pending.as_ref() else {
                return Ok(());
            };
            if !pending_available(pending, Instant::now()) {
                state.pending = None;
                crate::overlay::hide_recording_overlay(app);
                return Ok(());
            }
            let active_matches = state.active.as_ref().is_some_and(|active| {
                active.session == pending.session && Arc::ptr_eq(&active.target, &pending.target)
            });
            if !active_matches {
                let pending_session = pending.session;
                state.pending = None;
                drop(state);
                crate::overlay::hide_recording_overlay(app);
                show_clipboard_notice(app, pending_session);
                return Ok(());
            }
            let pending = state.pending.take();
            if pending.is_some() {
                // Serialize the overlay hide with a new recording's state swap.
                crate::overlay::hide_recording_overlay(app);
            }
            pending
        }
        .ok_or("Deferred paste disappeared")?;

        let app = app.clone();
        let pending_session = pending.session;
        let worker_app = app.clone();
        let started = std::thread::Builder::new()
            .name("deferred-paste".into())
            .spawn(move || {
                let app = worker_app;
                let state = lock_state();
                let active_matches = state.active.as_ref().is_some_and(|active| {
                    active.session == pending.session
                        && Arc::ptr_eq(&active.target, &pending.target)
                });
                if !active_matches {
                    drop(state);
                    log::warn!(
                        "Deferred paste cancelled because recording session {} was replaced",
                        pending.session
                    );
                    retain_pending_clipboard(&pending, &app);
                    show_clipboard_notice(&app, pending.session);
                    return;
                }

                // Serialize focus restoration with begin_session. Once this
                // worker owns the state lock, a newer recording cannot
                // supersede the target half-way through SetFocus/verification.
                let foreground_requested = request_foreground(&pending.target);
                if !foreground_requested {
                    log::warn!(
                        "Deferred paste could not obtain foreground request for session {}",
                        pending.session
                    );
                }
                let restored = pending.restore_safe
                    && restore_and_verify(&pending.target, foreground_requested);
                drop(state);
                if !restored {
                    retain_pending_clipboard(&pending, &app);
                    show_clipboard_notice(&app, pending.session);
                    return;
                }
                let still_active = {
                    let state = lock_state();
                    state.active.as_ref().is_some_and(|active| {
                        active.session == pending.session
                            && Arc::ptr_eq(&active.target, &pending.target)
                    })
                };
                if !still_active {
                    log::warn!(
                        "Deferred paste cancelled because recording session {} was replaced",
                        pending.session
                    );
                    retain_pending_clipboard(&pending, &app);
                    show_clipboard_notice(&app, pending.session);
                    return;
                }
                let guard = guard_for_deferred(pending.session, pending.clipboard_token.as_ref());
                let result = crate::clipboard::paste_deferred(
                    pending.remaining.clone(),
                    app.clone(),
                    Some(guard),
                );
                match result {
                    Ok(PasteOutcome::Pasted) => {}
                    Ok(
                        PasteOutcome::Blocked | PasteOutcome::Diverted | PasteOutcome::Unconfirmed,
                    )
                    | Err(_) => {
                        retain_pending_clipboard(&pending, &app);
                        show_clipboard_notice(&app, pending.session);
                    }
                }
            });
        if let Err(error) = started {
            show_clipboard_notice(&app, pending_session);
            return Err(format!("Failed to start deferred paste: {error}"));
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub(crate) use platform::{
    begin_session, current_session_matches, defer, dismiss_pending, guard_for_session,
    init_focus_monitor, insert_pending, retain_transcript,
};

#[cfg(not(target_os = "windows"))]
struct ClipboardSession {
    session: u64,
    clipboard_at_start: Option<crate::clipboard::ClipboardGuardToken>,
}

#[cfg(not(target_os = "windows"))]
static CLIPBOARD_SESSION: std::sync::Mutex<Option<ClipboardSession>> = std::sync::Mutex::new(None);

#[cfg(not(target_os = "windows"))]
fn lock_clipboard_session() -> std::sync::MutexGuard<'static, Option<ClipboardSession>> {
    CLIPBOARD_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn begin_session(app: &AppHandle, session: u64) {
    *lock_clipboard_session() = Some(ClipboardSession {
        session,
        clipboard_at_start: None,
    });
    if let Some(token) = crate::clipboard::capture_guard_token(app) {
        let mut state = lock_clipboard_session();
        if let Some(active) = state
            .as_mut()
            .filter(|active| recording_session_matches(Some(active.session), session))
        {
            active.clipboard_at_start = Some(token);
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn current_session_matches(session: u64) -> bool {
    recording_session_matches(
        lock_clipboard_session()
            .as_ref()
            .map(|active| active.session),
        session,
    )
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn guard_for_session(session: u64) -> crate::clipboard::PasteGuard {
    crate::clipboard::PasteGuard::new(move || current_session_matches(session), |_| None)
        .with_session_gate(move |operation| {
            let state = lock_clipboard_session();
            operation(recording_session_matches(
                state.as_ref().map(|active| active.session),
                session,
            ));
        })
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn defer(
    app: &AppHandle,
    session: u64,
    clipboard_text: String,
    _remaining: String,
) -> Result<(), String> {
    retain_transcript(app, session, &clipboard_text)?;
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn dismiss_pending(_app: &AppHandle) {}

#[cfg(not(target_os = "windows"))]
pub(crate) fn insert_pending(_app: &AppHandle) -> Result<(), String> {
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn retain_transcript(app: &AppHandle, session: u64, text: &str) -> Result<bool, String> {
    let paste = crate::clipboard::lock_paste();
    let state = lock_clipboard_session();
    let Some(expected) = state.as_ref().and_then(|active| {
        recording_session_matches(Some(active.session), session)
            .then(|| active.clipboard_at_start.as_ref())
            .flatten()
    }) else {
        return Ok(false);
    };
    crate::clipboard::keep_on_clipboard_marked_if_unchanged_locked(app, text, expected, &paste)
        .map(|token| token.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(hwnd: isize, process_id: u32, exe: &str) -> WindowIdentity {
        WindowIdentity {
            hwnd,
            process_id,
            executable: exe.into(),
        }
    }

    fn element(
        runtime_id: Option<Vec<i32>>,
        automation_id: &str,
        bounds: ElementRect,
    ) -> ElementIdentity {
        ElementIdentity {
            runtime_id,
            control_type: Some(50002),
            automation_id: Some(automation_id.into()),
            bounds: Some(bounds),
        }
    }

    fn rect(left: i32, top: i32) -> ElementRect {
        ElementRect {
            left,
            top,
            right: left + 200,
            bottom: top + 80,
        }
    }

    #[test]
    fn same_window_and_runtime_id_is_same_target() {
        let expected = window(11, 22, r"C:\Code.exe");
        let identity = element(Some(vec![1, 2, 3]), "editor", rect(10, 20));
        assert_eq!(
            compare(&expected, Some(&identity), &expected, Some(&identity)),
            TargetMatch::Same
        );
    }

    #[test]
    fn different_top_level_window_is_moved_even_when_process_matches() {
        let expected = window(11, 22, r"C:\Code.exe");
        let current = window(12, 22, r"C:\Code.exe");
        assert_eq!(
            compare(&expected, None, &current, None),
            TargetMatch::MovedWindow
        );
    }

    #[test]
    fn different_input_element_in_same_window_is_moved() {
        let expected_window = window(11, 22, r"C:\Code.exe");
        let expected = element(Some(vec![1, 2]), "editor", rect(10, 20));
        let current = element(Some(vec![9, 9]), "chat", rect(500, 20));
        assert_eq!(
            compare(
                &expected_window,
                Some(&expected),
                &expected_window,
                Some(&current),
            ),
            TargetMatch::MovedElement
        );
    }

    #[test]
    fn missing_uia_identity_is_never_treated_as_the_input() {
        let expected_window = window(11, 22, r"C:\Code.exe");
        let identity = element(Some(vec![1, 2]), "editor", rect(10, 20));
        assert_eq!(
            compare(&expected_window, Some(&identity), &expected_window, None,),
            TargetMatch::MovedElement
        );
        assert_eq!(
            compare(&expected_window, None, &expected_window, Some(&identity),),
            TargetMatch::MovedElement
        );
    }

    #[test]
    fn missing_or_replaced_active_target_fails_closed() {
        assert!(!active_target_valid(None, 7, true));
        assert!(!active_target_valid(Some(8), 7, true));
        assert!(!active_target_valid(Some(7), 7, false));
        assert!(active_target_valid(Some(7), 7, true));
        assert!(!recording_session_matches(Some(8), 7));
        assert!(recording_session_matches(Some(7), 7));
    }

    #[test]
    fn reused_same_window_element_is_not_claimed_restorable() {
        assert!(!restore_reuses_unambiguous_element(true, TargetMatch::Same));
        assert!(restore_reuses_unambiguous_element(
            true,
            TargetMatch::MovedElement
        ));
        assert!(restore_reuses_unambiguous_element(false, TargetMatch::Same));
    }

    #[test]
    fn different_runtime_ids_without_a_reliable_fingerprint_fail_closed() {
        let expected_window = window(11, 22, r"C:\Code.exe");
        let expected = ElementIdentity {
            runtime_id: Some(vec![1, 2]),
            control_type: Some(50002),
            automation_id: Some(String::new()),
            bounds: None,
        };
        let current = ElementIdentity {
            runtime_id: Some(vec![3, 4]),
            control_type: Some(50002),
            automation_id: Some(String::new()),
            bounds: None,
        };
        assert_eq!(
            compare(
                &expected_window,
                Some(&expected),
                &expected_window,
                Some(&current),
            ),
            TargetMatch::MovedElement
        );
    }

    #[test]
    fn unrelated_clipboard_read_does_not_confirm_target_insertion() {
        assert!(!inserted_text_confirmed("before", "before", "new text"));
        assert!(inserted_text_confirmed(
            "before",
            "before new text after",
            "new text"
        ));
        assert!(inserted_text_confirmed(
            "prefix a very long selected range suffix",
            "prefix x suffix",
            "x"
        ));
    }

    #[test]
    fn recreated_electron_node_uses_stable_fingerprint() {
        let expected_window = window(11, 22, r"C:\Code.exe");
        let expected = element(Some(vec![1, 2]), "", rect(10, 20));
        let current = element(Some(vec![3, 4]), "", rect(14, 22));
        assert_eq!(
            compare(
                &expected_window,
                Some(&expected),
                &expected_window,
                Some(&current),
            ),
            TargetMatch::Same
        );
    }

    #[test]
    fn pending_item_expires_and_cannot_merge_with_new_id() {
        assert_eq!(pending_status(None, 7, false), PendingStatus::Missing);
        assert_eq!(pending_status(Some(7), 7, false), PendingStatus::Available);
        assert_eq!(pending_status(Some(7), 7, true), PendingStatus::Expired);
        assert_eq!(pending_status(Some(8), 7, false), PendingStatus::Missing);
    }

    #[test]
    fn stale_expiry_cannot_remove_a_new_sessions_pending_item() {
        assert!(expiry_belongs_to_session(5, 7, Some(7), 5, 7));
        assert!(!expiry_belongs_to_session(6, 8, Some(8), 5, 7));
        assert!(!expiry_belongs_to_session(5, 7, Some(8), 5, 7));
    }
}

#[cfg(all(test, target_os = "windows"))]
mod bounded_windows_tests {
    use super::platform::{bounded_call, initial_focus_stable, UiaWorker};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn provider_that_hangs_is_bounded_and_does_not_block_caller() {
        let started = Instant::now();
        let result = bounded_call("hung-provider-test", Duration::from_millis(40), || {
            std::thread::sleep(Duration::from_millis(500));
            7
        });
        assert_eq!(result, None);
        assert!(started.elapsed() < Duration::from_millis(200));

        let second_ran = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&second_ran);
        let result = bounded_call(
            "after-hung-provider",
            Duration::from_millis(40),
            move || {
                observed.store(true, Ordering::Release);
                8
            },
        );
        assert_eq!(result, None);
        assert!(!second_ran.load(Ordering::Acquire));
    }

    #[test]
    fn first_job_survives_worker_startup_scheduling() {
        for attempt in 0..8 {
            let worker = UiaWorker::start();
            assert_eq!(
                worker.run(
                    "startup-order-test",
                    Duration::from_millis(100),
                    move || attempt
                ),
                Some(attempt)
            );
        }
    }

    #[test]
    fn same_window_focus_change_during_capture_is_rejected() {
        assert!(!initial_focus_stable(10, 11, true));
        assert!(!initial_focus_stable(10, 10, false));
        assert!(initial_focus_stable(10, 10, true));
    }
}
