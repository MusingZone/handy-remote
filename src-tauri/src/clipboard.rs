use crate::input::{self, EnigoState};
#[cfg(target_os = "linux")]
use crate::settings::TypingTool;
use crate::settings::{get_settings, AppSettings, AutoSubmitKey, ClipboardHandling, PasteMethod};
use enigo::{Direction, Enigo, Key, Keyboard};
use log::info;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_plugin_clipboard_manager::ClipboardExt;

#[cfg(target_os = "linux")]
use crate::utils::{is_gnome_wayland, is_kde_wayland, is_wayland};

/// Serializes pastes: overlapping ones would restore each other's transcript as
/// the user's clipboard.
static PASTE_LOCK: Mutex<()> = Mutex::new(());
pub(crate) struct PasteLockGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
}

pub(crate) fn lock_paste() -> PasteLockGuard {
    PasteLockGuard {
        _guard: PASTE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    }
}

fn try_lock_paste() -> Option<PasteLockGuard> {
    PASTE_LOCK
        .try_lock()
        .ok()
        .map(|guard| PasteLockGuard { _guard: guard })
}

pub(crate) type PasteConfirmation = Arc<dyn Fn() -> bool + Send + Sync>;
type PreparePasteConfirmation = Arc<dyn Fn(&str) -> Option<PasteConfirmation> + Send + Sync>;
type SessionGate = Arc<dyn Fn(&mut dyn FnMut(bool)) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct PasteGuard {
    matches: Arc<dyn Fn() -> bool + Send + Sync>,
    session_gate: SessionGate,
    prepare_confirmation: PreparePasteConfirmation,
    #[cfg(target_os = "windows")]
    expected_clipboard_sequence: Option<u32>,
}

impl PasteGuard {
    pub(crate) fn new(
        matches: impl Fn() -> bool + Send + Sync + 'static,
        prepare_confirmation: impl Fn(&str) -> Option<PasteConfirmation> + Send + Sync + 'static,
    ) -> Self {
        Self {
            matches: Arc::new(matches),
            session_gate: Arc::new(|operation| operation(true)),
            prepare_confirmation: Arc::new(prepare_confirmation),
            #[cfg(target_os = "windows")]
            expected_clipboard_sequence: None,
        }
    }

    pub(crate) fn matches(&self) -> bool {
        (self.matches)()
    }

    pub(crate) fn with_session_status(&self, mut operation: impl FnMut(bool)) {
        (self.session_gate)(&mut operation);
    }

    pub(crate) fn with_session_gate(
        mut self,
        gate: impl Fn(&mut dyn FnMut(bool)) + Send + Sync + 'static,
    ) -> Self {
        self.session_gate = Arc::new(gate);
        self
    }

    pub(crate) fn prepare_confirmation(&self, text: &str) -> Option<PasteConfirmation> {
        (self.prepare_confirmation)(text)
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn with_clipboard_sequence(mut self, sequence: u32) -> Self {
        self.expected_clipboard_sequence = Some(sequence);
        self
    }

    pub(crate) fn expected_clipboard_sequence(&self) -> Option<u32> {
        #[cfg(target_os = "windows")]
        {
            self.expected_clipboard_sequence
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }
}

/// Runs `f` with the shared Enigo on the main thread (macOS TIS APIs require it)
/// and waits for the result. Runs inline if already on the main thread, so no deadlock.
fn with_enigo<T: Send + 'static>(
    app_handle: &AppHandle,
    f: impl FnOnce(&mut Enigo) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = mpsc::sync_channel(1);
    let app = app_handle.clone();
    app_handle
        .run_on_main_thread(move || {
            let result = (|| {
                let enigo_state = app
                    .try_state::<EnigoState>()
                    .ok_or("Enigo state not initialized")?;
                let mut enigo = enigo_state
                    .0
                    .lock()
                    .map_err(|e| format!("Failed to lock Enigo: {}", e))?;
                f(&mut enigo)
            })();
            let _ = tx.send(result);
        })
        .map_err(|e| format!("Failed to run input on the main thread: {}", e))?;
    // A dropped closure (event loop shutting down) closes the channel.
    rx.recv()
        .map_err(|_| "Main thread dropped the input request".to_string())?
}

fn write_text_to_clipboard(app_handle: &AppHandle, text: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if is_wayland() && is_wl_copy_available() {
        info!("Using wl-copy for clipboard write on Wayland");
        return write_clipboard_via_wl_copy(text);
    }

    app_handle
        .clipboard()
        .write_text(text)
        .map_err(|e| format!("Failed to write to clipboard: {}", e))
}

#[derive(Clone)]
pub(crate) struct ClipboardGuardToken {
    #[cfg(target_os = "windows")]
    sequence: u32,
    #[cfg(not(target_os = "windows"))]
    expected: String,
}

#[cfg(target_os = "windows")]
impl ClipboardGuardToken {
    pub(crate) fn sequence(&self) -> u32 {
        self.sequence
    }
}

fn clipboard_sequence_unchanged(expected: u32, current: u32) -> bool {
    expected == current
}

#[cfg(target_os = "windows")]
unsafe fn prepare_unicode_clipboard_handle(
    text: &str,
) -> Result<windows::Win32::Foundation::HGLOBAL, String> {
    use windows::Win32::Foundation::GlobalFree;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2)
        .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
    let data = GlobalLock(handle) as *mut u16;
    if data.is_null() {
        let _ = GlobalFree(Some(handle));
        return Err("GlobalLock failed".into());
    }
    std::ptr::copy_nonoverlapping(wide.as_ptr(), data, wide.len());
    let _ = GlobalUnlock(handle);
    Ok(handle)
}

#[cfg(target_os = "windows")]
fn clipboard_owner(app_handle: &AppHandle) -> Result<windows::Win32::Foundation::HWND, String> {
    app_handle
        .get_webview_window("recording_overlay")
        .or_else(|| app_handle.get_webview_window("main"))
        .ok_or("Handy clipboard owner window is unavailable".to_string())?
        .hwnd()
        .map_err(|e| format!("Failed to get clipboard owner HWND: {e}"))
}

#[cfg(target_os = "windows")]
unsafe fn replace_unicode_clipboard(
    owner: windows::Win32::Foundation::HWND,
    prepared: windows::Win32::Foundation::HGLOBAL,
    rollback: Option<windows::Win32::Foundation::HGLOBAL>,
    expected_sequence: Option<u32>,
) -> Result<Option<u32>, String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    if let Err(error) = OpenClipboard(Some(owner)) {
        let _ = GlobalFree(Some(prepared));
        if let Some(rollback) = rollback {
            let _ = GlobalFree(Some(rollback));
        }
        return Err(format!("OpenClipboard failed: {error}"));
    }
    if expected_sequence.is_some_and(|expected| {
        !clipboard_sequence_unchanged(expected, GetClipboardSequenceNumber())
    }) {
        let _ = CloseClipboard();
        let _ = GlobalFree(Some(prepared));
        if let Some(rollback) = rollback {
            let _ = GlobalFree(Some(rollback));
        }
        return Ok(None);
    }
    let cleared = EmptyClipboard();
    if let Err(error) = cleared {
        let _ = CloseClipboard();
        let _ = GlobalFree(Some(prepared));
        if let Some(rollback) = rollback {
            let _ = GlobalFree(Some(rollback));
        }
        return Err(format!("EmptyClipboard failed: {error}"));
    }
    if let Err(error) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(prepared.0))) {
        let _ = GlobalFree(Some(prepared));
        if let Some(rollback) = rollback {
            if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(rollback.0))).is_err() {
                let _ = GlobalFree(Some(rollback));
            }
        }
        let _ = CloseClipboard();
        return Err(format!("SetClipboardData failed: {error}"));
    }
    if let Some(rollback) = rollback {
        let _ = GlobalFree(Some(rollback));
    }
    let closed = CloseClipboard();
    closed.map_err(|e| format!("CloseClipboard failed: {e}"))?;
    let sequence = GetClipboardSequenceNumber();
    Ok(Some(sequence))
}

