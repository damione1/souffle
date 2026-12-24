//! SOU-398: what the will-sleep handler does by itself. Alone in this process:
//! the bridge has one sink.

use std::sync::Arc;

use souffle_lib::commands::handle_system_will_sleep;
use souffle_lib::db::Database;
use souffle_lib::engine::default_transcription_profile;
use souffle_lib::native::bridge::{NativeAction, set_sink};
use souffle_lib::pipeline::EngineActorHandle;
use souffle_lib::state::{AppState, AudioCommand};
use souffle_lib::state_machine::{AppStateMachine, RecordingKind};

#[test]
fn a_sleep_closes_the_microphone_of_a_dictation_and_leaves_its_end_to_the_interface() {
    let directory = tempfile::tempdir().unwrap();
    let (_microphone, audio) = crossbeam_channel::unbounded();
    let actor = EngineActorHandle::spawn(
        audio,
        Arc::default(),
        Arc::default(),
        Box::new(|_| Err("No engine in the sleep fixture".into())),
    )
    .unwrap();
    let (commands_tx, commands) = crossbeam_channel::unbounded();
    let state = Arc::new(AppState::new(
        commands_tx,
        Arc::new(actor),
        Arc::new(Database::open(&directory.path().join("sleep.db")).unwrap()),
        Arc::default(),
    ));
    let (actions_tx, actions) = crossbeam_channel::unbounded();
    set_sink(actions_tx);
    let profile = default_transcription_profile();
    let dictation = AppStateMachine::RecordingDictation {
        profile: profile.clone(),
        session_id: 1,
    };
    let draining = AppStateMachine::Stopping {
        profile: profile.clone(),
        was_recording: RecordingKind::Meeting {
            meeting_id: "weekly".into(),
        },
    };

    for (machine, closes_microphone) in [
        (dictation, true),
        // A meeting's stop reads its system audio before the capture ends.
        (draining, false),
        (AppStateMachine::Ready { profile }, false),
    ] {
        *state.machine.lock().unwrap() = machine.clone();
        let before = state.system_sleep.mark();
        handle_system_will_sleep(&state);

        assert!(state.system_sleep.slept_since(before));
        assert_eq!(
            format!("{:?}", state.current_machine_state().unwrap()),
            format!("{machine:?}"),
            "the interface ends the dictation"
        );
        assert_eq!(state.peek_sleep_paused_meeting(), None);
        let told: Vec<_> = actions.try_iter().collect();
        assert_eq!(told, [NativeAction::SystemWillSleep], "{machine:?}");
        let stops = commands
            .try_iter()
            .filter(|command| matches!(command, AudioCommand::Stop))
            .count();
        assert_eq!(stops, usize::from(closes_microphone), "{machine:?}");
    }
}
