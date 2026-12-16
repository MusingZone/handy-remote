//! Windows reliable paste.
//!
//! Publishes the transcript as a *delayed-render* clipboard format
//! (`SetClipboardData(CF_UNICODETEXT, NULL)`) owned by a hidden message-only
//! window. Windows sends the owner `WM_RENDERFORMAT` when a consumer actually
//! requests the data — that message is the read receipt. The previous
//! clipboard contents (snapshotted with full format fidelity) are restored
//! once receipts go quiet (see `paste_tx::evaluate`), guarded by the clipboard
//! sequence number so we never clobber a newer user copy.
//!
//! Threading: clipboard ownership and delayed rendering are per-thread and
//! need a message pump, so the whole transaction lives on a dedicated worker
//! thread. The calling thread only sends the paste chord once the worker
//! signals the transcript is published, then returns; the wait, guarded
//! restore and auto-submit all finish on the worker.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{mpsc::Sender, Arc, Mutex, Once};
use std::thread;
use std::time::Instant;

use log::{error, info, warn};
use tauri::Manager;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    SetLastError, ERROR_SUCCESS, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};

use super::{
    clipboard_settlement, evaluate, reliable_attempt, send_chord, target_delivery_confirmed,
    ClipboardSettlement, ReliablePasteAttempt, ReliablePasteOptions, ReliablePasteStart, TxState,
    WaitDecision,
};
use crate::clipboard::send_return_key;
use crate::input::EnigoState;
use crate::settings::{AutoSubmitKey, ClipboardHandling, PasteMethod};
use windows::Win32::Foundation::GlobalFree;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardOwner,
    GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{
    CF_BITMAP, CF_DSPBITMAP, CF_DSPENHMETAFILE, CF_DSPMETAFILEPICT, CF_DSPTEXT, CF_ENHMETAFILE,
    CF_OWNERDISPLAY, CF_PALETTE, CF_UNICODETEXT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CopyImage, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW,
    GDI_IMAGE_TYPE, GWLP_USERDATA, HWND_MESSAGE, IMAGE_FLAGS, MSG, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_DESTROYCLIPBOARD, WM_RENDERALLFORMATS, WM_RENDERFORMAT, WM_TIMER, WNDCLASSW,
};

const CLASS_NAME: PCWSTR = w!("HandyPasteTxWindow");
const TIMER_ID: usize = 1;
const TIMER_INTERVAL_MS: u32 = 25;
/// Skip clipboard formats larger than this when snapshotting.
const MAX_FORMAT_BYTES: usize = 64 * 1024 * 1024;

const IMAGE_BITMAP_TYPE: GDI_IMAGE_TYPE = GDI_IMAGE_TYPE(0);
const LR_CREATEDIBSECTION_FLAG: IMAGE_FLAGS = IMAGE_FLAGS(0x2000);

struct SavedFormat {
    format: u32,
    data: Vec<u8>,
}

pub(super) struct WinTxShared {
    state: Mutex<TxState>,
    text: String,
    snapshot: Mutex<Vec<SavedFormat>>,
    /// Copied HBITMAP (as raw usize), restored via SetClipboardData.
    saved_bitmap: Mutex<Option<usize>>,
    sequence: Mutex<u32>,
    app_handle: tauri::AppHandle,
    auto_submit: bool,
    auto_submit_key: AutoSubmitKey,
    /// ClipboardHandling::CopyToClipboard — settle by leaving the transcript
    /// on the clipboard as plain text instead of restoring the snapshot.
    preserve_transcript: bool,
    confirmation: Option<crate::clipboard::PasteConfirmation>,
    guard: Option<crate::clipboard::PasteGuard>,
    expected_clipboard_sequence: Option<u32>,
    completion: Mutex<Option<Sender<ReliablePasteAttempt>>>,
    owner: AtomicIsize,
}

/// The transaction currently holding the clipboard, if any. A new
/// transaction settles it before snapshotting (see `flush_pending`).
static PENDING: Mutex<Option<Arc<WinTxShared>>> = Mutex::new(None);