/// Captures the clipboard generation at recording start. Deferred retention
/// may publish only if that generation is still current.
pub(crate) fn capture_guard_token(app_handle: &AppHandle) -> Option<ClipboardGuardToken> {
    // A newer recording may start before the previous detached paste settles.
    // Never snapshot its temporary clipboard generation. Failing to retain is
    // safer than delaying recording or naming the wrong ownership generation.
    let _paste = try_lock_paste()?;
    if crate::paste_tx::transaction_active() {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
        let _ = app_handle;
        Some(ClipboardGuardToken {
            sequence: unsafe { GetClipboardSequenceNumber() },
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        Some(ClipboardGuardToken {
            expected: app_handle.clipboard().read_text().ok()?,
        })
    }
}

/// Publishes text only if the clipboard is still at `expected`.
pub(crate) fn keep_on_clipboard_marked_if_unchanged_locked(
    app_handle: &AppHandle,
    text: &str,
    expected: &ClipboardGuardToken,
    _paste: &PasteLockGuard,
) -> Result<Option<ClipboardGuardToken>, String> {
    #[cfg(target_os = "windows")]
    {
        let owner = clipboard_owner(app_handle)?;
        let previous_text = app_handle
            .clipboard()
            .read_text()
            .ok()
            .filter(|value| !value.is_empty());
        unsafe {
            let prepared = prepare_unicode_clipboard_handle(text)?;
            let rollback = previous_text
                .as_deref()
                .map(|text| prepare_unicode_clipboard_handle(text))
                .transpose()?;
            Ok(
                replace_unicode_clipboard(owner, prepared, rollback, Some(expected.sequence))?
                    .map(|sequence| ClipboardGuardToken { sequence }),
            )
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if app_handle.clipboard().read_text().ok().as_deref() != Some(expected.expected.as_str()) {
            return Ok(None);
        }
        write_text_to_clipboard(app_handle, text)?;
        Ok(Some(ClipboardGuardToken {
            expected: text.to_string(),
        }))
    }
}

#[cfg(all(test, target_os = "windows"))]
unsafe fn replace_unicode_clipboard_for_test(
    owner: windows::Win32::Foundation::HWND,
    text: &str,
    expected_sequence: Option<u32>,
) -> Result<Option<u32>, String> {
    let prepared = prepare_unicode_clipboard_handle(text)?;
    replace_unicode_clipboard(owner, prepared, None, expected_sequence)
}

#[cfg(all(test, target_os = "windows"))]
fn create_test_clipboard_owner() -> windows::Win32::Foundation::HWND {
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("HandyClipboardTestOwner"),
            WINDOW_STYLE::default(),
            0,
            0,
            1,
            1,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
        .expect("create clipboard owner window")
    }
}

#[cfg(all(test, target_os = "windows"))]
unsafe fn read_unicode_clipboard(
    owner: windows::Win32::Foundation::HWND,
) -> Result<String, String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    OpenClipboard(Some(owner)).map_err(|e| format!("OpenClipboard failed: {e}"))?;
    let result = (|| {
        let data = GetClipboardData(CF_UNICODETEXT.0 as u32)
            .map_err(|e| format!("GetClipboardData failed: {e}"))?;
        let handle = HGLOBAL(data.0);
        let size = GlobalSize(handle);
        if size == 0 {
            return Err("empty clipboard global".to_string());
        }
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            return Err("GlobalLock failed".to_string());
        }
        let units = std::slice::from_raw_parts(ptr, size / 2);
        let end = units
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(units.len());
        let value = String::from_utf16_lossy(&units[..end]);
        let _ = GlobalUnlock(handle);
        Ok(value)
    })();
    let _ = CloseClipboard();
    result
}

/// Rewrites `text` only while the marked clipboard still has the value Handy
/// published. A user copy made after publication wins and is never clobbered.
pub(crate) fn keep_on_clipboard_if_unchanged_locked(
    app_handle: &AppHandle,
    text: &str,
    token: &ClipboardGuardToken,
    _paste: &PasteLockGuard,
) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let owner = clipboard_owner(app_handle)?;
        unsafe {
            let prepared = prepare_unicode_clipboard_handle(text);
            match prepared.and_then(|prepared| {
                let rollback = prepare_unicode_clipboard_handle(text).ok();
                replace_unicode_clipboard(owner, prepared, rollback, Some(token.sequence))
            }) {
                Ok(Some(_)) => Ok(true),
                Ok(None) => Ok(false),
                Err(error) => Err(error),
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let current = app_handle.clipboard().read_text().ok();
        if current.as_deref() != Some(token.expected.as_str()) {
            return Ok(false);
        }
        write_text_to_clipboard(app_handle, text)?;
        Ok(true)
    }
}

#[cfg(not(target_os = "windows"))]
fn finish_clipboard_paste(
    paste_result: Result<(), String>,
    paste_delay_after_ms: u64,
    restore_clipboard: impl FnOnce(),
) -> Result<(), String> {
    std::thread::sleep(Duration::from_millis(paste_delay_after_ms));
    restore_clipboard();
    paste_result
}

/// Pastes text using the clipboard: saves current content, writes text, sends paste keystroke, restores clipboard.
fn paste_via_clipboard(
    text: &str,
    app_handle: &AppHandle,
    paste_method: &PasteMethod,
    paste_delay_ms: u64,
    paste_delay_after_ms: u64,
    guard: Option<&PasteGuard>,
) -> Result<PasteDelivery, String> {
    #[cfg(not(target_os = "windows"))]
    let clipboard = app_handle.clipboard();
    #[cfg(not(target_os = "windows"))]
    let saved_text = clipboard.read_text().ok().filter(|t| !t.is_empty());
    // Only probe for an image when there is no text to restore. Text is by far the
    // common case, and reading an image decodes the full bitmap, so this keeps the
    // text path exactly as cheap as it was before.
    #[cfg(not(target_os = "windows"))]
    let saved_image = if saved_text.is_none() {
        clipboard.read_image().ok().map(|image| image.to_owned())
    } else {
        None
    };

    // Shift+Insert reads PRIMARY in many terminals and the clipboard in GUI
    // apps, so put the transcript on both. Only for Shift+Insert: Ctrl+V never
    // reads PRIMARY, and writing it replaces the user's highlighted text.
    #[cfg(target_os = "linux")]
    let mut saved_primary = if *paste_method == PasteMethod::ShiftInsert {
        let saved = crate::primary_selection::read();
        match crate::primary_selection::write(text) {
            Ok(()) => Some(saved),
            Err(e) => {
                log::warn!("Could not put the transcript on the primary selection: {e}");
                None
            }
        }
    } else {
        None
    };

    // Write text to clipboard first
    let written = write_text_to_clipboard(app_handle, text);
    if written.is_err() {
        #[cfg(target_os = "linux")]
        if let Some(saved) = saved_primary.take() {
            crate::primary_selection::restore(saved);
        }
    }
    written?;

    std::thread::sleep(Duration::from_millis(paste_delay_ms));

    if guard.is_some_and(|guard| !guard.matches()) {
        #[cfg(target_os = "linux")]
        if let Some(saved) = saved_primary.take() {
            crate::primary_selection::restore(saved);
        }
        return Ok(PasteDelivery::Diverted);
    }

    // Capture key injection errors so the original clipboard is restored before
    // propagating them to the caller.
    let paste_result = (|| -> Result<PasteDelivery, String> {
        // Send paste key combo
        #[cfg(target_os = "linux")]
        let key_combo_sent = try_send_key_combo_linux(paste_method);

        #[cfg(not(target_os = "linux"))]
        let key_combo_sent = false;

        if guard.is_some_and(|guard| !guard.matches()) {
            return Ok(PasteDelivery::Diverted);
        }

        // Fall back to enigo if no native tool handled it
        if !key_combo_sent {
            let paste_method = *paste_method;
            let guard = guard.cloned();
            return with_enigo(app_handle, move |enigo| {
                if guard.as_ref().is_some_and(|guard| !guard.matches()) {
                    return Ok(PasteDelivery::Diverted);
                }
                match paste_method {
                    // The legacy path cannot detect a mistimed chord, so it keeps the
                    // conservative 100ms modifier hold.
                    PasteMethod::CtrlV => input::send_paste_ctrl_v(enigo, 100),
                    PasteMethod::CtrlShiftV => input::send_paste_ctrl_shift_v(enigo, 100),
                    PasteMethod::ShiftInsert => input::send_paste_shift_insert(enigo, 100),
                    _ => Err("Invalid paste method for clipboard paste".into()),
                }?;
                Ok(PasteDelivery::Pasted)
            });
        }

        Ok(PasteDelivery::Pasted)
    })();

    if matches!(&paste_result, Ok(PasteDelivery::Diverted)) {
        return Ok(PasteDelivery::Diverted);
    }

    #[cfg(target_os = "windows")]
    {
        std::thread::sleep(Duration::from_millis(paste_delay_after_ms));
        if let Err(error) = paste_result {
            log::error!(
                "Clipboard paste injection failed; transcript remains on clipboard: {error}"
            );
        }
        Ok(PasteDelivery::Unconfirmed)
    }

    #[cfg(not(target_os = "windows"))]
    {
        finish_clipboard_paste(paste_result.map(|_| ()), paste_delay_after_ms, || {
            // Restore original clipboard content even when key injection failed.
            // Text takes priority so this path stays identical to the previous behavior;
            // an image is only restored when the clipboard held no text at all, which is
            // the case that used to silently wipe screenshots.
            if let Some(clipboard_content) = saved_text {
                let _ = write_text_to_clipboard(app_handle, &clipboard_content);
            } else if let Some(image) = saved_image {
                info!("Restoring image to clipboard");
                let _ = clipboard.write_image(&image);
            } else {
                // Nothing was there to begin with — don't leave the transcription behind.
                let _ = clipboard.clear();
            }
            #[cfg(target_os = "linux")]
            if let Some(saved) = saved_primary {
                crate::primary_selection::restore(saved);
            }
        })?;
        Ok(PasteDelivery::Pasted)
    }
}

