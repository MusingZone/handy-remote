//! Receipt-sequenced clipboard paste.
//!
//! The legacy clipboard paste (`clipboard::paste_via_clipboard`) restores the
//! previous clipboard after a fixed delay. The paste keystroke is only
//! *enqueued* at that point — the target application reads the clipboard
//! whenever its event loop gets to it, so any fixed delay can lose the race
//! and the user gets their old clipboard pasted back (#502).
//!
//! This module instead publishes the transcript as a *lazy promise* and waits
//! for a read receipt plus target-specific UIA confirmation (Windows) before
//! restoring:
//!
//! - Windows: delayed rendering (`SetClipboardData(CF_UNICODETEXT, NULL)`),
//!   the owner window receives `WM_RENDERFORMAT` on read.
//! - macOS: `declareTypes:owner:` with an owner object, the pasteboard calls
//!   `pasteboard:provideDataForType:` on read.
//!
//! Three rules keep the receipt conservative:
//!
//! 1. Only receipts observed *after* the paste chord was injected count. A
//!    read before that is an eager third party (clipboard manager, antivirus)
//!    reacting to the clipboard change itself.
//! 2. A receipt is not proof that the intended target consumed the paste.
//!    On Windows, restoration additionally requires UIA text/value evidence
//!    that the target changed and contains the transcript. Without that
//!    observation, the clipboard text is retained and uncertainty is reported.
//! 3. Restoration only happens while we still own the clipboard
//!    (sequence number / changeCount unchanged, no ownership-lost event). If
//!    the user copied something else in the meantime, their action wins.
//!
//! The restore is additionally gated on a short quiet period after the *last*
//! receipt, because some applications read the clipboard several times per
//! paste (Chromium probes, then reads). A bounded timeout caps how long the
//! transcript may occupy the clipboard; the failure mode is always "the
//! transcript stays on the clipboard a bit longer", never "stale content gets
//! pasted".

// The shared transaction state is compiled on all platforms (for the unit
// tests), but only the macOS/Windows platform modules consume all of it.
#![cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]

use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

/// How long after the *last* observed read the transcript stays on the
/// clipboard before restoring. Covers applications that read the clipboard
/// several times per paste (e.g. Chromium probe-then-read).
pub(crate) const QUIET_PERIOD: Duration = Duration::from_millis(200);

/// Upper bound on how long a paste waits for target confirmation. A receipt is
/// not itself target proof; without a target-specific confirmation the
/// transcript stays on the clipboard instead of being restored away.
pub(crate) const RESTORE_TIMEOUT: Duration = Duration::from_secs(8);

/// When the chord could not be injected at all, no legitimate receipt can
/// arrive, so restore quickly instead of waiting out the full timeout.
pub(crate) const FAILED_INJECTION_TIMEOUT: Duration = Duration::from_millis(500);

/// Shared, cross-thread record of one paste transaction.
#[derive(Debug)]
pub(crate) struct TxState {
    /// When the transcript was published to the clipboard.
    pub published_at: Instant,
    /// When the paste chord was injected. Only receipts *after* this count as
    /// evidence the target read the transcript — earlier reads are eager third
    /// parties reacting to the clipboard change itself.
    pub injected_at: Option<Instant>,
    /// The chord could not be sent; short-circuit the wait.
    pub injection_failed: bool,
    /// The target moved before or during the guarded injection. The caller
    /// handles this as a diversion, not as an asynchronous paste failure.
    pub guard_failed: bool,
    /// Times at which a consumer requested the clipboard data.
    pub receipts: Vec<Instant>,
    /// Someone else took clipboard ownership (user copied elsewhere, ...).
    pub ownership_lost: bool,
    /// A newer paste transaction settled this one early (see flush logic in
    /// the platform modules).
    pub cancelled: bool,
    /// The post-paste Enter (auto-submit) has been sent for this transaction.
    /// (Read on Windows; the macOS path settles via `MacPending::settled`.)
    #[allow(dead_code)]
    pub auto_submit_sent: bool,
    /// First post-injection receipt has been logged.
    pub logged_receipt: bool,
}

impl TxState {
    pub fn new() -> Self {
        Self {
            published_at: Instant::now(),
            injected_at: None,
            injection_failed: false,
            guard_failed: false,
            receipts: Vec::new(),
            ownership_lost: false,
            cancelled: false,
            auto_submit_sent: false,
            logged_receipt: false,
        }
    }

    /// Records a read receipt, logging the first one that counts as evidence.
    pub fn record_receipt(&mut self, at: Instant) {
        self.receipts.push(at);
        if !self.logged_receipt {
            if let Some(injected) = self.injected_at {
                if at >= injected {
                    self.logged_receipt = true;
                    log::info!(
                        "[reliable-paste] clipboard read {}ms after chord",
                        at.duration_since(injected).as_millis()
                    );
                }
            }
        }
    }

    pub fn last_receipt_after_injection(&self) -> Option<Instant> {
        let injected = self.injected_at?;
        self.receipts.iter().copied().rev().find(|t| *t >= injected)
    }

