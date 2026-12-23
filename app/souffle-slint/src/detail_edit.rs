//! Correcting a paragraph of the finished meeting shown in MeetingDetail. The
//! typed text leaves the editor only once it is stored.

use std::{cell::RefCell, rc::Rc, sync::Arc};

use slint::ComponentHandle;
use souffle_lib::commands::{correct_meeting_paragraph, get_meeting, undo_paragraph_correction};
use souffle_lib::paragraph_correction::{
    CorrectedText, CorrectionError, CorrectionOutcome, ParagraphCorrection, ParagraphSnapshot,
};
use souffle_lib::state::AppState;
use souffle_lib::transcript::MeetingTranscript;

use crate::failures::log_safe;
use crate::transcript_window::{TranscriptState, refresh_meeting};
use crate::{CorrectionUndo, MainWindow, ParagraphEditNotice};

/// Whether trying again can succeed.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    MeetingChanged,
    Failed,
}

impl From<CorrectionError> for Refusal {
    fn from(error: CorrectionError) -> Self {
        tracing::warn!("Paragraph correction not stored: {}", log_safe(&error));
        match error {
            CorrectionError::InUse(_)
            | CorrectionError::Missing
            | CorrectionError::Changed
            | CorrectionError::EditedAsWhole => Self::MeetingChanged,
            CorrectionError::Lock(_) | CorrectionError::Database(_) => Self::Failed,
        }
    }
}

/// What a write did, with the meeting as stored after it. The meeting is
/// `None` when it could not be read again: the write still went through.
type Stored<T> = Result<(T, Option<MeetingTranscript>), Refusal>;

fn store<T>(
    state: &Arc<AppState>,
    meeting_id: String,
    write: impl FnOnce(Arc<AppState>) -> Result<T, CorrectionError>,
) -> Stored<T> {
    let written = write(Arc::clone(state))?;
    let meeting = get_meeting(Arc::clone(state), meeting_id).inspect_err(|error| {
        tracing::error!("Reload of a corrected meeting failed: {}", log_safe(error))
    });
    Ok((written, meeting.ok()))
}

async fn store_on_worker<T: Send + 'static>(
    state: Arc<AppState>,
    meeting_id: String,
    write: impl FnOnce(Arc<AppState>) -> Result<T, CorrectionError> + Send + 'static,
) -> Stored<T> {
    souffle_lib::async_runtime::spawn_blocking(move || store(&state, meeting_id, write))
        .await
        .unwrap_or_else(|error| {
            tracing::error!("Paragraph correction worker failed: {}", log_safe(error));
            Err(Refusal::Failed)
        })
}

struct Editor {
    transcript: Rc<RefCell<Option<TranscriptState>>>,
    draft: RefCell<Option<ParagraphSnapshot>>,
}

impl Editor {
    fn open(&self, window: &MainWindow, row: i32) {
        if window.get_detail_edit_open()
            || window.get_meeting_detail_correction_undo() == CorrectionUndo::Running
        {
            return;
        }
        let paragraph = usize::try_from(row)
            .ok()
            .and_then(|row| self.transcript.borrow().as_ref()?.paragraph(row));
        let Some((paragraph, text)) = paragraph else {
            return;
        };
        *self.draft.borrow_mut() = Some(paragraph);
        window.set_detail_edit_text(text.into());
        window.set_detail_edit_notice(ParagraphEditNotice::None);
        window.set_detail_edit_open(true);
    }

    fn close(&self, window: &MainWindow) {
        *self.draft.borrow_mut() = None;
        window.set_detail_edit_open(false);
    }

    fn saved(&self, window: &MainWindow, result: Stored<CorrectionOutcome>) {
        window.set_detail_edit_busy(false);
        match result {
            Ok((outcome, meeting)) => {
                self.close(window);
                match outcome {
                    CorrectionOutcome::Unchanged => {}
                    CorrectionOutcome::Saved(correction) => {
                        let meeting_id = correction.meeting_id.clone();
                        self.project(window, &meeting_id, meeting, Some(correction));
                    }
                }
            }
            Err(refusal) => window.set_detail_edit_notice(match refusal {
                Refusal::MeetingChanged => ParagraphEditNotice::MeetingChanged,
                Refusal::Failed => ParagraphEditNotice::SaveFailed,
            }),
        }
    }