pub(super) fn transaction_active() -> bool {
    PENDING
        .lock()
        .map(|pending| pending.is_some())
        .unwrap_or(true)
}

fn complete(shared: &WinTxShared, attempt: ReliablePasteAttempt) {
    if let Ok(mut sender) = shared.completion.lock() {
        if let Some(sender) = sender.take() {
            let _ = sender.send(attempt);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn shared_ptr(hwnd: HWND) -> *const WinTxShared {
    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WinTxShared
}

fn clipboard_owner(shared: &WinTxShared) -> Option<HWND> {
    let raw = shared.owner.load(Ordering::Acquire);
    (raw != 0).then_some(HWND(raw as *mut std::ffi::c_void))
}

fn clipboard_transaction_matches(
    expected_sequence: u32,
    current_sequence: u32,
    expected_owner: HWND,
    current_owner: HWND,
) -> bool {
    expected_sequence == current_sequence && expected_owner == current_owner
}

unsafe fn clipboard_still_belongs_to_transaction(shared: &WinTxShared) -> bool {
    let Some(owner) = clipboard_owner(shared) else {
        return false;
    };
    if OpenClipboard(Some(owner)).is_err() {
        return false;
    }
    let matches = GetClipboardOwner().is_ok_and(|current_owner| {
        clipboard_transaction_matches(
            *shared.sequence.lock().unwrap(),
            GetClipboardSequenceNumber(),
            owner,
            current_owner,
        )
    });
    let _ = CloseClipboard();
    matches
}

/// Sends the auto-submit Enter. Uses `try_lock` because the paste caller may
/// currently hold the enigo lock while waiting for this worker.
fn send_auto_submit(shared: &WinTxShared) {
    {
        let mut st = match shared.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        if st.auto_submit_sent {
            return;
        }
        st.auto_submit_sent = true;
    }
    if let Some(enigo_state) = shared.app_handle.try_state::<EnigoState>() {
        match enigo_state.0.try_lock() {
            Ok(mut enigo) => {
                let _ = send_return_key(&mut enigo, shared.auto_submit_key);
            }
            Err(_) => warn!("[reliable-paste] skipping auto-submit: input state busy"),
        }
    }
}

/// Renders the promised transcript into the clipboard, which must already be
/// open: the system opens it on our behalf for WM_RENDERFORMAT; every other
/// caller has to wrap this in OpenClipboard/CloseClipboard itself.
unsafe fn render_text(shared: &WinTxShared) {
    let wide_text: Vec<u16> = shared
        .text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, wide_text.len() * 2) else {
        return;
    };
    let ptr = GlobalLock(hg) as *mut u16;
    if ptr.is_null() {
        let _ = GlobalFree(Some(hg));
        return;
    }
    std::ptr::copy_nonoverlapping(wide_text.as_ptr(), ptr, wide_text.len());
    let _ = GlobalUnlock(hg);
    if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hg.0))).is_err() {
        let _ = GlobalFree(Some(hg));
    }
}

