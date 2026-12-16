//! Fork addition: while a live stream records, paste each newly committed
//! part of the text as it arrives instead of everything once recording
//! stops; at stop only the rest is pasted. On with remote recognition
//! (`remote.incremental_paste`, or `"incremental_paste": true` in a
//! hand-written `remote_worker.json`).
//!
//! It stays off when the text pasted at stop can differ from what was
//! streamed: post-processing or a transcription hook is in use. A cancelled
//! dictation keeps whatever was already pasted.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use log::{debug, info, warn};
use tauri::AppHandle;

struct Session {
    recording_session: u64,
    paste_settings: crate::settings::AppSettings,
    /// Committed text already handed to the paste thread.
    queued: String,
    tx: Option<mpsc::Sender<String>>,
    worker: Option<JoinHandle<QueueResult>>,
    cancelled: Arc<AtomicBool>,
}

pub struct Finished {
    pub remaining: String,
    pub needs_review: bool,
    pub automatic_delivery_safe: bool,
    pub paste_settings: Option<crate::settings::AppSettings>,
}

struct QueueResult {
    pasted: String,
    needs_review: bool,
    automatic_delivery_safe: bool,
}

fn paste_queue(
    rx: mpsc::Receiver<String>,
    cancelled: &AtomicBool,
    mut destination_is_current: impl FnMut() -> bool,
    mut paste: impl FnMut(&str) -> Result<crate::clipboard::PasteOutcome, String>,
) -> QueueResult {
    let mut pasted = String::new();
    let mut needs_review = false;
    let mut automatic_delivery_safe = true;
    for fragment in rx {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        if !destination_is_current() {
            warn!("Incremental paste destination changed; retaining remaining text");
            break;
        }
        match paste(&fragment) {
            Ok(crate::clipboard::PasteOutcome::Pasted) => pasted.push_str(&fragment),
            Ok(crate::clipboard::PasteOutcome::Blocked) => {
                warn!("Incremental paste blocked; retaining the rest for final paste");
                break;
            }
            Ok(crate::clipboard::PasteOutcome::Diverted) => {
                warn!("Incremental paste destination changed; retaining the rest for final paste");
                break;
            }
            Ok(crate::clipboard::PasteOutcome::Unconfirmed) => {
                warn!(
                    "Incremental paste was not confirmed; preserving the complete final transcript for review"
                );
                needs_review = true;
                automatic_delivery_safe = false;
                break;
            }
            Err(e) => {
                warn!("Incremental paste failed; retaining the rest for final paste: {e}");
                break;
            }
        }
    }
    QueueResult {
        pasted,
        needs_review,
        automatic_delivery_safe,
    }
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Session>> {
    SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn config_enabled(app: &AppHandle) -> bool {
    let Ok(dir) = crate::portable::app_data_dir(app) else {
        return false;
    };
    if dir.join("hooks").join("transcription").is_file() {
        return false;
    }
    crate::remote::incremental_paste()
}

fn supported_for(settings: &crate::settings::AppSettings) -> bool {
    settings.clipboard_handling == crate::settings::ClipboardHandling::DontModify
        && matches!(
            settings.paste_method,
            crate::settings::PasteMethod::Direct
                | crate::settings::PasteMethod::CtrlV
                | crate::settings::PasteMethod::CtrlShiftV
                | crate::settings::PasteMethod::ShiftInsert
        )
}

/// Arms a session for the dictation about to start (or disarms it).
pub fn begin(app: &AppHandle, recording_session: u64, post_process: bool) {
    let settings = crate::settings::get_settings(app);
    if !supported_for(&settings) {
        abort();
        return;
    }
    // Text the LLM refines is pasted once, after the rewrite (`refine::wants`).
    if post_process || !config_enabled(app) {
        abort();
        return;
    }
    begin_inner(app, recording_session, settings);
}

fn begin_inner(
    app: &AppHandle,
    recording_session: u64,
    paste_settings: crate::settings::AppSettings,
) {
    abort();
    let (tx, rx) = mpsc::channel::<String>();
    let paste_app = app.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let worker_settings = paste_settings.clone();
    let worker = std::thread::Builder::new()
        .name("incremental-paste".into())
        .spawn(move || {
            paste_queue(
                rx,
                &worker_cancelled,
                || crate::paste_target::current_session_matches(recording_session),
                |fragment| {
                    crate::clipboard::paste_fragment(
                        fragment.to_owned(),
                        paste_app.clone(),
                        recording_session,
                        worker_settings.clone(),
                    )
                },
            )
        });
    match worker {
        Ok(worker) => {
            debug!("Incremental paste armed");
            *lock() = Some(Session {
                recording_session,
                paste_settings,
                queued: String::new(),
                tx: Some(tx),
                worker: Some(worker),
                cancelled,
            });
        }
        Err(e) => warn!("Incremental paste unavailable: {e}"),
    }
}

/// The stream's committed text (append-only); pastes what is new.
pub fn committed(recording_session: u64, committed: &str) {
    let mut guard = lock();
    let Some(session) = guard.as_mut() else {
        return;
    };
    if session.recording_session != recording_session {
        warn!("Ignoring incremental text from a replaced recording session");
        return;
    }
    let Some(tx) = session.tx.as_ref() else {
        return;
    };
    let Some(new) = committed.strip_prefix(session.queued.as_str()) else {
        // Committed text is append-only; anything else means this session
        // can no longer tell what was pasted, so leave the rest to the stop.
        warn!("Stream committed text was rewritten; incremental paste stops here");
        session.tx = None;
        return;
    };
    if new.is_empty() {
        return;
    }
    if tx.send(new.to_string()).is_ok() {
        session.queued = committed.to_string();
    } else {
        warn!("Incremental paste worker stopped; retaining the rest for final paste");
        session.tx = None;
    }
}

/// Ends the session and returns the part of `final_text` still to paste.
/// Without a session that is all of it.
pub fn finish(recording_session: u64, final_text: String) -> Finished {
    let mut slot = lock();
    if slot
        .as_ref()
        .is_some_and(|session| session.recording_session != recording_session)
    {
        return remainder(final_text, "");
    }
    let Some(mut session) = slot.take() else {
        return remainder(final_text, "");
    };
    drop(slot);
    drop(session.tx.take());
    let result = match session.worker.take().map(JoinHandle::join) {
        Some(Ok(result)) => result,
        _ => {
            warn!("Incremental paste worker failed; final text may repeat already pasted text");
            return Finished {
                remaining: final_text,
                needs_review: true,
                automatic_delivery_safe: false,
                paste_settings: Some(session.paste_settings),
            };
        }
    };
    let mut finished = remainder(final_text.clone(), &result.pasted);
    finished.needs_review |= result.needs_review;
    if !result.automatic_delivery_safe {
        finished.remaining = final_text;
        finished.automatic_delivery_safe = false;
    }
    finished.paste_settings = Some(session.paste_settings);
    finished
}

fn remainder(final_text: String, pasted: &str) -> Finished {
    if let Some(rest) = final_text.strip_prefix(pasted) {
        info!(
            "Incremental paste: {} chars pasted while recording, {} at stop",
            pasted.chars().count(),
            rest.chars().count()
        );
        return Finished {
            remaining: rest.to_owned(),
            needs_review: false,
            automatic_delivery_safe: true,
            paste_settings: None,
        };
    }
    // The final text differs from the streamed one (for example a batch
    // retry). Appending a corrected suffix would leave the stale prefix in
    // the target, so preserve the complete transcript for explicit review.
    let common: usize = final_text
        .chars()
        .zip(pasted.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    warn!(
        "Final text diverges from the pasted stream after {} bytes; preserving the complete transcript for review",
        common
    );
    Finished {
        remaining: final_text,
        needs_review: true,
        automatic_delivery_safe: false,
        paste_settings: None,
    }
}

/// Stops pasting for the current dictation (cancel); already pasted text stays.
pub fn abort() {
    if let Some(mut session) = lock().take() {
        session.cancelled.store(true, Ordering::Release);
        drop(session.tx.take());
        // An in-flight paste may finish, but discard queued fragments on cancel.
        drop(session.worker.take());
    }
}

/// Cancels only the incremental worker owned by this recording session.
pub fn abort_for(recording_session: u64) {
    let mut slot = lock();
    let owns_session = slot
        .as_ref()
        .is_some_and(|session| session.recording_session == recording_session);
    if !owns_session {
        return;
    }
    let Some(mut session) = slot.take() else {
        return;
    };
    drop(slot);
    session.cancelled.store(true, Ordering::Release);
    drop(session.tx.take());
    drop(session.worker.take());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::PasteOutcome;

    fn queue(parts: &[&str]) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        for part in parts {
            tx.send((*part).to_owned()).unwrap();
        }
        rx
    }

    #[test]
    fn failed_fragments_are_retried_at_finish_without_skipping_later_words() {
        for failure in [Ok(PasteOutcome::Blocked), Err("paste error".to_owned())] {
            let mut attempts = 0;
            let result = paste_queue(
                queue(&["first ", "second ", "third"]),
                &AtomicBool::new(false),
                || true,
                |_| {
                    attempts += 1;
                    if attempts == 1 {
                        Ok(PasteOutcome::Pasted)
                    } else {
                        failure.clone()
                    }
                },
            );
            assert_eq!(attempts, 2);
            assert_eq!(result.pasted, "first ");
            assert!(!result.needs_review);
            let result = remainder("first second third".to_owned(), &result.pasted);
            assert_eq!(result.remaining, "second third");
            assert!(!result.needs_review);
        }
    }

    #[test]
    fn cancellation_discards_queued_fragments() {
        let cancelled = AtomicBool::new(false);
        let result = paste_queue(
            queue(&["first", "second"]),
            &cancelled,
            || true,
            |_| {
                cancelled.store(true, Ordering::Release);
                Ok(PasteOutcome::Pasted)
            },
        );
        assert_eq!(result.pasted, "first");
    }

    #[test]
    fn moved_target_stops_fragments_and_leaves_only_the_remainder() {
        let mut attempts = 0;
        let result = paste_queue(
            queue(&["first ", "second ", "third"]),
            &AtomicBool::new(false),
            || {
                attempts += 1;
                attempts == 1
            },
            |_| Ok(PasteOutcome::Pasted),
        );
        assert_eq!(result.pasted, "first ");
        let result = remainder("first second third".into(), &result.pasted);
        assert_eq!(result.remaining, "second third");
    }

    #[test]
    fn unconfirmed_fragment_preserves_full_final_text_for_review() {
        let result = paste_queue(
            queue(&["first ", "ambiguous ", "last"]),
            &AtomicBool::new(false),
            || true,
            |fragment| {
                if fragment == "ambiguous " {
                    Ok(PasteOutcome::Unconfirmed)
                } else {
                    Ok(PasteOutcome::Pasted)
                }
            },
        );
        assert_eq!(result.pasted, "first ");
        assert!(result.needs_review);
        assert!(!result.automatic_delivery_safe);
        let mut finished = remainder("first ambiguous last".into(), &result.pasted);
        if !result.automatic_delivery_safe {
            finished.remaining = "first ambiguous last".into();
            finished.automatic_delivery_safe = false;
        }
        assert_eq!(finished.remaining, "first ambiguous last");
    }

    #[test]
    fn old_finish_does_not_consume_a_new_recording_session() {
        let previous = lock().take();
        *lock() = Some(Session {
            recording_session: 9,
            paste_settings: crate::settings::AppSettings::default(),
            queued: String::new(),
            tx: None,
            worker: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });

        let result = finish(8, "old session text".into());
        assert_eq!(result.remaining, "old session text");
        assert!(!result.needs_review);
        assert_eq!(
            lock().as_ref().map(|session| session.recording_session),
            Some(9)
        );

        *lock() = previous;
    }

    #[test]
    fn final_rewrites_preserve_the_entire_corrected_unicode_suffix() {
        let result = remainder("你好新文字".to_owned(), "你好旧内容很长");
        assert_eq!(result.remaining, "你好新文字");
        assert!(result.needs_review);
        assert!(!result.automatic_delivery_safe);
        let result = remainder("replacement".to_owned(), "unrelated text");
        assert_eq!(result.remaining, "replacement");
        assert!(result.needs_review);
        assert!(!result.automatic_delivery_safe);
    }

    #[test]
    fn copy_to_clipboard_uses_one_final_paste_instead_of_incremental_fragments() {
        let mut settings = crate::settings::AppSettings::default();
        settings.clipboard_handling = crate::settings::ClipboardHandling::CopyToClipboard;
        assert!(!supported_for(&settings));

        settings.clipboard_handling = crate::settings::ClipboardHandling::DontModify;
        assert!(supported_for(&settings));
    }

    #[test]
    fn mid_recording_setting_changes_do_not_reconfigure_the_session() {
        let initial = crate::settings::AppSettings::default();
        let session_snapshot = initial.clone();
        let mut changed = initial;
        changed.clipboard_handling = crate::settings::ClipboardHandling::CopyToClipboard;

        assert!(!supported_for(&changed));
        assert!(supported_for(&session_snapshot));
        assert_eq!(
            session_snapshot.clipboard_handling,
            crate::settings::ClipboardHandling::DontModify
        );
    }
}