    fn undone(&self, window: &MainWindow, meeting_id: &str, result: Stored<()>) {
        match result {
            Ok(((), meeting)) => self.project(window, meeting_id, meeting, None),
            Err(refusal) if window.get_active_meeting_id() == meeting_id => {
                window.set_meeting_detail_correction_undo(match refusal {
                    Refusal::MeetingChanged => CorrectionUndo::Refused,
                    Refusal::Failed => CorrectionUndo::Failed,
                });
            }
            Err(_) => {}
        }
    }

    /// Shows the stored text and what it outdates, unless another meeting was
    /// opened meanwhile. `undo` is the correction that can now be taken back,
    /// known even when `meeting` could not be read again.
    fn project(
        &self,
        window: &MainWindow,
        meeting_id: &str,
        meeting: Option<MeetingTranscript>,
        undo: Option<ParagraphCorrection>,
    ) {
        if window.get_active_meeting_id() != meeting_id {
            return;
        }
        if let Some(meeting) = meeting {
            refresh_meeting(window, &meeting, &self.transcript);
            window.set_meeting_detail_summary_is_stale(meeting.summary_is_stale);
            crate::compression_ui::populate(window, &meeting);
        }
        window.set_meeting_detail_correction_undo(match &undo {
            Some(_) => CorrectionUndo::Available,
            None => CorrectionUndo::Unavailable,
        });
        if let Some(shown) = self.transcript.borrow_mut().as_mut() {
            shown.last_correction = undo;
        }
    }
}