unsafe extern "system" fn paste_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let shared = shared_ptr(hwnd);
    match msg {
        WM_RENDERFORMAT => {
            if !shared.is_null() {
                let shared = &*shared;
                if let Ok(mut st) = shared.state.lock() {
                    st.record_receipt(Instant::now());
                }
                if wparam.0 as u32 == CF_UNICODETEXT.0 as u32 {
                    render_text(shared);
                }
            }
            LRESULT(0)
        }
        WM_RENDERALLFORMATS => {
            // Sent when the window is destroyed while an unrendered promise is
            // still on the clipboard — not a consumer read, so no receipt.
            // Unlike WM_RENDERFORMAT the system does not open the clipboard on
            // our behalf here: open it and confirm we still own it first.
            if !shared.is_null() {
                let shared = &*shared;
                if OpenClipboard(Some(hwnd)).is_ok() {
                    if GetClipboardOwner()
                        .map(|owner| owner == hwnd)
                        .unwrap_or(false)
                    {
                        render_text(shared);
                    }
                    let _ = CloseClipboard();
                }
            }
            LRESULT(0)
        }
        WM_DESTROYCLIPBOARD => {
            if !shared.is_null() {
                if let Ok(mut st) = (&*shared).state.lock() {
                    st.ownership_lost = true;
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if !shared.is_null() {
                on_timer(hwnd, &*shared);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn ensure_window_class(hinstance: HINSTANCE) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(paste_wnd_proc),
            hInstance: hinstance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        unsafe {
            RegisterClassW(&wc);
        }
    });
}

/// If a previous transaction is still holding the clipboard, settle it now so
/// the snapshot below captures the user's original clipboard content. The
/// previous worker observes `cancelled` on its next timer tick and tears down
/// without restoring.
fn flush_pending() {
    let previous = match PENDING.lock() {
        Ok(mut slot) => slot.take(),
        Err(_) => None,
    };
    let Some(previous) = previous else {
        return;
    };
    let (receipt, guard_failed, ownership_lost) = {
        let mut st = match previous.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        st.cancelled = true;
        (
            st.any_receipt_after_injection(),
            st.guard_failed,
            st.ownership_lost,
        )
    };
    let target_confirmed = target_delivery_confirmed(
        receipt,
        previous
            .confirmation
            .as_ref()
            .map(|confirmation| confirmation()),
    );
    if previous.auto_submit && target_confirmed {
        if previous
            .guard
            .as_ref()
            .is_some_and(|guard| !guard.matches())
        {
            warn!("[reliable-paste] skipping auto-submit: paste target moved");
        } else {
            send_auto_submit(&previous);
        }
    }
    let mut session_current = true;
    let mut action = ClipboardSettlement::LeaveExternalChange;
    let mut settled = false;
    let mut settle = |current: bool| {
        session_current = current;
        action = if previous.preserve_transcript && current {
            ClipboardSettlement::KeepTranscript
        } else {
            clipboard_settlement(
                current,
                ownership_lost,
                false,
                guard_failed,
                target_confirmed,
            )
        };
        settled = action != ClipboardSettlement::LeaveExternalChange
            && unsafe {
                settle_clipboard_if_unchanged(
                    &previous,
                    action == ClipboardSettlement::KeepTranscript,
                )
            };
    };
    if let Some(guard) = previous.guard.as_ref() {
        guard.with_session_status(&mut settle);
    } else {
        settle(true);
    }
    if action == ClipboardSettlement::KeepTranscript && !guard_failed && !target_confirmed {
        crate::notices::raise_without_overlay(
            &previous.app_handle,
            crate::notices::Notice::new(
                crate::notices::NoticeCode::PasteFailed,
                crate::notices::NoticeSource::Dictation,
            ),
        );
    }
    complete(
        &previous,
        reliable_attempt(
            ownership_lost || !settled,
            false,
            guard_failed || !session_current,
            target_confirmed,
        ),
    );
}

/// Settle-time clipboard handling once we know we still own the clipboard:
/// restore the snapshot, or — for ClipboardHandling::CopyToClipboard — replace
/// the concealed promise with plain transcript text, so clipboard history and
/// managers record it and it survives this transaction's window going away.
unsafe fn settle_clipboard_if_unchanged(shared: &WinTxShared, preserve_transcript: bool) -> bool {
    let Some(owner) = clipboard_owner(shared) else {
        warn!("[reliable-paste] transaction window unavailable while keeping transcript");
        return false;
    };
    if OpenClipboard(Some(owner)).is_err() {
        warn!("[reliable-paste] could not open clipboard to settle transaction");
        return false;
    }
    if GetClipboardSequenceNumber() != *shared.sequence.lock().unwrap() {
        let _ = CloseClipboard();
        info!("[reliable-paste] clipboard changed externally; leaving it untouched");
        return false;
    }
    if let Err(error) = EmptyClipboard() {
        let _ = CloseClipboard();
        warn!("[reliable-paste] could not empty clipboard to settle transaction: {error}");
        return false;
    }
    if preserve_transcript {
        render_text(shared);
    } else {
        restore_snapshot_open(shared);
    }
    let _ = CloseClipboard();
    if preserve_transcript {
        info!("[reliable-paste] left transcript on clipboard as plain text");
    } else {
        info!("[reliable-paste] restored previous clipboard");
    }
    true
}

/// Restores the snapshotted clipboard contents. Safe to call from any thread.
unsafe fn restore_snapshot_open(shared: &WinTxShared) {
    if let Ok(formats) = shared.snapshot.lock() {
        for saved in formats.iter() {
            if saved.data.is_empty() {
                continue;
            }
            let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, saved.data.len()) else {
                continue;
            };
            let ptr = GlobalLock(hg) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(Some(hg));
                continue;
            }
            std::ptr::copy_nonoverlapping(saved.data.as_ptr(), ptr, saved.data.len());
            let _ = GlobalUnlock(hg);
            // SetClipboardData takes ownership of the handle on success.
            if SetClipboardData(saved.format, Some(HANDLE(hg.0))).is_err() {
                let _ = GlobalFree(Some(hg));
            }
        }
    }
    if let Ok(mut bitmap) = shared.saved_bitmap.lock() {
        if let Some(raw) = bitmap.take() {
            let _ = SetClipboardData(CF_BITMAP.0 as u32, Some(HANDLE(raw as *mut _)));
        }
    }
}