/// Sends the paste key combination with the first Linux-native tool that works.
/// A tool that is installed but fails (ydotool without its daemon, wtype on a
/// compositor without the virtual-keyboard protocol) hands over to the next one.
/// Returns `false` when none of them sent it, so the caller falls back to enigo.
#[cfg(target_os = "linux")]
fn try_send_key_combo_linux(paste_method: &PasteMethod) -> bool {
    type SendKeyCombo = fn(&PasteMethod) -> Result<(), String>;
    let mut tools: Vec<(&str, SendKeyCombo)> = Vec::new();
    if is_wayland() {
        // Wayland: prefer wtype (but not on KDE or GNOME), then dotool, then ydotool
        // Note: wtype doesn't work on KDE (no zwp_virtual_keyboard_manager_v1 support)
        // or on GNOME/Mutter (same reason — Mutter deliberately does not implement
        // the virtual-keyboard-v1 protocol).
        if !is_kde_wayland() && !is_gnome_wayland() && is_wtype_available() {
            tools.push(("wtype", send_key_combo_via_wtype));
        }
        if is_dotool_available() {
            tools.push(("dotool", send_key_combo_via_dotool));
        }
    } else if is_xdotool_available() {
        // X11: prefer xdotool, then ydotool
        tools.push(("xdotool", send_key_combo_via_xdotool));
    }
    if is_ydotool_available() {
        tools.push(("ydotool", send_key_combo_via_ydotool));
    }

    for (name, send) in tools {
        info!("Using {} for key combo", name);
        match send(paste_method) {
            Ok(()) => return true,
            Err(e) => log::warn!("{} could not send the paste keys: {}", name, e),
        }
    }

    false
}

/// Attempts to type text directly using Linux-native tools.
/// Returns `Ok(true)` if a native tool handled it, `Ok(false)` to fall back to enigo.
#[cfg(target_os = "linux")]
fn try_direct_typing_linux(text: &str, preferred_tool: TypingTool) -> Result<bool, String> {
    // If user specified a tool, try only that one
    if preferred_tool != TypingTool::Auto {
        return match preferred_tool {
            TypingTool::Wtype if is_wtype_available() => {
                info!("Using user-specified wtype");
                type_text_via_wtype(text)?;
                Ok(true)
            }
            TypingTool::Kwtype if is_kwtype_available() => {
                info!("Using user-specified kwtype");
                type_text_via_kwtype(text)?;
                Ok(true)
            }
            TypingTool::Dotool if is_dotool_available() => {
                info!("Using user-specified dotool");
                type_text_via_dotool(text)?;
                Ok(true)
            }
            TypingTool::Ydotool if is_ydotool_available() => {
                info!("Using user-specified ydotool");
                type_text_via_ydotool(text)?;
                Ok(true)
            }
            TypingTool::Xdotool if is_xdotool_available() => {
                info!("Using user-specified xdotool");
                type_text_via_xdotool(text)?;
                Ok(true)
            }
            _ => Err(format!(
                "Typing tool {:?} is not available on this system",
                preferred_tool
            )),
        };
    }

    // Auto mode - existing fallback chain
    if is_wayland() {
        // KDE Wayland: prefer kwtype (uses KDE Fake Input protocol, supports umlauts)
        if is_kde_wayland() && is_kwtype_available() {
            info!("Using kwtype for direct text input on KDE Wayland");
            type_text_via_kwtype(text)?;
            return Ok(true);
        }
        // Wayland: prefer wtype, then dotool, then ydotool
        // Note: wtype doesn't work on KDE (no zwp_virtual_keyboard_manager_v1 support)
        // or on GNOME/Mutter (same reason — Mutter deliberately does not implement
        // the virtual-keyboard-v1 protocol).
        if !is_kde_wayland() && !is_gnome_wayland() && is_wtype_available() {
            info!("Using wtype for direct text input");
            type_text_via_wtype(text)?;
            return Ok(true);
        }
        if is_dotool_available() {
            info!("Using dotool for direct text input");
            type_text_via_dotool(text)?;
            return Ok(true);
        }
        if is_ydotool_available() {
            info!("Using ydotool for direct text input");
            type_text_via_ydotool(text)?;
            return Ok(true);
        }
    } else {
        // X11: prefer xdotool, then ydotool
        if is_xdotool_available() {
            info!("Using xdotool for direct text input");
            type_text_via_xdotool(text)?;
            return Ok(true);
        }
        if is_ydotool_available() {
            info!("Using ydotool for direct text input");
            type_text_via_ydotool(text)?;
            return Ok(true);
        }
    }

    Ok(false)
}

/// Returns the list of available typing tools on this system.
/// Always includes "auto" as the first entry.
#[cfg(target_os = "linux")]
pub fn get_available_typing_tools() -> Vec<String> {
    let mut tools = vec!["auto".to_string()];
    if is_wtype_available() {
        tools.push("wtype".to_string());
    }
    if is_kwtype_available() {
        tools.push("kwtype".to_string());
    }
    if is_dotool_available() {
        tools.push("dotool".to_string());
    }
    if is_ydotool_available() {
        tools.push("ydotool".to_string());
    }
    if is_xdotool_available() {
        tools.push("xdotool".to_string());
    }
    tools
}

