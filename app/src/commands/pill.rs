use std::sync::Arc;
use std::time::Duration;

use crate::app_events::PillHoldKind;
use crate::db::dictionary::LearnedAlias;
use crate::state::AppState;

const LEARNED_NOTICE_TICK: Duration = Duration::from_millis(250);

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

/// Say on the pill what automatic learning added, with a button to undo it.
/// Ends once the user had the time to read it or undid it; a recording or a
/// dictation being finished keeps the pill until then.
pub async fn pill_announce_learned(
    state: Arc<AppState>,
    learned: LearnedAlias,
) -> Result<(), String> {
    let id = crate::pill::announce_learned(learned);
    crate::pill::sync(&state, &state.current_machine_state()?);
    loop {
        tokio::time::sleep(LEARNED_NOTICE_TICK).await;
        if !crate::pill::age_learned(id, LEARNED_NOTICE_TICK) {
            break;
        }
    }
    crate::pill::sync(&state, &state.current_machine_state()?);
    Ok(())
}