pub fn wire_callbacks(
    window: &MainWindow,
    state: Arc<AppState>,
    transcript: Rc<RefCell<Option<TranscriptState>>>,
) {
    let editor = Rc::new(Editor {
        transcript,
        draft: RefCell::new(None),
    });

    let weak = window.as_weak();
    let opened = Rc::clone(&editor);
    window.on_meeting_detail_paragraph_edit_requested(move |row| {
        if let Some(window) = weak.upgrade() {
            opened.open(&window, row);
        }
    });

    let weak = window.as_weak();
    let cancelled = Rc::clone(&editor);
    window.on_detail_paragraph_edit_cancelled(move || {
        if let Some(window) = weak.upgrade()
            && !window.get_detail_edit_busy()
        {
            cancelled.close(&window);
        }
    });

    let weak = window.as_weak();
    let save_state = Arc::clone(&state);
    let saving = Rc::clone(&editor);
    window.on_detail_paragraph_edit_saved(move |typed| {
        let Some(window) = weak.upgrade() else { return };
        let draft = saving.draft.borrow().clone();
        let (Some(paragraph), Some(corrected)) = (draft, CorrectedText::parse(&typed)) else {
            return;
        };
        if window.get_detail_edit_busy() {
            return;
        }
        window.set_detail_edit_busy(true);
        window.set_detail_edit_notice(ParagraphEditNotice::None);
        let save = store_on_worker(
            Arc::clone(&save_state),
            paragraph.meeting_id.clone(),
            move |state| correct_meeting_paragraph(state, paragraph, corrected),
        );
        let (weak, saving) = (weak.clone(), Rc::clone(&saving));
        slint::spawn_local(async move {
            let result = save.await;
            if let Some(window) = weak.upgrade() {
                saving.saved(&window, result);
            }
        })
        .expect("paragraph editor on UI thread");
    });

    let weak = window.as_weak();
    window.on_meeting_detail_correction_undo_requested(move || {
        let Some(window) = weak.upgrade() else { return };
        let last = editor
            .transcript
            .borrow()
            .as_ref()
            .and_then(|shown| shown.last_correction.clone());
        let Some(correction) = last else { return };
        if window.get_meeting_detail_correction_undo() == CorrectionUndo::Running {
            return;
        }
        window.set_meeting_detail_correction_undo(CorrectionUndo::Running);
        let meeting_id = correction.meeting_id.clone();
        let undo = store_on_worker(Arc::clone(&state), meeting_id.clone(), move |state| {
            undo_paragraph_correction(state, correction)
        });
        let (weak, editor) = (weak.clone(), Rc::clone(&editor));
        slint::spawn_local(async move {
            let result = undo.await;
            if let Some(window) = weak.upgrade() {
                editor.undone(&window, &meeting_id, result);
            }
        })
        .expect("undo of a correction on UI thread");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript_window::mount_meeting;
    use slint::Model;
    use slint::platform::software_renderer::MinimalSoftwareWindow;
    use slint::platform::{Platform, WindowAdapter};
    use souffle_lib::engine::{Speaker, TranscriptionProfile, TranscriptionSegment};
    use souffle_lib::state_machine::AppStateMachine;
    use std::sync::atomic::{AtomicU32, AtomicU64};

    struct TestPlatform;

    impl Platform for TestPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }
    }

    struct Detail {
        window: MainWindow,
        state: Arc<AppState>,
        editor: Editor,
        dir: tempfile::TempDir,
    }

    /// A finished meeting open in MeetingDetail: a segment that an earlier
    /// correction emptied, one paragraph of two segments, another speaker.
    fn detail() -> Detail {
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        let window = crate::settings_kit::new_window().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = souffle_lib::db::Database::open(&dir.path().join("detail.db")).unwrap();
        let started_at = chrono::Utc::now();
        let meeting = MeetingTranscript {
            id: "meeting".into(),
            title: "Point budget".into(),
            started_at,
            ended_at: Some(started_at + chrono::Duration::minutes(5)),
            duration_seconds: 300.0,
            transcription_profile: TranscriptionProfile::default(),
            recording_sessions: Vec::new(),
            segments: [
                ("", 0.0, Speaker::Them),
                ("on commence par", 0.1, Speaker::Me),
                ("le bugdet", 1.1, Speaker::Me),
                ("Très bien.", 10.0, Speaker::Them),
            ]
            .map(|(text, start_time, speaker)| TranscriptionSegment {
                text: text.into(),
                start_time,
                end_time: start_time + 1.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: Some(speaker),
            })
            .to_vec(),
            summary: Some("Le point sur le budget".into()),
            compact_transcript: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            edited_transcript: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            system_audio: None,
        };
        db.save_meeting(&meeting).unwrap();
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(std::sync::Mutex::new(None)),
            Box::new(|_| Err("No engine in the editor fixture".into())),
        )
        .unwrap();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let state = Arc::new(AppState::new(
            cmd_tx,
            Arc::new(actor),
            Arc::new(db),
            Arc::new(AtomicU32::new(0)),
        ));
        window.set_active_meeting_id("meeting".into());
        let transcript = Rc::new(RefCell::new(None));
        mount_meeting(&window, &meeting, &transcript);
        Detail {
            window,
            state,
            editor: Editor {
                transcript,
                draft: RefCell::new(None),
            },
            dir,
        }
    }

    impl Detail {
        fn shown(&self) -> String {
            let blocks = self.window.get_meeting_detail_transcript_blocks();
            blocks.row_data(0).unwrap().text.into()
        }

        fn save(&self) {
            let paragraph = self.editor.draft.borrow().clone().unwrap();
            let typed = CorrectedText::parse(&self.window.get_detail_edit_text()).unwrap();
            let result = store(&self.state, "meeting".into(), |state| {
                correct_meeting_paragraph(state, paragraph, typed)
            });
            self.editor.saved(&self.window, result);
        }

        fn undo(&self) {
            let transcript = self.editor.transcript.borrow();
            let last = transcript.as_ref().unwrap().last_correction.clone();
            drop(transcript);
            let result = store(&self.state, "meeting".into(), |state| {
                undo_paragraph_correction(state, last.unwrap())
            });
            self.editor.undone(&self.window, "meeting", result);
        }

        fn break_reload(&self) {
            rusqlite::Connection::open(self.dir.path().join("detail.db"))
                .unwrap()
                .execute("UPDATE meetings SET participants = '\"unreadable\"'", [])
                .unwrap();
        }
    }

    /// SOU-349 AC3 and AC6, as MeetingDetail shows them.
    #[test]
    fn a_saved_correction_is_shown_and_can_be_undone() {
        let detail = detail();
        let window = &detail.window;
        detail.editor.open(window, 0);
        assert!(window.get_detail_edit_open());
        assert_eq!(window.get_detail_edit_text(), "on commence par le bugdet");
        assert!(!window.get_meeting_detail_summary_is_stale());

        window.set_detail_edit_text("on commence par le budget".into());
        detail.save();
        assert!(!window.get_detail_edit_open());
        assert_eq!(detail.shown(), "on commence par le budget");
        assert!(window.get_meeting_detail_summary_is_stale());
        assert_eq!(
            window.get_meeting_detail_correction_undo(),
            CorrectionUndo::Available
        );

        detail.undo();
        assert_eq!(detail.shown(), "on commence par le bugdet");
        assert_eq!(
            window.get_meeting_detail_correction_undo(),
            CorrectionUndo::Unavailable
        );
    }

    #[test]
    fn corrections_follow_each_other_and_undo_takes_back_the_last_one() {
        let detail = detail();
        let window = &detail.window;
        let stored = || -> Vec<String> {
            let meeting = get_meeting(Arc::clone(&detail.state), "meeting".into()).unwrap();
            meeting.segments.into_iter().map(|s| s.text).collect()
        };
        for (opened, typed) in [
            ("on commence par le bugdet", "on commence par le budget"),
            ("on commence par le budget", "on commence avec le budget"),
        ] {
            detail.editor.open(window, 0);
            assert_eq!(window.get_detail_edit_text(), opened);
            window.set_detail_edit_text(typed.into());
            detail.save();
            assert!(!window.get_detail_edit_open(), "{typed}: refused");
        }

        crate::transcript_window::filter_transcript(window, &detail.editor.transcript, "très");
        detail.editor.open(window, 0);
        assert_eq!(window.get_detail_edit_text(), "Très bien.");
        window.set_detail_edit_text("Très bien, merci.".into());
        detail.save();
        assert_eq!(detail.shown(), "Très bien, merci.");
        assert_eq!(
            stored(),
            ["", "on commence avec", "le budget", "Très bien, merci."]
        );

        detail.undo();
        assert_eq!(
            stored(),
            ["", "on commence avec", "le budget", "Très bien."]
        );
    }

    /// SOU-349 AC5.
    #[test]
    fn a_refused_save_keeps_the_editor_open_with_the_typed_text() {
        let detail = detail();
        let window = &detail.window;
        detail.editor.open(window, 0);
        window.set_detail_edit_text("on commence par le budget".into());
        *detail.state.machine.lock().unwrap() = AppStateMachine::RecordingMeeting {
            profile: souffle_lib::engine::default_transcription_profile(),
            session_id: 1,
            meeting_id: "meeting".into(),
        };
        detail.save();
        assert!(window.get_detail_edit_open() && !window.get_detail_edit_busy());
        assert_eq!(window.get_detail_edit_text(), "on commence par le budget");
        assert_eq!(
            window.get_detail_edit_notice(),
            ParagraphEditNotice::MeetingChanged
        );
        assert_eq!(detail.shown(), "on commence par le bugdet");

        *detail.state.machine.lock().unwrap() = AppStateMachine::Idle;
        detail.save();
        assert!(!window.get_detail_edit_open(), "the draft was still there");
        assert_eq!(detail.shown(), "on commence par le budget");
    }

    /// The write goes through, but the meeting cannot be read again after it.
    #[test]
    fn a_stored_undo_ends_even_if_the_meeting_cannot_be_read_again() {
        let detail = detail();
        let window = &detail.window;
        detail.editor.open(window, 0);
        window.set_detail_edit_text("on commence par le budget".into());
        detail.save();

        detail.break_reload();
        window.set_meeting_detail_correction_undo(CorrectionUndo::Running);
        detail.undo();
        assert_eq!(
            window.get_meeting_detail_correction_undo(),
            CorrectionUndo::Unavailable
        );
        let transcript = detail.editor.transcript.borrow();
        assert_eq!(transcript.as_ref().unwrap().last_correction, None);
        drop(transcript);
        detail.editor.open(window, 0);
        assert!(window.get_detail_edit_open(), "nothing runs any more");
    }

    #[test]
    fn a_stored_correction_can_be_undone_even_if_the_meeting_cannot_be_read_again() {
        let detail = detail();
        let window = &detail.window;
        detail.break_reload();
        detail.editor.open(window, 0);
        window.set_detail_edit_text("on commence par le budget".into());
        detail.save();
        assert!(!window.get_detail_edit_open(), "the write went through");
        assert_eq!(
            window.get_meeting_detail_correction_undo(),
            CorrectionUndo::Available
        );
        detail.undo();
        assert_eq!(
            window.get_meeting_detail_correction_undo(),
            CorrectionUndo::Unavailable
        );
    }

    #[test]
    fn an_undo_that_no_longer_applies_says_so() {
        let detail = detail();
        let window = &detail.window;
        detail.editor.open(window, 0);
        window.set_detail_edit_text("on commence par le budget".into());
        detail.save();
        detail
            .state
            .db
            .save_edited_transcript("meeting", Some("Texte relu"))
            .unwrap();
        detail.undo();
        assert_eq!(
            window.get_meeting_detail_correction_undo(),
            CorrectionUndo::Refused
        );
    }
}