/// Check if wtype is available (Wayland text input tool)
#[cfg(target_os = "linux")]
fn is_wtype_available() -> bool {
    Command::new("which")
        .arg("wtype")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Check if dotool is available (another Wayland text input tool)
#[cfg(target_os = "linux")]
fn is_dotool_available() -> bool {
    Command::new("which")
        .arg("dotool")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum YdotoolKeySyntax {
    Symbolic,
    RawKeycodes,
}

#[cfg(target_os = "linux")]
const YDOTOOL_UNKNOWN_HELP_FALLBACK: YdotoolKeySyntax = YdotoolKeySyntax::RawKeycodes;

#[cfg(target_os = "linux")]
static YDOTOOL_KEY_SYNTAX: OnceLock<YdotoolKeySyntax> = OnceLock::new();

/// Classifies `ydotool key --help` output without relying on version or distro metadata.
#[cfg(target_os = "linux")]
fn classify_ydotool_key_syntax(help: &str) -> Option<YdotoolKeySyntax> {
    let help = help.to_ascii_lowercase();

    // Check modern markers first in case a future help message mentions the legacy syntax.
    if help.contains("syntax: <keycode>:<pressed>")
        || help.contains("[keycodes]")
        || help.contains("using raw keycodes")
    {
        Some(YdotoolKeySyntax::RawKeycodes)
    } else if help.contains("separated by plus (+)")
        || (help.contains("<key sequence>") && help.contains("alt+r"))
    {
        Some(YdotoolKeySyntax::Symbolic)
    } else {
        None
    }
}

/// A `ydotool` command that can reach ydotoold when `YDOTOOL_SOCKET` is not set
/// (autostart, desktop launcher): distro packages put the socket in different
/// places, such as /tmp on Fedora and /run/ydotoold on NixOS.
#[cfg(target_os = "linux")]
fn ydotool_command() -> Command {
    let mut command = Command::new("ydotool");
    if std::env::var_os("YDOTOOL_SOCKET").is_none_or(|v| v.is_empty()) {
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
        let candidates = [
            format!("{runtime_dir}/.ydotool_socket"),
            "/tmp/.ydotool_socket".to_string(),
            "/run/ydotoold/socket".to_string(),
        ];
        // Only trust sockets owned by root or by us: /tmp is world-writable.
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::getuid() };
        if let Some(socket) = candidates
            .iter()
            .find(|p| std::fs::metadata(p).is_ok_and(|m| m.uid() == 0 || m.uid() == uid))
        {
            command.env("YDOTOOL_SOCKET", socket);
        }
    }
    command
}

/// Detects and caches a recognized ydotool key syntax. Unknown or failed probes are not cached,
/// allowing a transient daemon or PATH problem to recover on a later paste attempt.
#[cfg(target_os = "linux")]
fn detect_ydotool_key_syntax() -> YdotoolKeySyntax {
    if let Some(syntax) = YDOTOOL_KEY_SYNTAX.get() {
        return *syntax;
    }

    match ydotool_command().args(["key", "--help"]).output() {
        Ok(output) => {
            // ydotool 0.x writes help to stderr and its exit status varies by build.
            let mut help = String::from_utf8_lossy(&output.stdout).into_owned();
            if !help.is_empty() && !output.stderr.is_empty() {
                help.push('\n');
            }
            help.push_str(&String::from_utf8_lossy(&output.stderr));

            if let Some(syntax) = classify_ydotool_key_syntax(&help) {
                *YDOTOOL_KEY_SYNTAX.get_or_init(|| {
                    info!("Detected ydotool key syntax: {:?}", syntax);
                    syntax
                })
            } else {
                // Preserve Handy's existing behavior and compatibility with current ydotool.
                log::warn!(
                    "Could not recognize ydotool key --help output (exit status {:?}); using raw-keycode syntax",
                    output.status.code()
                );
                YDOTOOL_UNKNOWN_HELP_FALLBACK
            }
        }
        Err(error) => {
            log::warn!(
                "Could not query ydotool key syntax: {}; using raw-keycode syntax",
                error
            );
            YDOTOOL_UNKNOWN_HELP_FALLBACK
        }
    }
}

/// ydotool prints its errors, such as a missing ydotoold, on stdout rather than stderr.
#[cfg(target_os = "linux")]
fn ydotool_error(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let message = [stderr.trim(), stdout.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    format!("ydotool failed ({}): {}", output.status, message)
}

/// Check if ydotool is available (uinput-based, works on both Wayland and X11)
#[cfg(target_os = "linux")]
fn is_ydotool_available() -> bool {
    Command::new("which")
        .arg("ydotool")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn is_xdotool_available() -> bool {
    Command::new("which")
        .arg("xdotool")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Check if kwtype is available (KDE Wayland virtual keyboard input tool)
#[cfg(target_os = "linux")]
fn is_kwtype_available() -> bool {
    Command::new("which")
        .arg("kwtype")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Check if wl-copy is available (Wayland clipboard tool)
#[cfg(target_os = "linux")]
fn is_wl_copy_available() -> bool {
    Command::new("which")
        .arg("wl-copy")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Type text directly via wtype on Wayland.
#[cfg(target_os = "linux")]
fn type_text_via_wtype(text: &str) -> Result<(), String> {
    let output = Command::new("wtype")
        .arg("--") // Protect against text starting with -
        .arg(text)
        .output()
        .map_err(|e| format!("Failed to execute wtype: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("wtype failed: {}", stderr));
    }

    Ok(())
}

/// Type text directly via xdotool on X11.
#[cfg(target_os = "linux")]
fn type_text_via_xdotool(text: &str) -> Result<(), String> {
    let output = Command::new("xdotool")
        .arg("type")
        .arg("--clearmodifiers")
        .arg("--")
        .arg(text)
        .output()
        .map_err(|e| format!("Failed to execute xdotool: {}", e))?;

    // `--clearmodifiers` restores the modifiers that were held when xdotool
    // started. If the user releases one while xdotool is typing, that synthetic
    // restore can leave the modifier latched on the XTEST keyboard (#1817).
    // Release both sides of Handy's supported push-style modifiers to clear any
    // stale restore. Lock keys are intentionally excluded because key events
    // toggle them.
    //
    // The release is unconditional, so it can make a modifier that is still
    // physically held appear released until the next physical event. This is
    // preferable to leaving a synthetic modifier latched system-wide.
    //
    // Clean up before checking the typing status because xdotool may have
    // changed modifier state before returning an error. Cleanup remains
    // best-effort because the text may already have been partially or fully
    // typed, but failures are logged so they can be diagnosed.
    match Command::new("xdotool")
        .arg("keyup")
        .args([
            "Control_L",
            "Control_R",
            "Shift_L",
            "Shift_R",
            "Alt_L",
            "Alt_R",
            "Super_L",
            "Super_R",
        ])
        .output()
    {
        Ok(cleanup_output) if !cleanup_output.status.success() => {
            let stderr = String::from_utf8_lossy(&cleanup_output.stderr);
            log::warn!(
                "xdotool modifier cleanup failed with status {:?}: {}",
                cleanup_output.status.code(),
                stderr.trim()
            );
        }
        Err(error) => log::warn!("Failed to execute xdotool modifier cleanup: {}", error),
        _ => {}
    }

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("xdotool failed: {}", stderr));
    }

    Ok(())
}

/// Builds the dotool stdin script that types `text`.
///
/// dotool reads one command per line, so each line of `text` gets its own
/// `type` command and line breaks are sent as `key enter`, like the other
/// typing tools do. Otherwise everything after the first newline would be run
/// as dotool commands instead of being typed.
#[cfg(target_os = "linux")]
fn dotool_type_script(text: &str) -> String {
    let mut script = String::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            script.push_str("key enter\n");
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !line.is_empty() {
            script.push_str("type ");
            script.push_str(line);
            script.push('\n');
        }
    }
    script
}

/// Type text directly via dotool (works on both Wayland and X11 via uinput).
#[cfg(target_os = "linux")]
fn type_text_via_dotool(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new("dotool")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn dotool: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(dotool_type_script(text).as_bytes())
            .map_err(|e| format!("Failed to write to dotool stdin: {}", e))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("Failed to wait for dotool: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("dotool failed: {}", stderr));
    }

    Ok(())
}

/// Type text directly via ydotool (uinput-based, requires ydotoold daemon).
#[cfg(target_os = "linux")]
fn type_text_via_ydotool(text: &str) -> Result<(), String> {
    let output = ydotool_command()
        .arg("type")
        .arg("--")
        .arg(text)
        .output()
        .map_err(|e| format!("Failed to execute ydotool: {}", e))?;

    if !output.status.success() {
        return Err(ydotool_error(&output));
    }

    Ok(())
}

/// Type text directly via kwtype (KDE Wayland virtual keyboard, uses KDE Fake Input protocol).
#[cfg(target_os = "linux")]
fn type_text_via_kwtype(text: &str) -> Result<(), String> {
    let output = Command::new("kwtype")
        .arg("--")
        .arg(text)
        .output()
        .map_err(|e| format!("Failed to execute kwtype: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("kwtype failed: {}", stderr));
    }

    Ok(())
}

/// Write text to clipboard via wl-copy (Wayland clipboard tool).
/// Uses Stdio::null() to avoid blocking on repeated calls — wl-copy forks a
/// daemon that inherits piped fds, causing read_to_end to hang indefinitely.
#[cfg(target_os = "linux")]
fn write_clipboard_via_wl_copy(text: &str) -> Result<(), String> {
    use std::process::Stdio;
    let status = Command::new("wl-copy")
        .arg("--")
        .arg(text)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Failed to execute wl-copy: {}", e))?;

    if !status.success() {
        return Err("wl-copy failed".into());
    }

    Ok(())
}

/// Send a key combination (e.g., Ctrl+V) via wtype on Wayland.
#[cfg(target_os = "linux")]
fn send_key_combo_via_wtype(paste_method: &PasteMethod) -> Result<(), String> {
    let args: Vec<&str> = match paste_method {
        PasteMethod::CtrlV => vec!["-M", "ctrl", "-k", "v", "-m", "ctrl"],
        PasteMethod::ShiftInsert => vec!["-M", "shift", "-k", "Insert", "-m", "shift"],
        PasteMethod::CtrlShiftV => vec![
            "-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl",
        ],
        _ => return Err("Unsupported paste method".into()),
    };

    let output = Command::new("wtype")
        .args(&args)
        .output()
        .map_err(|e| format!("Failed to execute wtype: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("wtype failed: {}", stderr));
    }

    Ok(())
}

/// Send a key combination (e.g., Ctrl+V) via dotool.
#[cfg(target_os = "linux")]
fn send_key_combo_via_dotool(paste_method: &PasteMethod) -> Result<(), String> {
    let command;
    match paste_method {
        PasteMethod::CtrlV => command = "echo key ctrl+v | dotool",
        PasteMethod::ShiftInsert => command = "echo key shift+insert | dotool",
        PasteMethod::CtrlShiftV => command = "echo key ctrl+shift+v | dotool",
        _ => return Err("Unsupported paste method".into()),
    }
    use std::process::Stdio;
    let status = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Failed to execute dotool: {}", e))?;
    if !status.success() {
        return Err("dotool failed".into());
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn ydotool_key_args(
    paste_method: &PasteMethod,
    syntax: YdotoolKeySyntax,
) -> Result<&'static [&'static str], String> {
    let args = match (paste_method, syntax) {
        (PasteMethod::CtrlV, YdotoolKeySyntax::Symbolic) => &["key", "ctrl+v"][..],
        (PasteMethod::CtrlShiftV, YdotoolKeySyntax::Symbolic) => &["key", "ctrl+shift+v"][..],
        (PasteMethod::ShiftInsert, YdotoolKeySyntax::Symbolic) => &["key", "shift+insert"][..],
        (PasteMethod::CtrlV, YdotoolKeySyntax::RawKeycodes) => {
            &["key", "29:1", "47:1", "47:0", "29:0"][..]
        }
        (PasteMethod::CtrlShiftV, YdotoolKeySyntax::RawKeycodes) => {
            &["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"][..]
        }
        (PasteMethod::ShiftInsert, YdotoolKeySyntax::RawKeycodes) => {
            &["key", "42:1", "110:1", "110:0", "42:0"][..]
        }
        _ => return Err("Unsupported paste method".into()),
    };

    Ok(args)
}

/// Send a key combination (e.g., Ctrl+V) via ydotool (requires ydotoold daemon).
#[cfg(target_os = "linux")]
fn send_key_combo_via_ydotool(paste_method: &PasteMethod) -> Result<(), String> {
    let syntax = detect_ydotool_key_syntax();
    let args = ydotool_key_args(paste_method, syntax)?;

    let output = ydotool_command()
        .args(args)
        .output()
        .map_err(|e| format!("Failed to execute ydotool: {}", e))?;

    if !output.status.success() {
        return Err(ydotool_error(&output));
    }

    Ok(())
}

/// Send a key combination (e.g., Ctrl+V) via xdotool on X11.
#[cfg(target_os = "linux")]
fn send_key_combo_via_xdotool(paste_method: &PasteMethod) -> Result<(), String> {
    let key_combo = match paste_method {
        PasteMethod::CtrlV => "ctrl+v",
        PasteMethod::CtrlShiftV => "ctrl+shift+v",
        PasteMethod::ShiftInsert => "shift+Insert",
        _ => return Err("Unsupported paste method".into()),
    };

    let output = Command::new("xdotool")
        .arg("key")
        .arg("--clearmodifiers")
        .arg(key_combo)
        .output()
        .map_err(|e| format!("Failed to execute xdotool: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("xdotool failed: {}", stderr));
    }

    Ok(())
}

/// Pastes text by invoking an external script.
/// The script receives the text to paste as a single argument.
fn paste_via_external_script(text: &str, script_path: &str) -> Result<(), String> {
    info!("Pasting via external script: {}", script_path);

    // Do not capture the script's stdio. Wayland clipboard helpers such as
    // wl-copy may fork a background selection daemon that inherits those file
    // descriptors; waiting for captured output would then block until the
    // clipboard selection is replaced instead of returning after the script
    // itself exits.
    use std::process::Stdio;
    let status = Command::new(script_path)
        .arg(text)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Failed to execute external script '{}': {}", script_path, e))?;

    if !status.success() {
        return Err(format!(
            "External script '{}' failed with exit code {:?}",
            script_path,
            status.code()
        ));
    }

    Ok(())
}

/// Types text directly by simulating individual key presses.
fn paste_direct(
    text: &str,
    app_handle: &AppHandle,
    guard: Option<PasteGuard>,
    #[cfg(target_os = "linux")] typing_tool: TypingTool,
) -> Result<PasteDelivery, String> {
    if guard.as_ref().is_some_and(|guard| !guard.matches()) {
        return Ok(PasteDelivery::Diverted);
    }
    #[cfg(target_os = "linux")]
    {
        if try_direct_typing_linux(text, typing_tool)? {
            return Ok(PasteDelivery::Pasted);
        }
        info!("Falling back to enigo for direct text input");
    }

    let text = text.to_string();
    with_enigo(app_handle, move |enigo| {
        if guard.as_ref().is_some_and(|guard| !guard.matches()) {
            Ok(PasteDelivery::Diverted)
        } else {
            input::paste_text_direct(enigo, &text)?;
            Ok(PasteDelivery::Pasted)
        }
    })
}

pub(crate) fn send_return_key(enigo: &mut Enigo, key_type: AutoSubmitKey) -> Result<(), String> {
    match key_type {
        AutoSubmitKey::Enter => {
            enigo
                .key(Key::Return, Direction::Press)
                .map_err(|e| format!("Failed to press Return key: {}", e))?;
            enigo
                .key(Key::Return, Direction::Release)
                .map_err(|e| format!("Failed to release Return key: {}", e))?;
        }
        AutoSubmitKey::CtrlEnter => {
            enigo
                .key(Key::Control, Direction::Press)
                .map_err(|e| format!("Failed to press Control key: {}", e))?;
            enigo
                .key(Key::Return, Direction::Press)
                .map_err(|e| format!("Failed to press Return key: {}", e))?;
            enigo
                .key(Key::Return, Direction::Release)
                .map_err(|e| format!("Failed to release Return key: {}", e))?;
            enigo
                .key(Key::Control, Direction::Release)
                .map_err(|e| format!("Failed to release Control key: {}", e))?;
        }
        AutoSubmitKey::CmdEnter => {
            enigo
                .key(Key::Meta, Direction::Press)
                .map_err(|e| format!("Failed to press Meta/Cmd key: {}", e))?;
            enigo
                .key(Key::Return, Direction::Press)
                .map_err(|e| format!("Failed to press Return key: {}", e))?;
            enigo
                .key(Key::Return, Direction::Release)
                .map_err(|e| format!("Failed to release Return key: {}", e))?;
            enigo
                .key(Key::Meta, Direction::Release)
                .map_err(|e| format!("Failed to release Meta/Cmd key: {}", e))?;
        }
    }

    Ok(())
}

fn should_send_auto_submit(auto_submit: bool, paste_method: PasteMethod) -> bool {
    auto_submit && paste_method != PasteMethod::None
}

/// What [`paste`] did with the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted,
    /// The focused window takes no input from Handy, so nothing arrived.
    Blocked,
    /// The paste destination changed before input was sent.
    Diverted,
    /// Input may have been sent, but the target did not confirm consumption.
    Unconfirmed,
}

/// Whether `paste_method` works by sending keystrokes to the focused window.
fn sends_keys(paste_method: PasteMethod) -> bool {
    match paste_method {
        PasteMethod::Direct
        | PasteMethod::CtrlV
        | PasteMethod::CtrlShiftV
        | PasteMethod::ShiftInsert => true,
        PasteMethod::None | PasteMethod::ExternalScript => false,
    }
}

fn use_reliable_paste(user_setting: bool, is_windows: bool) -> bool {
    user_setting || is_windows
}

/// Pastes `text` into the focused app. Call from a worker thread, never the main
/// thread: it sleeps between steps (input injection hops via `with_enigo`).
#[allow(dead_code)]
pub fn paste(text: String, app_handle: AppHandle) -> Result<PasteOutcome, String> {
    let settings = get_settings(&app_handle);
    paste_with(text, app_handle, settings, None)
}

pub(crate) fn paste_for_session(
    text: String,
    app_handle: AppHandle,
    session: u64,
) -> Result<PasteOutcome, String> {
    let settings = get_settings(&app_handle);
    paste_for_session_with_settings(text, app_handle, session, settings)
}

pub(crate) fn paste_for_session_with_settings(
    text: String,
    app_handle: AppHandle,
    session: u64,
    settings: AppSettings,
) -> Result<PasteOutcome, String> {
    paste_with(
        text,
        app_handle,
        settings,
        Some(crate::paste_target::guard_for_session(session)),
    )
}

/// Pastes part of a dictation that is still recording: no trailing space and
/// no auto-submit, which belong to the dictation's end.
fn settings_for_fragment(mut settings: AppSettings) -> AppSettings {
    settings.append_trailing_space = false;
    settings.auto_submit = false;
    settings.clipboard_handling = ClipboardHandling::DontModify;
    settings
}

pub(crate) fn paste_fragment(
    text: String,
    app_handle: AppHandle,
    session: u64,
    settings: AppSettings,
) -> Result<PasteOutcome, String> {
    let settings = settings_for_fragment(settings);
    paste_with(
        text,
        app_handle,
        settings,
        Some(crate::paste_target::guard_for_session(session)),
    )
}

pub(crate) fn paste_deferred(
    text: String,
    app_handle: AppHandle,
    guard: Option<PasteGuard>,
) -> Result<PasteOutcome, String> {
    let mut settings = get_settings(&app_handle);
    if settings.paste_method == PasteMethod::None {
        return Err("Cannot insert deferred text while paste method is disabled".into());
    }
    settings.auto_submit = false;
    paste_with(text, app_handle, settings, guard)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamFinalization {
    None,
    TrailingSpace,
    SubmitOnly,
}

fn stream_finalization(settings: &AppSettings) -> StreamFinalization {
    if !matches!(
        settings.paste_method,
        PasteMethod::Direct
            | PasteMethod::CtrlV
            | PasteMethod::CtrlShiftV
            | PasteMethod::ShiftInsert
    ) {
        return StreamFinalization::None;
    }
    if settings.append_trailing_space {
        StreamFinalization::TrailingSpace
    } else if settings.auto_submit {
        StreamFinalization::SubmitOnly
    } else {
        StreamFinalization::None
    }
}

/// Completes terminal-only behavior when incremental paste already delivered
/// the whole transcript.
pub(crate) fn finish_stream_for_session(
    app_handle: AppHandle,
    session: u64,
    mut settings: AppSettings,
) -> Result<PasteOutcome, String> {
    match stream_finalization(&settings) {
        StreamFinalization::None => return Ok(PasteOutcome::Pasted),
        StreamFinalization::TrailingSpace => {
            settings.append_trailing_space = false;
            return paste_with(
                " ".to_string(),
                app_handle,
                settings,
                Some(crate::paste_target::guard_for_session(session)),
            );
        }
        StreamFinalization::SubmitOnly => {}
    }

    let _paste = lock_paste();
    let guard = crate::paste_target::guard_for_session(session);
    if !guard.matches() {
        return Ok(PasteOutcome::Diverted);
    }
    if crate::utils::foreground_window_is_elevated() {
        return Ok(PasteOutcome::Blocked);
    }
    with_enigo(&app_handle, move |enigo| {
        if !guard.matches() {
            return Ok(PasteOutcome::Diverted);
        }
        send_return_key(enigo, settings.auto_submit_key)?;
        Ok(PasteOutcome::Pasted)
    })
}

fn paste_with(
    text: String,
    app_handle: AppHandle,
    settings: AppSettings,
    guard: Option<PasteGuard>,
) -> Result<PasteOutcome, String> {
    let _paste = lock_paste();

    if guard.as_ref().is_some_and(|guard| !guard.matches()) {
        return Ok(PasteOutcome::Diverted);
    }

    // Windows drops the keystrokes Handy sends to an elevated window and may
    // not say so, so ask before pasting instead of trusting the result. The
    // paste still runs as usual; only what Handy reports changes.
    let blocked =
        sends_keys(settings.paste_method) && crate::utils::foreground_window_is_elevated();
    let result = paste_as_configured(text, app_handle, settings, guard);
    if !blocked {
        return result.map(|delivery| match delivery {
            PasteDelivery::Pasted => PasteOutcome::Pasted,
            PasteDelivery::Diverted => PasteOutcome::Diverted,
            PasteDelivery::Unconfirmed => PasteOutcome::Unconfirmed,
        });
    }
    if let Err(e) = result.as_ref() {
        log::warn!("Paste into an elevated window failed: {e}");
    }
    Ok(match result? {
        PasteDelivery::Pasted | PasteDelivery::Unconfirmed => PasteOutcome::Blocked,
        PasteDelivery::Diverted => PasteOutcome::Diverted,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PasteDelivery {
    Pasted,
    Diverted,
    Unconfirmed,
}

fn paste_as_configured(
    text: String,
    app_handle: AppHandle,
    settings: AppSettings,
    guard: Option<PasteGuard>,
) -> Result<PasteDelivery, String> {
    let paste_method = settings.paste_method;
    let paste_delay_ms = settings.paste_delay_ms;
    let paste_delay_after_ms = settings.paste_delay_after_ms;

    // Append trailing space if setting is enabled
    let text = if settings.append_trailing_space {
        format!("{} ", text)
    } else {
        text
    };

    info!(
        "Using paste method: {:?}, delay before: {}ms, delay after: {}ms",
        paste_method, paste_delay_ms, paste_delay_after_ms
    );

    // Perform the paste operation
    match paste_method {
        PasteMethod::None => {
            info!("PasteMethod::None selected - skipping paste action");
        }
        PasteMethod::Direct => {
            let delivery = paste_direct(
                &text,
                &app_handle,
                guard.clone(),
                #[cfg(target_os = "linux")]
                settings.typing_tool,
            )?;
            if delivery != PasteDelivery::Pasted {
                return Ok(delivery);
            }
        }
        PasteMethod::CtrlV | PasteMethod::CtrlShiftV | PasteMethod::ShiftInsert => {
            // Windows uses receipt-sequenced paste unconditionally so a default
            // build cannot restore over an unconsumed transcript. macOS retains
            // the debug-gated setting. On Windows the transaction additionally
            // waits for target-specific UIA confirmation before restore.
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if use_reliable_paste(settings.reliable_paste, cfg!(target_os = "windows")) {
                // Runs entirely on the main thread, as it requires.
                let (text, app) = (text.clone(), app_handle.clone());
                let (auto_submit, auto_submit_key, clipboard_handling) = (
                    settings.auto_submit,
                    settings.auto_submit_key,
                    settings.clipboard_handling,
                );
                let reliable_guard = guard.clone();
                let reliable_result = with_enigo(&app_handle, move |enigo| {
                    if reliable_guard
                        .as_ref()
                        .is_some_and(|guard| !guard.matches())
                    {
                        return Ok(crate::paste_tx::ReliablePasteStart::Complete(
                            crate::paste_tx::ReliablePasteAttempt::Diverted,
                        ));
                    }
                    let confirmation = reliable_guard
                        .as_ref()
                        .and_then(|guard| guard.prepare_confirmation(&text));
                    crate::paste_tx::try_reliable_paste(
                        &text,
                        &app,
                        &paste_method,
                        enigo,
                        crate::paste_tx::ReliablePasteOptions {
                            auto_submit,
                            auto_submit_key,
                            clipboard_handling,
                            expected_clipboard_sequence: reliable_guard
                                .as_ref()
                                .and_then(PasteGuard::expected_clipboard_sequence),
                            confirmation,
                            guard: reliable_guard,
                        },
                    )
                });
                let attempt = match reliable_result {
                    Ok(crate::paste_tx::ReliablePasteStart::Complete(attempt)) => Some(attempt),
                    Ok(crate::paste_tx::ReliablePasteStart::Waiting(completion)) => {
                        match completion
                            .recv_timeout(crate::paste_tx::RESTORE_TIMEOUT + Duration::from_secs(1))
                        {
                            Ok(attempt) => Some(attempt),
                            Err(error) => {
                                log::error!(
                                    "Reliable paste confirmation ended unexpectedly: {error}"
                                );
                                Some(crate::paste_tx::ReliablePasteAttempt::Unconfirmed)
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "Reliable paste unavailable ({e}); falling back to legacy paste"
                        );
                        None
                    }
                };
                if let Some(attempt) = attempt {
                    match attempt {
                        crate::paste_tx::ReliablePasteAttempt::Sent => {
                            #[cfg(target_os = "windows")]
                            if auto_submit {
                                if guard.as_ref().is_some_and(|guard| !guard.matches()) {
                                    log::warn!(
                                        "Paste confirmed but target moved before auto-submit"
                                    );
                                } else if let Err(error) = with_enigo(&app_handle, move |enigo| {
                                    send_return_key(enigo, auto_submit_key)
                                }) {
                                    log::warn!("Paste confirmed but auto-submit failed: {error}");
                                }
                            }
                            return Ok(PasteDelivery::Pasted);
                        }
                        crate::paste_tx::ReliablePasteAttempt::Diverted => {
                            return Ok(PasteDelivery::Diverted)
                        }
                        crate::paste_tx::ReliablePasteAttempt::InjectionFailed => {
                            return Ok(PasteDelivery::Unconfirmed)
                        }
                        crate::paste_tx::ReliablePasteAttempt::Unconfirmed => {
                            return Ok(PasteDelivery::Unconfirmed)
                        }
                    }
                }
            }
            let delivery = paste_via_clipboard(
                &text,
                &app_handle,
                &paste_method,
                paste_delay_ms,
                paste_delay_after_ms,
                guard.as_ref(),
            )?;
            if delivery == PasteDelivery::Diverted {
                return Ok(delivery);
            }
        }
        PasteMethod::ExternalScript => {
            let script_path = settings
                .external_script_path
                .as_ref()
                .filter(|p| !p.is_empty())
                .ok_or("External script path is not configured")?;
            paste_via_external_script(&text, script_path)?;
        }
    }

    if should_send_auto_submit(settings.auto_submit, paste_method) {
        std::thread::sleep(Duration::from_millis(50));
        if guard.as_ref().is_some_and(|guard| !guard.matches()) {
            return Ok(PasteDelivery::Pasted);
        }
        let auto_submit_key = settings.auto_submit_key;
        if let Err(error) = with_enigo(&app_handle, move |enigo| {
            send_return_key(enigo, auto_submit_key)
        }) {
            log::warn!("Paste succeeded, but auto-submit failed: {error}");
        }
    }

    // After pasting, optionally copy to clipboard based on settings
    if settings.clipboard_handling == ClipboardHandling::CopyToClipboard {
        write_text_to_clipboard(&app_handle, &text)?;
    }

    Ok(PasteDelivery::Pasted)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_os = "windows"))]
    use std::cell::Cell;

    #[cfg(target_os = "linux")]
    const YDOTOOL_0_1_8_HELP: &str = r#"
Usage: key [--delay <ms>] [--key-delay <ms>] [--repeat <times>] [--repeat-delay <ms>] <key sequence> ...
Each key sequence can be any number of modifiers and keys, separated by plus (+)
For example: alt+r Alt+F4 CTRL+alt+f3 aLT+1+2+3 ctrl+Backspace
"#;

    #[cfg(target_os = "linux")]
    const YDOTOOL_1_0_4_HELP: &str = r#"
Usage: key [OPTION]... [KEYCODES]...
Since there's no way to know how many keyboard layouts are there in the world,
we're using raw keycodes now.
Syntax: <keycode>:<pressed>
e.g. 28:1 28:0 means pressing on the Enter button on a standard US keyboard.
"#;

    #[cfg(target_os = "linux")]
    #[test]
    fn classifies_ydotool_0_1_8_symbolic_help() {
        assert_eq!(
            classify_ydotool_key_syntax(YDOTOOL_0_1_8_HELP),
            Some(YdotoolKeySyntax::Symbolic)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn classifies_ydotool_1_0_4_raw_keycode_help() {
        assert_eq!(
            classify_ydotool_key_syntax(YDOTOOL_1_0_4_HELP),
            Some(YdotoolKeySyntax::RawKeycodes)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unknown_ydotool_help_falls_back_to_raw_keycodes() {
        let syntax = classify_ydotool_key_syntax("unrecognized help output")
            .unwrap_or(YDOTOOL_UNKNOWN_HELP_FALLBACK);

        assert_eq!(syntax, YdotoolKeySyntax::RawKeycodes);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn generates_symbolic_ydotool_arguments_for_all_paste_methods() {
        assert_eq!(
            ydotool_key_args(&PasteMethod::CtrlV, YdotoolKeySyntax::Symbolic).unwrap(),
            ["key", "ctrl+v"]
        );
        assert_eq!(
            ydotool_key_args(&PasteMethod::CtrlShiftV, YdotoolKeySyntax::Symbolic).unwrap(),
            ["key", "ctrl+shift+v"]
        );
        assert_eq!(
            ydotool_key_args(&PasteMethod::ShiftInsert, YdotoolKeySyntax::Symbolic).unwrap(),
            ["key", "shift+insert"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn generates_raw_ydotool_arguments_for_all_paste_methods() {
        assert_eq!(
            ydotool_key_args(&PasteMethod::CtrlV, YdotoolKeySyntax::RawKeycodes).unwrap(),
            ["key", "29:1", "47:1", "47:0", "29:0"]
        );
        assert_eq!(
            ydotool_key_args(&PasteMethod::CtrlShiftV, YdotoolKeySyntax::RawKeycodes).unwrap(),
            ["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]
        );
        assert_eq!(
            ydotool_key_args(&PasteMethod::ShiftInsert, YdotoolKeySyntax::RawKeycodes).unwrap(),
            ["key", "42:1", "110:1", "110:0", "42:0"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dotool_script_types_single_line_text_unchanged() {
        assert_eq!(dotool_type_script("hello world"), "type hello world\n");
        assert_eq!(dotool_type_script(" indented"), "type  indented\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dotool_script_does_not_run_lines_of_text_as_commands() {
        // dotool reads one command per line; text after a line break must still
        // be typed, not executed as `key`/`click` commands.
        assert_eq!(
            dotool_type_script("first line\nkey super+l\r\nclick left\n"),
            "type first line\nkey enter\ntype key super+l\nkey enter\ntype click left\nkey enter\n"
        );
    }

    #[test]
    fn auto_submit_requires_setting_enabled() {
        assert!(!should_send_auto_submit(false, PasteMethod::CtrlV));
        assert!(!should_send_auto_submit(false, PasteMethod::Direct));
    }

    #[test]
    fn auto_submit_skips_none_paste_method() {
        assert!(!should_send_auto_submit(true, PasteMethod::None));
    }

    #[test]
    fn auto_submit_runs_for_active_paste_methods() {
        assert!(should_send_auto_submit(true, PasteMethod::CtrlV));
        assert!(should_send_auto_submit(true, PasteMethod::Direct));
        assert!(should_send_auto_submit(true, PasteMethod::CtrlShiftV));
        assert!(should_send_auto_submit(true, PasteMethod::ShiftInsert));
    }

    #[test]
    fn windows_default_always_uses_observable_paste() {
        assert!(use_reliable_paste(false, true));
        assert!(!use_reliable_paste(false, false));
        assert!(use_reliable_paste(true, false));
    }

    #[test]
    fn fully_streamed_text_finishes_trailing_space_and_submit_once() {
        let settings = || AppSettings {
            paste_method: PasteMethod::CtrlV,
            append_trailing_space: true,
            auto_submit: true,
            ..Default::default()
        };
        assert_eq!(
            stream_finalization(&settings()),
            StreamFinalization::TrailingSpace
        );

        let mut no_space = settings();
        no_space.append_trailing_space = false;
        assert_eq!(
            stream_finalization(&no_space),
            StreamFinalization::SubmitOnly
        );

        let mut no_terminal_behavior = no_space;
        no_terminal_behavior.auto_submit = false;
        assert_eq!(
            stream_finalization(&no_terminal_behavior),
            StreamFinalization::None
        );
    }

    #[test]
    fn unsupported_methods_disable_incremental_terminal_actions() {
        let mut settings = AppSettings::default();
        settings.append_trailing_space = true;
        settings.auto_submit = true;
        for method in [PasteMethod::None, PasteMethod::ExternalScript] {
            settings.paste_method = method;
            assert_eq!(stream_finalization(&settings), StreamFinalization::None);
        }
    }

    #[test]
    fn fragment_never_uses_copy_to_clipboard_mode() {
        let mut settings = AppSettings::default();
        settings.clipboard_handling = ClipboardHandling::CopyToClipboard;
        settings.append_trailing_space = true;
        settings.auto_submit = true;

        let fragment = settings_for_fragment(settings);
        assert_eq!(fragment.clipboard_handling, ClipboardHandling::DontModify);
        assert!(!fragment.append_trailing_space);
        assert!(!fragment.auto_submit);
    }

    #[test]
    fn a_new_clipboard_copy_blocks_conditional_rewrite() {
        assert!(clipboard_sequence_unchanged(41, 41));
        assert!(!clipboard_sequence_unchanged(41, 42));
    }

    #[test]
    fn session_gate_holds_replacement_until_clipboard_operation_finishes() {
        let active_session = Arc::new(Mutex::new(7));
        let guard_session = Arc::clone(&active_session);
        let guard = PasteGuard::new(|| true, |_| None).with_session_gate(move |operation| {
            let active = guard_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            operation(*active == 7);
        });

        let (replacement_started_tx, replacement_started_rx) = mpsc::channel();
        let (replacement_done_tx, replacement_done_rx) = mpsc::channel();
        let replacement_session = Arc::clone(&active_session);
        let replacement = std::thread::spawn(move || {
            replacement_started_tx.send(()).unwrap();
            *replacement_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = 8;
            replacement_done_tx.send(()).unwrap();
        });

        guard.with_session_status(|session_current| {
            assert!(session_current);
            replacement_started_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("replacement thread should attempt its state swap");
            assert!(
                replacement_done_rx.try_recv().is_err(),
                "session replacement must remain blocked while clipboard settlement runs"
            );
        });

        replacement
            .join()
            .expect("session replacement thread should finish");
        replacement_done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("replacement should finish after the clipboard operation");
        assert_eq!(
            *active_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            8
        );
    }

    #[test]
    fn recording_baseline_capture_fails_fast_while_a_paste_is_active() {
        let active = lock_paste();
        assert!(try_lock_paste().is_none());
        drop(active);
        assert!(try_lock_paste().is_some());
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "mutates the interactive Windows clipboard; run only in an isolated desktop test"]
    fn win32_clipboard_write_uses_owner_and_atomic_sequence_guard() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;

        static CLIPBOARD_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _guard = CLIPBOARD_TEST_LOCK.lock().unwrap();
        let owner = create_test_clipboard_owner();
        unsafe {
            let first = replace_unicode_clipboard_for_test(owner, "TRANSCRIPT", None)
                .expect("publish transcript")
                .expect("unconditional publish has sequence");
            assert_eq!(
                read_unicode_clipboard(owner).expect("read transcript"),
                "TRANSCRIPT"
            );

            let replacement =
                replace_unicode_clipboard_for_test(owner, "TRANSCRIPT RETAINED", Some(first))
                    .expect("conditional publish")
                    .expect("same sequence permits publication");
            assert_eq!(
                read_unicode_clipboard(owner).expect("read retained transcript"),
                "TRANSCRIPT RETAINED"
            );

            let _user_copy = replace_unicode_clipboard_for_test(owner, "USER COPY", None)
                .expect("publish user copy")
                .expect("user publish has sequence");
            assert_eq!(
                replace_unicode_clipboard_for_test(owner, "TRANSCRIPT", Some(replacement),)
                    .expect("conditional stale write"),
                None
            );
            assert_eq!(
                read_unicode_clipboard(owner).expect("read user copy"),
                "USER COPY"
            );

            let invalid = HWND(1usize as *mut std::ffi::c_void);
            assert!(replace_unicode_clipboard_for_test(invalid, "MUST NOT CLEAR", None).is_err());
            assert_eq!(
                read_unicode_clipboard(owner).expect("read after failed owner"),
                "USER COPY"
            );
            let _ = DestroyWindow(owner);
        }
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn clipboard_is_restored_before_key_injection_error_is_returned() {
        let restored = Cell::new(false);
        let result = finish_clipboard_paste(Err("input failed".into()), 0, || {
            restored.set(true);
        });

        assert_eq!(result.unwrap_err(), "input failed");
        assert!(restored.get());
    }

    #[cfg(unix)]
    #[test]
    fn external_script_does_not_wait_for_inherited_stdio() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::thread;

        let script_path = std::env::temp_dir().join(format!(
            "handy-external-script-{}-{}.sh",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after UNIX_EPOCH")
                .as_nanos()
        ));
        fs::write(&script_path, "#!/bin/sh\nsleep 3 &\nexit 0\n").expect("write external script");
        let mut permissions = fs::metadata(&script_path)
            .expect("read external script metadata")
            .permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&script_path, permissions).expect("make external script executable");

        let (sender, receiver) = mpsc::channel();
        let script_path_for_thread = script_path.clone();
        thread::spawn(move || {
            let result =
                paste_via_external_script("test", script_path_for_thread.to_str().unwrap());
            sender.send(result).expect("send script result");
        });

        let result = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("external script should return without waiting for its child");
        fs::remove_file(script_path).expect("remove external script");
        assert!(result.is_ok());
    }
}
