use std::sync::Arc;

use crate::lock_ext::MutexExt;
use crate::participants::{
    KnownParticipant, add_participant, remove_participant, suggest_participants,
};
use crate::state::AppState;
use crate::transcript::MeetingParticipant;

/// How many names are suggested while typing a participant.
const MAX_PARTICIPANT_SUGGESTIONS: usize = 6;

/// The participants of the meeting being recorded, when `id` is that one.
fn live_participants(
    state: &AppState,
    id: &str,
) -> Result<Option<Vec<MeetingParticipant>>, String> {
    let accumulator = state.meeting_accumulator.acquire()?;
    Ok(accumulator
        .as_ref()
        .filter(|meeting| meeting.id == id)
        .map(|meeting| meeting.participants.clone()))
}

/// The participants of a meeting, recorded now or finished.
pub fn meeting_participants(state: &AppState, id: &str) -> Result<Vec<MeetingParticipant>, String> {
    match live_participants(state, id)? {
        Some(participants) => Ok(participants),
        None => state.db.meeting_participants(id),
    }
}

/// Applies `edit` to the participants of a meeting and returns the new list.
/// A meeting being recorded is edited in its accumulator first: the stop
/// saves the accumulator, so a change made only in the database would be
/// lost.
fn edit_meeting_participants(
    state: &AppState,
    id: &str,
    edit: impl Fn(&mut Vec<MeetingParticipant>) -> bool,
) -> Result<Vec<MeetingParticipant>, String> {
    let live = {
        let mut accumulator = state.meeting_accumulator.acquire()?;
        accumulator
            .as_mut()
            .filter(|meeting| meeting.id == id)
            .map(|meeting| {
                let changed = edit(&mut meeting.participants);
                // The stop saves this flag over the one the database update
                // sets below.
                if changed && meeting.summary.is_some() {
                    meeting.summary_is_stale = true;
                }
                (meeting.participants.clone(), changed)
            })
    };
    let (participants, changed) = match live {
        Some(edited) => edited,
        None => {
            let mut participants = state.db.meeting_participants(id)?;
            let changed = edit(&mut participants);
            (participants, changed)
        }
    };
    if changed {
        state.db.update_meeting_participants(id, &participants)?;
    }
    Ok(participants)
}

/// Add a participant by name to a meeting, recorded now or finished. A name
/// already in the meeting is left as it is.
pub fn add_meeting_participant(
    state: Arc<AppState>,
    id: String,
    name: String,
) -> Result<Vec<MeetingParticipant>, String> {
    let known = state.db.known_participants()?;
    edit_meeting_participants(&state, &id, |participants| {
        add_participant(participants, &name, &known)
    })
}

/// Remove the participant shown at `index` under `name`.
pub fn remove_meeting_participant(
    state: Arc<AppState>,
    id: String,
    index: usize,
    name: String,
) -> Result<Vec<MeetingParticipant>, String> {
    edit_meeting_participants(&state, &id, |participants| {
        remove_participant(participants, index, &name)
    })
}

