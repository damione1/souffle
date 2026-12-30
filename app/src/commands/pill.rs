use std::sync::Arc;
use std::time::Duration;

use tracing::warn;

use crate::app_events::{DictationFailure, PillHoldKind};
use crate::db::dictionary::LearnedAlias;
use crate::i18n::{Notice, NotificationStrings};
use crate::pill::{PillNotice, StyleOffer};
use crate::state::AppState;
use crate::style_proposal::StyleProposal;
use crate::summary::PolishOutcome;

const NOTICE_TICK: Duration = Duration::from_millis(250);

/// Claim the floating pill for a dictation that is starting (SOU-326), so
/// it shows from the shortcut on, before the state machine records. Returns
/// the id to pass to [`pill_hold_update`] and [`pill_hold_end`].
///
/// These three must be called off the main thread: there the panel call
/// would run at once, ahead of the ones other threads already queued for
/// the main thread, and the pill could end up in the older state.
pub fn pill_hold_begin(state: &AppState, kind: PillHoldKind) -> Result<u64, String> {
    let id = crate::pill::begin_hold(kind);
    crate::pill::sync(state, &state.current_machine_state()?);
    Ok(id)
}

/// Change what a held pill says, e.g. to `Finalizing` just before the stop.
/// No effect once a later dictation has claimed the pill.
pub fn pill_hold_update(state: &AppState, id: u64, kind: PillHoldKind) -> Result<(), String> {
    crate::pill::update_hold(id, kind);
    crate::pill::sync(state, &state.current_machine_state()?);
    Ok(())
}

/// Release a hold: the pill hides unless the machine records or a later
/// dictation holds it. Safe to call for a hold that is already gone.
pub fn pill_hold_end(state: &AppState, id: u64) -> Result<(), String> {
    crate::pill::end_hold(id);
    crate::pill::sync(state, &state.current_machine_state()?);
    Ok(())
}

/// Say on the pill why a dictation is not listening. It hides by itself, and
/// a later dictation replaces it. Off the main thread, like the holds.
pub fn pill_dictation_failed(
    state: &Arc<AppState>,
    failure: DictationFailure,
) -> Result<(), String> {
    let notices = &crate::i18n::current().strings().notifications;
    if let Some(notice) = unseen_refusal(notices, failure, crate::pill::is_hidden()) {
        crate::native::notifications::notify(notice.title, notice.body);
    }
    crate::pill::hold_failure(state, failure);
    crate::pill::sync(state, &state.current_machine_state()?);
    Ok(())
}

/// A file can keep the shortcut from answering for a long time, and a hidden
/// pill says nothing.
fn unseen_refusal(
    strings: &'static NotificationStrings,
    failure: DictationFailure,
    pill_hidden: bool,
) -> Option<&'static Notice> {
    (pill_hidden && failure == DictationFailure::FileTranscribing)
        .then_some(&strings.dictation_during_file)
}

/// Say on the pill what automatic learning added, with a button to undo it.
pub async fn pill_announce_learned(
    state: Arc<AppState>,
    learned: LearnedAlias,
) -> Result<(), String> {
    say_notice(state, PillNotice::Learned(learned)).await
}

/// The style to propose after a dictation in `app` whose rewrite ended with
/// `outcome`. Answers it once: follow with [`pill_offer_style`]. A failure is
/// logged and proposes nothing, the dictation itself is already pasted.
pub fn claim_style_proposal(
    state: &AppState,
    app: Option<&str>,
    outcome: PolishOutcome,
) -> Option<StyleProposal> {
    crate::style_proposal::claim(&state.db, app, outcome).unwrap_or_else(|e| {
        warn!("Failed to look for a style to propose: {e}");
        None
    })
}

/// Propose a style on the pill, with a button that switches its rule on. The
/// rule stays off when the user lets the question go.
pub async fn pill_offer_style(state: Arc<AppState>, offer: StyleOffer) {
    if let Err(e) = say_notice(state, PillNotice::StyleOffer(offer)).await {
        warn!("Failed to propose a style: {e}");
    }
}

/// Ends once the user had the time to read the notice or answered it; a
/// recording or a dictation being finished keeps the pill until then.
async fn say_notice(state: Arc<AppState>, notice: PillNotice) -> Result<(), String> {
    let id = crate::pill::announce(notice);
    crate::pill::sync(&state, &state.current_machine_state()?);
    loop {
        tokio::time::sleep(NOTICE_TICK).await;
        if !crate::pill::age_notice(id, NOTICE_TICK) {
            break;
        }
    }
    crate::pill::sync(&state, &state.current_machine_state()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::UiLocale;

    #[test]
    fn a_dictation_refused_during_a_file_is_notified_only_when_the_overlay_is_hidden() {
        for locale in UiLocale::ALL {
            let strings = &locale.strings().notifications;
            let refused = |failure, hidden| unseen_refusal(strings, failure, hidden);
            assert_eq!(
                refused(DictationFailure::FileTranscribing, true),
                Some(&strings.dictation_during_file)
            );
            assert_eq!(refused(DictationFailure::FileTranscribing, false), None);
            for other in [
                DictationFailure::ModelMissing,
                DictationFailure::ModelNotReady,
                DictationFailure::ModelFailed,
                DictationFailure::MicrophoneDenied,
                DictationFailure::MicrophoneUnavailable,
                DictationFailure::Unknown,
            ] {
                assert_eq!(refused(other, true), None, "{other:?}");
            }
        }
    }
}