    pub fn any_receipt_after_injection(&self) -> bool {
        self.last_receipt_after_injection().is_some()
    }
}

pub(crate) enum WaitDecision {
    KeepWaiting,
    /// Stop waiting; settle the transaction (auto-submit + guarded restore).
    Finish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardSettlement {
    RestoreSnapshot,
    KeepTranscript,
    LeaveExternalChange,
}

pub(crate) fn clipboard_settlement(
    session_current: bool,
    ownership_lost: bool,
    injection_failed: bool,
    guard_failed: bool,
    target_confirmed: bool,
) -> ClipboardSettlement {
    if ownership_lost {
        ClipboardSettlement::LeaveExternalChange
    } else if !session_current {
        ClipboardSettlement::RestoreSnapshot
    } else if injection_failed || guard_failed || !target_confirmed {
        ClipboardSettlement::KeepTranscript
    } else {
        ClipboardSettlement::RestoreSnapshot
    }
}

pub(crate) fn target_delivery_confirmed(receipt: bool, target_check: Option<bool>) -> bool {
    receipt && target_check == Some(true)
}

pub(crate) fn transaction_active() -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        platform::transaction_active()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Pure decision: given the current transaction state, keep waiting for the
/// target to read, or finish now. Both platform event loops call this.
pub(crate) fn evaluate(state: &TxState, now: Instant) -> WaitDecision {
    if state.ownership_lost || state.cancelled || state.guard_failed {
        return WaitDecision::Finish;
    }
    if let Some(last) = state.last_receipt_after_injection() {
        if now.duration_since(last) >= QUIET_PERIOD {
            return WaitDecision::Finish;
        }
    }
    let deadline = if state.injection_failed {
        FAILED_INJECTION_TIMEOUT
    } else {
        RESTORE_TIMEOUT
    };
    if now.duration_since(state.published_at) >= deadline {
        return WaitDecision::Finish;
    }
    WaitDecision::KeepWaiting
}

/// Modifier hold for the receipt-sequenced chord, kept at parity with the
/// legacy path (100ms) for the beta: that hold was added in #165 because real
/// users' systems dropped chords released too quickly, and the beta should
/// validate the receipt mechanism without changing a second variable.
///
/// Once receipts are proven in the field this becomes a safe tuning knob — a
/// chord the target never recognizes produces no receipt and is logged ("no
/// read within timeout") rather than failing silently, so a shorter hold
/// (measured working at 10ms on a fast machine, cutting visible latency from
/// ~110ms to ~20ms) can be tried as its own experiment later.
const CHORD_HOLD_MS: u64 = 100;

/// Sends the platform paste chord for the configured method.
pub(crate) fn send_chord(
    enigo: &mut enigo::Enigo,
    paste_method: &crate::settings::PasteMethod,
) -> Result<(), String> {
    use crate::settings::PasteMethod;
    match paste_method {
        PasteMethod::CtrlV => crate::input::send_paste_ctrl_v(enigo, CHORD_HOLD_MS),
        PasteMethod::CtrlShiftV => crate::input::send_paste_ctrl_shift_v(enigo, CHORD_HOLD_MS),
        PasteMethod::ShiftInsert => crate::input::send_paste_shift_insert(enigo, CHORD_HOLD_MS),
        other => Err(format!(
            "Invalid paste method for clipboard paste: {:?}",
            other
        )),
    }
}

/// Attempts the receipt-sequenced paste. Returns `Err` before anything has
/// been published when the platform transaction cannot start, in which case
/// the caller should fall back to the legacy paste path. On `Ok`, publishing
/// and chord injection have completed and the guarded restore (plus
/// auto-submit) finishes asynchronously.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) struct ReliablePasteOptions {
    pub(crate) auto_submit: bool,
    pub(crate) auto_submit_key: crate::settings::AutoSubmitKey,
    pub(crate) clipboard_handling: crate::settings::ClipboardHandling,
    pub(crate) expected_clipboard_sequence: Option<u32>,
    pub(crate) confirmation: Option<crate::clipboard::PasteConfirmation>,
    pub(crate) guard: Option<crate::clipboard::PasteGuard>,
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReliablePasteAttempt {
    Sent,
    Diverted,
    InjectionFailed,
    Unconfirmed,
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub(crate) enum ReliablePasteStart {
    Complete(ReliablePasteAttempt),
    Waiting(std::sync::mpsc::Receiver<ReliablePasteAttempt>),
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub(crate) fn reliable_attempt(
    _ownership_lost: bool,
    injection_failed: bool,
    guard_failed: bool,
    target_confirmed: bool,
) -> ReliablePasteAttempt {
    if guard_failed {
        ReliablePasteAttempt::Diverted
    } else if injection_failed {
        ReliablePasteAttempt::InjectionFailed
    } else if target_confirmed {
        ReliablePasteAttempt::Sent
    } else {
        ReliablePasteAttempt::Unconfirmed
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn try_reliable_paste(
    text: &str,
    app_handle: &tauri::AppHandle,
    paste_method: &crate::settings::PasteMethod,
    enigo: &mut enigo::Enigo,
    options: ReliablePasteOptions,
) -> Result<ReliablePasteStart, String> {
    platform::run(text, app_handle, paste_method, enigo, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_after_publish(published_ago: Duration) -> TxState {
        let mut s = TxState::new();
        s.published_at = Instant::now() - published_ago;
        s
    }

    #[test]
    fn keeps_waiting_without_receipt_within_timeout() {
        let s = state_after_publish(Duration::from_millis(100));
        assert!(matches!(
            evaluate(&s, Instant::now()),
            WaitDecision::KeepWaiting
        ));
    }

    #[test]
    fn finishes_after_quiet_period_once_read() {
        let mut s = state_after_publish(Duration::from_millis(300));
        s.injected_at = Some(Instant::now() - Duration::from_millis(250));
        s.receipts.push(Instant::now() - QUIET_PERIOD);
        assert!(matches!(evaluate(&s, Instant::now()), WaitDecision::Finish));
    }

    #[test]
    fn waits_through_quiet_period_after_recent_read() {
        let mut s = state_after_publish(Duration::from_millis(300));
        s.injected_at = Some(Instant::now() - Duration::from_millis(100));
        s.receipts.push(Instant::now() - Duration::from_millis(50));
        assert!(matches!(
            evaluate(&s, Instant::now()),
            WaitDecision::KeepWaiting
        ));
    }

    #[test]
    fn pre_injection_receipt_does_not_count() {
        let mut s = state_after_publish(Duration::from_millis(300));
        s.receipts.push(Instant::now() - Duration::from_millis(200));
        s.injected_at = Some(Instant::now() - Duration::from_millis(100));
        assert!(!s.any_receipt_after_injection());
        assert!(matches!(
            evaluate(&s, Instant::now()),
            WaitDecision::KeepWaiting
        ));
    }

    #[test]
    fn finishes_on_timeout_without_receipt() {
        let s = state_after_publish(RESTORE_TIMEOUT);
        assert!(matches!(evaluate(&s, Instant::now()), WaitDecision::Finish));
    }

    #[test]
    fn failed_injection_uses_short_timeout() {
        let mut s = state_after_publish(FAILED_INJECTION_TIMEOUT);
        s.injection_failed = true;
        assert!(matches!(evaluate(&s, Instant::now()), WaitDecision::Finish));
    }

    #[test]
    fn ownership_loss_finishes_immediately() {
        let mut s = state_after_publish(Duration::from_millis(10));
        s.ownership_lost = true;
        assert!(matches!(evaluate(&s, Instant::now()), WaitDecision::Finish));
    }

    #[test]
    fn only_target_confirmed_delivery_restores_the_snapshot() {
        assert_eq!(
            clipboard_settlement(true, false, false, false, true),
            ClipboardSettlement::RestoreSnapshot
        );
        for (injection_failed, guard_failed) in [(false, false), (true, false), (false, true)] {
            assert_eq!(
                clipboard_settlement(true, false, injection_failed, guard_failed, false),
                ClipboardSettlement::KeepTranscript
            );
        }
    }

    #[test]
    fn external_clipboard_copy_always_wins() {
        assert_eq!(
            clipboard_settlement(true, true, false, false, true),
            ClipboardSettlement::LeaveExternalChange
        );
    }

    #[test]
    fn replaced_session_cannot_publish_old_transcript() {
        assert_eq!(
            clipboard_settlement(false, false, false, false, false),
            ClipboardSettlement::RestoreSnapshot
        );
        assert_eq!(
            clipboard_settlement(false, true, false, false, true),
            ClipboardSettlement::LeaveExternalChange
        );
    }

    #[test]
    fn an_unrelated_receipt_without_target_confirmation_keeps_text() {
        assert_eq!(
            clipboard_settlement(true, false, false, false, false),
            ClipboardSettlement::KeepTranscript
        );
    }

    #[test]
    fn receipt_requires_observable_target_delivery() {
        assert!(!target_delivery_confirmed(true, None));
        assert!(target_delivery_confirmed(true, Some(true)));
        assert!(!target_delivery_confirmed(true, Some(false)));
        assert!(!target_delivery_confirmed(false, None));
    }

    #[test]
    fn guarded_attempt_classifies_each_delivery_outcome() {
        assert_eq!(
            reliable_attempt(false, false, false, true),
            ReliablePasteAttempt::Sent
        );
        assert_eq!(
            reliable_attempt(false, false, true, false),
            ReliablePasteAttempt::Diverted
        );
        assert_eq!(
            reliable_attempt(false, true, false, false),
            ReliablePasteAttempt::InjectionFailed
        );
        assert_eq!(
            reliable_attempt(false, false, false, false),
            ReliablePasteAttempt::Unconfirmed
        );
        assert_eq!(
            reliable_attempt(true, false, false, true),
            ReliablePasteAttempt::Sent
        );
    }
}