unsafe fn snapshot_clipboard(hwnd: HWND, shared: &WinTxShared) -> Result<u32, String> {
    OpenClipboard(Some(hwnd)).map_err(|e| format!("OpenClipboard failed: {e}"))?;
    let mut formats = Vec::new();
    let mut format = 0u32;
    loop {
        format = EnumClipboardFormats(format);
        if format == 0 {
            break;
        }
        if format == CF_BITMAP.0 as u32 {
            // GDI object, not global memory: duplicate the handle instead.
            if let Ok(handle) = GetClipboardData(CF_BITMAP.0 as u32) {
                if let Ok(copy) =
                    CopyImage(handle, IMAGE_BITMAP_TYPE, 0, 0, LR_CREATEDIBSECTION_FLAG)
                {
                    if let Ok(mut slot) = shared.saved_bitmap.lock() {
                        *slot = Some(copy.0 as usize);
                    }
                }
            }
            continue;
        }
        // Formats whose handles are not plain global memory cannot be
        // byte-copied; skipping them matches what the legacy path restored.
        if format == CF_ENHMETAFILE.0 as u32
            || format == CF_DSPENHMETAFILE.0 as u32
            || format == CF_DSPBITMAP.0 as u32
            || format == CF_DSPMETAFILEPICT.0 as u32
            || format == CF_DSPTEXT.0 as u32
            || format == CF_OWNERDISPLAY.0 as u32
            || format == CF_PALETTE.0 as u32
        {
            continue;
        }
        if let Ok(handle) = GetClipboardData(format) {
            let hg = HGLOBAL(handle.0);
            let size = GlobalSize(hg);
            if size == 0 || size > MAX_FORMAT_BYTES {
                continue;
            }
            let ptr = GlobalLock(hg) as *const u8;
            if ptr.is_null() {
                continue;
            }
            let data = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(hg);
            formats.push(SavedFormat { format, data });
        }
    }
    let sequence = GetClipboardSequenceNumber();
    let _ = CloseClipboard();
    if let Ok(mut slot) = shared.snapshot.lock() {
        *slot = formats;
    }
    Ok(sequence)
}

/// Publishes the transcript as a delayed-render promise plus clipboard
/// history / cloud / monitoring opt-out markers (the same formats Chrome uses
/// for Incognito copies). Returns the new clipboard sequence number.
const CLIPBOARD_CHANGED_BEFORE_PUBLISH: &str = "CLIPBOARD_CHANGED_BEFORE_PUBLISH";