/// Names to suggest for `query`, taken from the participants of earlier
/// meetings and leaving out those already in the meeting.
pub fn suggest_meeting_participants(
    state: Arc<AppState>,
    id: String,
    query: String,
) -> Result<Vec<KnownParticipant>, String> {
    let present = meeting_participants(&state, &id)?;
    let known = state.db.known_participants()?;
    Ok(suggest_participants(
        &query,
        &known,
        &present,
        MAX_PARTICIPANT_SUGGESTIONS,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::default_transcription_profile;
    use crate::pipeline::EngineActorHandle;
    use crate::test_helpers::fixtures::{sample_meeting, test_db};

    fn fixture() -> (Arc<AppState>, tempfile::TempDir) {
        let (db, dir) = test_db();
        let mut earlier = sample_meeting("earlier");
        earlier.participants = vec![MeetingParticipant {
            name: "Damien Goehrig".into(),
            email: Some("damien@corp.com".into()),
            is_organizer: true,
            is_current_user: false,
        }];
        db.save_meeting(&earlier).unwrap();
        db.save_meeting(&sample_meeting("finished")).unwrap();
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::Mutex::new(None)),
            Box::new(|_| Err("No engine needed".into())),
        )
        .unwrap();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let state = Arc::new(AppState::new(
            cmd_tx,
            Arc::new(actor),
            Arc::new(db),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        (state, dir)
    }

    fn names(participants: &[MeetingParticipant]) -> Vec<&str> {
        participants.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn a_finished_meeting_keeps_added_and_removed_participants() {
        let (state, _dir) = fixture();
        let added =
            add_meeting_participant(state.clone(), "finished".into(), "damien goehrig".into())
                .unwrap();
        assert_eq!(names(&added), vec!["Damien Goehrig"]);
        assert_eq!(added[0].email.as_deref(), Some("damien@corp.com"));
        assert!(!added[0].is_organizer);
        add_meeting_participant(state.clone(), "finished".into(), "Nouvelle Venue".into()).unwrap();
        assert_eq!(
            names(&state.db.load_meeting("finished").unwrap().participants),
            vec!["Damien Goehrig", "Nouvelle Venue"]
        );

        let left = remove_meeting_participant(
            state.clone(),
            "finished".into(),
            0,
            "Damien Goehrig".into(),
        )
        .unwrap();
        assert_eq!(names(&left), vec!["Nouvelle Venue"]);
        assert_eq!(
            names(&state.db.load_meeting("finished").unwrap().participants),
            vec!["Nouvelle Venue"]
        );
        assert!(add_meeting_participant(state, "missing".into(), "Alice".into()).is_err());
    }

    #[test]
    fn a_live_meeting_keeps_added_participants_through_its_stop() {
        let (state, _dir) = fixture();
        let stored = state.db.load_meeting("finished").unwrap();
        let mut header = stored.clone();
        header.ended_at = None;
        state.db.upsert_meeting_header(&header).unwrap();
        *state.meeting_accumulator.lock().unwrap() = Some(crate::state::MeetingAccumulator {
            write_lease: None,
            id: stored.id.clone(),
            title: stored.title.clone(),
            existing_segments: stored.segments.clone(),
            new_segments: Vec::new(),
            recording_sessions: stored.recording_sessions.clone(),
            session_started_at: chrono::Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: Some("summary".into()),
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        });

        let live =
            add_meeting_participant(state.clone(), "finished".into(), "Alice".into()).unwrap();
        assert_eq!(names(&live), vec!["Alice"]);
        assert_eq!(
            names(&meeting_participants(&state, "finished").unwrap()),
            vec!["Alice"]
        );
        // Crash recovery reads the row, so the add is there before the stop.
        assert_eq!(
            names(&state.db.meeting_participants("finished").unwrap()),
            vec!["Alice"]
        );

        let accumulator = state.meeting_accumulator.lock().unwrap().take().unwrap();
        let stopped = accumulator.into_transcript(chrono::Utc::now());
        state.db.save_meeting(&stopped).unwrap();
        let saved = state.db.load_meeting("finished").unwrap();
        assert_eq!(names(&saved.participants), vec!["Alice"]);
        assert!(saved.summary_is_stale);
    }

    #[test]
    fn suggestions_come_from_earlier_meetings_and_skip_present_names() {
        let (state, _dir) = fixture();
        let suggested =
            suggest_meeting_participants(state.clone(), "finished".into(), "gorig".into()).unwrap();
        assert_eq!(suggested.len(), 1);
        assert_eq!(suggested[0].name, "Damien Goehrig");
        assert_eq!(suggested[0].email.as_deref(), Some("damien@corp.com"));

        add_meeting_participant(state.clone(), "finished".into(), "Damien Goehrig".into()).unwrap();
        assert!(
            suggest_meeting_participants(state, "finished".into(), "gorig".into())
                .unwrap()
                .is_empty()
        );
    }
}