unsafe fn publish(
    hwnd: HWND,
    shared: &WinTxShared,
    expected_sequence: Option<u32>,
) -> Result<u32, String> {
    OpenClipboard(Some(hwnd)).map_err(|e| format!("OpenClipboard failed: {e}"))?;
    if expected_sequence.is_some_and(|expected| expected != GetClipboardSequenceNumber()) {
        let _ = CloseClipboard();
        return Err(CLIPBOARD_CHANGED_BEFORE_PUBLISH.to_string());
    }
    let published = publish_formats();
    if published.is_err() && EmptyClipboard().is_ok() {
        restore_snapshot_open(shared);
    }
    let closed = CloseClipboard();
    published?;
    closed.map_err(|e| format!("CloseClipboard failed: {e}"))?;
    Ok(GetClipboardSequenceNumber())
}

/// Everything `publish` does while the clipboard is open, split out so
/// `publish` closes the clipboard on every path — bailing out while holding it
/// open (and possibly already emptied) would strand the clipboard and leave
/// the legacy fallback snapshotting nothing.
unsafe fn publish_formats() -> Result<(), String> {
    EmptyClipboard().map_err(|e| format!("EmptyClipboard failed: {e}"))?;

    for (name, value) in [
        ("ExcludeClipboardContentFromMonitorProcessing", 1u32),
        ("CanIncludeInClipboardHistory", 0u32),
        ("CanUploadToCloudClipboard", 0u32),
    ] {
        let name_wide = wide(name);
        let format = RegisterClipboardFormatW(PCWSTR(name_wide.as_ptr()));
        if format == 0 {
            continue;
        }
        if let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of::<u32>()) {
            let ptr = GlobalLock(hg) as *mut u32;
            if !ptr.is_null() {
                *ptr = value;
                let _ = GlobalUnlock(hg);
                if SetClipboardData(format, Some(HANDLE(hg.0))).is_err() {
                    let _ = GlobalFree(Some(hg));
                }
            } else {
                let _ = GlobalFree(Some(hg));
            }
        }
    }

    // NULL handle = delayed rendering: we are only asked for the data (via
    // WM_RENDERFORMAT) when a consumer actually reads it. SetClipboardData
    // returns the handle it was given, so for delayed rendering success is
    // also NULL and the windows crate reports it as an Err carrying
    // GetLastError(). Only a nonzero thread error is a real failure, and the
    // thread error must be cleared first so a stale value from an earlier
    // call can't masquerade as one.
    SetLastError(ERROR_SUCCESS);
    if let Err(e) = SetClipboardData(CF_UNICODETEXT.0 as u32, None) {
        if e.code().is_err() {
            return Err(format!("SetClipboardData failed: {e}"));
        }
    }
    Ok(())
}

fn on_timer(_hwnd: HWND, shared: &WinTxShared) {
    let now = Instant::now();
    let finish = {
        let mut st = match shared.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        if st.cancelled {
            true
        } else {
            match evaluate(&st, now) {
                WaitDecision::KeepWaiting => false,
                WaitDecision::Finish => {
                    st.cancelled = true;
                    true
                }
            }
        }
    };
    if !finish {
        return;
    }

    let (receipt, ownership_lost, injection_failed, guard_failed) = {
        let st = match shared.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        (
            st.any_receipt_after_injection(),
            st.ownership_lost,
            st.injection_failed,
            st.guard_failed,
        )
    };
    if ownership_lost {
        info!("[reliable-paste] settling: clipboard ownership lost");
    } else if receipt {
        info!("[reliable-paste] settling: reads went quiet");
    } else if injection_failed {
        info!("[reliable-paste] settling: chord injection failed, keeping transcript");
    } else {
        info!("[reliable-paste] settling: no confirmed read within timeout, keeping transcript");
    }

    // Auto-submit only once the target demonstrably read the transcript;
    // pressing Enter after an unconfirmed paste could submit stale content.
    let target_confirmed = target_delivery_confirmed(
        receipt,
        shared
            .confirmation
            .as_ref()
            .map(|confirmation| confirmation()),
    );
    if shared.auto_submit && target_confirmed {
        if shared.guard.as_ref().is_some_and(|guard| !guard.matches()) {
            warn!("[reliable-paste] skipping auto-submit: paste target moved");
        } else {
            send_auto_submit(shared);
        }
    }

    let mut session_current = true;
    let mut action = ClipboardSettlement::LeaveExternalChange;
    let mut settle = |current: bool| {
        session_current = current;
        action = if shared.preserve_transcript && current {
            ClipboardSettlement::KeepTranscript
        } else {
            clipboard_settlement(
                current,
                ownership_lost,
                injection_failed,
                guard_failed,
                target_confirmed,
            )
        };
        if !ownership_lost {
            let _settled = action != ClipboardSettlement::LeaveExternalChange
                && unsafe {
                    settle_clipboard_if_unchanged(
                        shared,
                        action == ClipboardSettlement::KeepTranscript,
                    )
                };
        }
    };
    if let Some(guard) = shared.guard.as_ref() {
        guard.with_session_status(&mut settle);
    } else {
        settle(true);
    }
    if action == ClipboardSettlement::KeepTranscript
        && !guard_failed
        && (!target_confirmed || injection_failed)
    {
        crate::notices::raise_without_overlay(
            &shared.app_handle,
            crate::notices::Notice::new(
                crate::notices::NoticeCode::PasteFailed,
                crate::notices::NoticeSource::Dictation,
            ),
        );
    }
    if ownership_lost {
        info!("[reliable-paste] clipboard changed externally; leaving it untouched");
    }

    complete(
        shared,
        reliable_attempt(
            ownership_lost,
            injection_failed,
            guard_failed || !session_current,
            target_confirmed,
        ),
    );

    if let Ok(mut slot) = PENDING.lock() {
        let is_us = slot
            .as_ref()
            .map(|pending| std::ptr::eq(Arc::as_ptr(pending), shared))
            .unwrap_or(false);
        if is_us {
            *slot = None;
        }
    }

    unsafe {
        PostQuitMessage(0);
    }
}

unsafe fn destroy_window_and_shared(hwnd: HWND) {
    let ptr = shared_ptr(hwnd);
    let _ = DestroyWindow(hwnd);
    if !ptr.is_null() {
        drop(Arc::from_raw(ptr));
    }
}

fn pump_thread(shared: Arc<WinTxShared>, ready: Sender<Result<(), String>>) {
    unsafe {
        // Settle any previous transaction first so the snapshot captures the
        // user's original clipboard, not the previous transcript.
        flush_pending();

        let hinstance = match GetModuleHandleW(PCWSTR::null()) {
            Ok(hmodule) => HINSTANCE(hmodule.0),
            Err(e) => {
                let _ = ready.send(Err(format!("GetModuleHandle failed: {e}")));
                return;
            }
        };
        ensure_window_class(hinstance);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS_NAME,
            w!("HandyPasteTx"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        ) {
            Ok(hwnd) => hwnd,
            Err(e) => {
                let _ = ready.send(Err(format!("CreateWindowEx failed: {e}")));
                return;
            }
        };
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            Arc::into_raw(shared.clone()) as *const _ as isize,
        );
        shared.owner.store(hwnd.0 as isize, Ordering::Release);

        let published = match snapshot_clipboard(hwnd, &shared) {
            Ok(snapshot_sequence) => {
                let expected_sequence = shared
                    .expected_clipboard_sequence
                    .or(Some(snapshot_sequence));
                match publish(hwnd, &shared, expected_sequence) {
                    Ok(sequence) => Ok(sequence),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        let sequence = match published {
            Ok(sequence) => sequence,
            Err(e) => {
                destroy_window_and_shared(hwnd);
                let _ = ready.send(Err(e));
                return;
            }
        };
        *shared.sequence.lock().unwrap() = sequence;
        shared.state.lock().unwrap().published_at = Instant::now();
        if let Ok(mut slot) = PENDING.lock() {
            *slot = Some(shared.clone());
        }
        let _ = SetTimer(Some(hwnd), TIMER_ID, TIMER_INTERVAL_MS, None);
        let _ = ready.send(Ok(()));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(hwnd), TIMER_ID);
        destroy_window_and_shared(hwnd);
    }
}

pub(super) fn run(
    text: &str,
    app_handle: &tauri::AppHandle,
    paste_method: &PasteMethod,
    enigo: &mut enigo::Enigo,
    options: ReliablePasteOptions,
) -> Result<ReliablePasteStart, String> {
    let ReliablePasteOptions {
        auto_submit: _auto_submit,
        auto_submit_key,
        clipboard_handling,
        expected_clipboard_sequence,
        confirmation,
        guard,
    } = options;
    if guard.as_ref().is_some_and(|guard| !guard.matches()) {
        return Ok(ReliablePasteStart::Complete(ReliablePasteAttempt::Diverted));
    }
    let (completion_tx, completion_rx) = std::sync::mpsc::channel();
    let shared = Arc::new(WinTxShared {
        state: Mutex::new(TxState::new()),
        text: text.to_string(),
        snapshot: Mutex::new(Vec::new()),
        saved_bitmap: Mutex::new(None),
        sequence: Mutex::new(0),
        app_handle: app_handle.clone(),
        auto_submit: false,
        auto_submit_key,
        preserve_transcript: clipboard_handling == ClipboardHandling::CopyToClipboard,
        confirmation,
        guard,
        expected_clipboard_sequence,
        completion: Mutex::new(Some(completion_tx)),
        owner: AtomicIsize::new(0),
    });

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let shared_for_pump = shared.clone();
    thread::spawn(move || pump_thread(shared_for_pump, ready_tx));

    // Wait until the transcript is actually published (or the worker reports
    // why it could not) before injecting the chord.
    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(e)) if e == CLIPBOARD_CHANGED_BEFORE_PUBLISH => {
            return Ok(ReliablePasteStart::Complete(ReliablePasteAttempt::Diverted))
        }
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("reliable paste worker died before publishing".to_string()),
    }
    info!("[reliable-paste] published transcript (delayed render)");

    // Mark injection *before* sending: enigo holds the chord for ~100ms and a
    // fast target may legitimately read while the chord is still held.
    shared.state.lock().unwrap().injected_at = Some(Instant::now());
    if shared.guard.as_ref().is_some_and(|guard| !guard.matches()) {
        let mut state = shared.state.lock().unwrap();
        state.injection_failed = true;
        state.guard_failed = true;
        warn!("[reliable-paste] paste target moved before chord; keeping transcript");
        return Ok(ReliablePasteStart::Complete(ReliablePasteAttempt::Diverted));
    }
    if !unsafe { clipboard_still_belongs_to_transaction(&shared) } {
        shared.state.lock().unwrap().ownership_lost = true;
        warn!("[reliable-paste] clipboard changed or was lost before chord; leaving the user's copy untouched");
        return Ok(ReliablePasteStart::Complete(
            ReliablePasteAttempt::Unconfirmed,
        ));
    }
    match send_chord(enigo, paste_method) {
        Ok(()) => {
            info!("[reliable-paste] paste chord sent ({paste_method:?})");
        }
        Err(e) => {
            // Keep the transaction alive: the worker restores the clipboard
            // after the short failed-injection timeout.
            shared.state.lock().unwrap().injection_failed = true;
            error!("[reliable-paste] failed to send paste chord: {e}");
        }
    }
    Ok(ReliablePasteStart::Waiting(completion_rx))
}

#[cfg(test)]
mod tests {
    use super::clipboard_transaction_matches;
    use windows::Win32::Foundation::HWND;

    #[test]
    fn clipboard_transaction_requires_both_sequence_and_owner() {
        let expected = HWND(10usize as *mut std::ffi::c_void);
        let other = HWND(20usize as *mut std::ffi::c_void);
        assert!(clipboard_transaction_matches(41, 41, expected, expected));
        assert!(!clipboard_transaction_matches(41, 42, expected, expected));
        assert!(!clipboard_transaction_matches(41, 41, expected, other));
    }
}
