//! The per-segment callbacks of a session, and the incremental persistence
//! of a meeting's final segments.

use std::sync::{Arc, Mutex};

use tracing::warn;

use crate::db::Database;
use crate::engine::TranscriptionSegment;
use crate::pill::LiveTextUpdate;
use crate::pipeline::SegmentCallback;
use crate::progress::ProgressChannel;
use crate::state::MeetingAccumulator;

/// Flush accumulated meeting segments to the DB once this many have piled up
/// since the last flush. Segments are word-level, so this is a few seconds of
/// speech: the upper bound on what a crash can lose.
const MEETING_FLUSH_THRESHOLD: usize = 16;

/// The per-segment callback for meetings: stream to the frontend, accumulate in
/// memory, and periodically flush a batch to the DB for crash durability. Runs
/// on the engine-actor thread (not the realtime audio callback), so the batched
/// DB write is acceptable. The accumulator lock is dropped before the write.
pub(crate) fn build_meeting_on_segment(
    channel: ProgressChannel<TranscriptionSegment>,
    accumulator: Arc<Mutex<Option<MeetingAccumulator>>>,
    db: Arc<Database>,
    flush_lock: Arc<Mutex<()>>,
    write_lease: Option<crate::meeting_access::MeetingLease>,
) -> SegmentCallback {
    Box::new(move |seg| {
        // This callback may outlive the accumulator (abort/stop/timeout).
        let _writer = &write_lease;
        channel.send(seg.clone());

        // Tentatives are live-UI only. Persisting them would write a row
        // that the later final then duplicates.
        if !seg.is_final {
            return;
        }

        {
            let Ok(mut guard) = accumulator.lock() else {
                return;
            };
            let Some(meeting) = guard.as_mut() else {
                return;
            };
            meeting.new_segments.push(seg);
        }
        let Ok(_flushing) = flush_lock.lock() else {
            return;
        };
        persist_unflushed_segments(&accumulator, &db, MEETING_FLUSH_THRESHOLD);
    })
}

/// Append the final segments not yet in the DB once at least `min_pending`
/// have piled up, and return how many were written. The caller must hold the
/// meeting flush lock: it makes this the only writer advancing
/// `persisted_new_count`, so a failed batch can be rolled back and retried,
/// and it keeps a stop from saving the meeting between the slice and the
/// append. The accumulator lock is dropped before the write.
pub(crate) fn persist_unflushed_segments(
    accumulator: &Mutex<Option<MeetingAccumulator>>,
    db: &Database,
    min_pending: usize,
) -> usize {
    let (id, segments, start, advanced_to, batch_lease) = {
        let Ok(mut guard) = accumulator.lock() else {
            return 0;
        };
        let Some(meeting) = guard.as_mut() else {
            return 0;
        };
        let unpersisted = meeting.new_segments.len() - meeting.persisted_new_count;
        if unpersisted == 0 || unpersisted < min_pending {
            return 0;
        }
        let start = (meeting.existing_segments.len() + meeting.persisted_new_count) as i64;
        let slice = meeting.new_segments[meeting.persisted_new_count..].to_vec();
        meeting.persisted_new_count = meeting.new_segments.len();
        (
            meeting.id.clone(),
            slice,
            start,
            meeting.persisted_new_count,
            meeting.write_lease.clone(),
        )
    };

    let written = match db.append_segments(&id, &segments, start) {
        Ok(()) => segments.len(),
        Err(e) => {
            warn!("Incremental meeting segment flush failed: {e}");
            // Roll the counter back so this batch is retried on the next flush
            // instead of being permanently skipped, which would otherwise widen
            // the crash-loss window beyond one batch. The flush lock keeps any
            // other writer from advancing persisted_new_count meanwhile; the
            // equality check below only guards against the accumulator having
            // been taken (and possibly replaced) by a concurrent stop.
            if let Ok(mut guard) = accumulator.lock()
                && let Some(meeting) = guard.as_mut()
                && meeting.id == id
                && meeting.persisted_new_count == advanced_to
            {
                meeting.persisted_new_count -= segments.len();
            }
            0
        }
    };
    drop(batch_lease);
    written
}

/// Running accumulation for the pill's live-text preview: the cumulative
/// final-segment text (mirrors the frontend's own transcript join logic).
#[derive(Default)]
struct DictationLiveTextState {
    accumulated: String,
}

impl DictationLiveTextState {
    /// Take a segment in and tell what the pill should show after it. A final
    /// is accumulated here whether or not the pill ends up showing it.
    fn absorb(&mut self, text: &str, is_final: bool, echo: bool) -> LiveTextUpdate {
        if !is_final {
            let preview = dictation_live_preview(&self.accumulated, text);
            return LiveTextUpdate {
                text: crate::pill::hud_live_text(&preview, echo),
                provisional: if echo {
                    text.to_string()
                } else {
                    String::new()
                },
                confirmed: crate::pill::hud_live_text(&self.accumulated, echo),
            };
        }
        if !self.accumulated.is_empty()
            && !self.accumulated.ends_with(' ')
            && !text.starts_with(' ')
        {
            self.accumulated.push(' ');
        }
        self.accumulated.push_str(text);
        let confirmed = crate::pill::hud_live_text(&self.accumulated, echo);
        LiveTextUpdate {
            text: confirmed.clone(),
            provisional: String::new(),
            confirmed,
        }
    }
}

/// Confirmed text plus the current pending word, for the pill preview only.
/// Does not mutate `accumulated`, so paste still uses confirmed finals.
fn dictation_live_preview(accumulated: &str, tentative: &str) -> String {
    if tentative.is_empty() {
        accumulated.to_string()
    } else if accumulated.is_empty() {
        tentative.to_string()
    } else if accumulated.ends_with(' ') || tentative.starts_with(' ') {
        format!("{accumulated}{tentative}")
    } else {
        format!("{accumulated} {tentative}")
    }
}

/// The per-segment callback for dictation: forward every segment to the main
/// window's channel as it arrives, accumulate the finals, and stage what the
/// native HUD should show. The HUD is only updated at the end of the engine
/// step, by `pill::commit_live_text`, with the last staged update. Meetings
/// do not go through this path: their own `build_meeting_on_segment` never
/// touches live text.
pub(crate) fn build_dictation_on_segment(
    channel: ProgressChannel<TranscriptionSegment>,
) -> SegmentCallback {
    let live_text = Mutex::new(DictationLiveTextState::default());
    Box::new(move |seg| {
        let is_final = seg.is_final;
        let text = seg.text.clone();
        channel.send(seg);

        let Ok(mut state) = live_text.lock() else {
            return;
        };
        let update = state.absorb(&text, is_final, crate::pill::live_echo());
        drop(state);
        crate::pill::stage_live_text(update);
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DictationLiveTextState, MEETING_FLUSH_THRESHOLD, build_dictation_on_segment,
        build_meeting_on_segment, dictation_live_preview, persist_unflushed_segments,
    };
    use crate::db::Database;
    use crate::engine::{TranscriptionSegment, default_transcription_profile};
    use crate::pill::{LiveTextThrottle, LiveTextUpdate};
    use crate::pipeline::SegmentCallback;
    use crate::progress::ProgressChannel;
    use crate::session::start::meeting_header;
    use crate::state::MeetingAccumulator;
    use crate::test_helpers::fixtures::test_db;
    use chrono::Utc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn test_segment(text: &str, is_final: bool) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.to_string(),
            start_time: 0.0,
            end_time: 0.0,
            is_final,
            language: None,
            confidence: None,
            speaker: None,
        }
    }

    #[test]
    fn build_meeting_on_segment_rolls_back_persisted_count_on_flush_failure() {
        // No upsert_meeting_header call for this id: the meetings row does not
        // exist, so append_segments fails on the segments.meeting_id foreign
        // key, exercising the same failure the fix guards against.
        let (db, _dir) = test_db();
        let db = Arc::new(db);

        let accumulator = Arc::new(Mutex::new(Some(MeetingAccumulator {
            write_lease: None,
            id: "missing-meeting".to_string(),
            title: "Ghost".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at: Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        })));

        let channel: ProgressChannel<TranscriptionSegment> = ProgressChannel::new(|_| {});
        let on_segment = build_meeting_on_segment(
            channel,
            Arc::clone(&accumulator),
            db,
            Arc::new(Mutex::new(())),
            None,
        );

        for i in 0..MEETING_FLUSH_THRESHOLD {
            on_segment(TranscriptionSegment {
                text: format!("segment {i}"),
                start_time: i as f64,
                end_time: i as f64 + 1.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: None,
            });
        }

        let guard = accumulator.lock().unwrap();
        let meeting = guard.as_ref().unwrap();
        assert_eq!(meeting.new_segments.len(), MEETING_FLUSH_THRESHOLD);
        assert_eq!(
            meeting.persisted_new_count, 0,
            "flush failed (FK violation) so the batch must be retried, not lost"
        );
    }

    #[test]
    fn build_meeting_on_segment_skips_non_finals_for_persistence() {
        let (db, _dir) = test_db();
        let db = Arc::new(db);

        let accumulator = Arc::new(Mutex::new(Some(MeetingAccumulator {
            write_lease: None,
            id: "live-only".to_string(),
            title: "Live".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at: Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        })));

        let channel: ProgressChannel<TranscriptionSegment> = ProgressChannel::new(|_| {});
        let on_segment = build_meeting_on_segment(
            channel,
            Arc::clone(&accumulator),
            db,
            Arc::new(Mutex::new(())),
            None,
        );

        on_segment(test_segment("pending", false));
        on_segment(test_segment("hello", true));
        on_segment(test_segment("world", false));

        let guard = accumulator.lock().unwrap();
        let meeting = guard.as_ref().unwrap();
        assert_eq!(meeting.new_segments.len(), 1);
        assert_eq!(meeting.new_segments[0].text, "hello");
        assert!(meeting.new_segments[0].is_final);
        assert_eq!(meeting.persisted_new_count, 0);
    }

    fn live_accumulator(id: &str) -> MeetingAccumulator {
        MeetingAccumulator {
            write_lease: None,
            id: id.to_string(),
            title: "Live".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at: Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        }
    }

    fn timed_segment(i: usize, is_final: bool) -> TranscriptionSegment {
        TranscriptionSegment {
            text: format!("segment {i}"),
            start_time: i as f64,
            end_time: i as f64 + 0.5,
            is_final,
            language: None,
            confidence: None,
            speaker: None,
        }
    }

    #[test]
    fn on_demand_flush_persists_the_unflushed_finals_once() {
        let (db, _dir) = test_db();
        let db = Arc::new(db);
        let accumulator = live_accumulator("live-flush");
        db.upsert_meeting_header(&meeting_header(&accumulator))
            .unwrap();
        let accumulator = Arc::new(Mutex::new(Some(accumulator)));
        let channel: ProgressChannel<TranscriptionSegment> = ProgressChannel::new(|_| {});
        let on_segment = build_meeting_on_segment(
            channel,
            Arc::clone(&accumulator),
            Arc::clone(&db),
            Arc::new(Mutex::new(())),
            None,
        );

        for i in 0..3 {
            on_segment(timed_segment(i, true));
        }
        on_segment(timed_segment(3, false));
        assert!(db.load_meeting("live-flush").unwrap().segments.is_empty());

        assert_eq!(persist_unflushed_segments(&accumulator, &db, 1), 3);
        let flushed = db.load_meeting("live-flush").unwrap().segments;
        assert_eq!(
            flushed.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            ["segment 0", "segment 1", "segment 2"],
            "finals only, the tentative stays out"
        );
        {
            let guard = accumulator.lock().unwrap();
            let meeting = guard.as_ref().unwrap();
            assert_eq!(meeting.persisted_new_count, meeting.new_segments.len());
        }
        assert_eq!(persist_unflushed_segments(&accumulator, &db, 1), 0);

        for i in 3..3 + MEETING_FLUSH_THRESHOLD {
            on_segment(timed_segment(i, true));
        }
        let segments = db.load_meeting("live-flush").unwrap().segments;
        assert_eq!(
            segments.len(),
            3 + MEETING_FLUSH_THRESHOLD,
            "no duplicate rows"
        );
        for (i, segment) in segments.iter().enumerate() {
            assert_eq!(segment.text, format!("segment {i}"));
            assert_eq!(segment.start_time, i as f64, "timestamps kept as recorded");
        }
    }

    #[test]
    fn on_demand_flush_failure_is_retried() {
        let (db, _dir) = test_db();
        let accumulator = Mutex::new(Some(live_accumulator("missing-meeting")));
        accumulator
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .new_segments
            .push(timed_segment(0, true));

        assert_eq!(persist_unflushed_segments(&accumulator, &db, 1), 0);
        assert_eq!(
            accumulator
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .persisted_new_count,
            0
        );
    }

    #[test]
    fn dictation_live_preview_joins_confirmed_and_tentative() {
        assert_eq!(dictation_live_preview("", "hello"), "hello");
        assert_eq!(dictation_live_preview("hello", ""), "hello");
        assert_eq!(dictation_live_preview("hello", "world"), "hello world");
        assert_eq!(dictation_live_preview("hello ", "world"), "hello world");
        assert_eq!(dictation_live_preview("hello", " world"), "hello world");
    }

    struct LiveMeeting {
        db: Arc<Database>,
        accumulator: Arc<Mutex<Option<MeetingAccumulator>>>,
        sent: Arc<Mutex<Vec<TranscriptionSegment>>>,
        on_segment: SegmentCallback,
        _dir: tempfile::TempDir,
    }

    /// A meeting whose header is on disk, wired to the shipped callback.
    fn live_meeting(id: &str) -> LiveMeeting {
        let (db, dir) = test_db();
        let db = Arc::new(db);
        let accumulator = live_accumulator(id);
        db.upsert_meeting_header(&meeting_header(&accumulator))
            .unwrap();
        let accumulator = Arc::new(Mutex::new(Some(accumulator)));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&sent);
        let channel = ProgressChannel::new(move |segment| sink.lock().unwrap().push(segment));
        let on_segment = build_meeting_on_segment(
            channel,
            Arc::clone(&accumulator),
            Arc::clone(&db),
            Arc::new(Mutex::new(())),
            None,
        );
        LiveMeeting {
            db,
            accumulator,
            sent,
            on_segment,
            _dir: dir,
        }
    }

    fn start_times(segments: &[TranscriptionSegment]) -> Vec<f64> {
        segments.iter().map(|s| s.start_time).collect()
    }

    #[test]
    fn finals_accumulate_in_arrival_order_with_their_timestamps() {
        let meeting = live_meeting("accumulate");

        for (i, is_final) in [(5, true), (2, false), (1, true), (9, true)] {
            (meeting.on_segment)(timed_segment(i, is_final));
        }

        assert_eq!(
            start_times(&meeting.sent.lock().unwrap()),
            [5.0, 2.0, 1.0, 9.0],
            "every segment reaches the UI, tentatives included, as it arrived"
        );
        let guard = meeting.accumulator.lock().unwrap();
        let accumulated = &guard.as_ref().unwrap().new_segments;
        assert_eq!(
            start_times(accumulated),
            [5.0, 1.0, 9.0],
            "finals are kept in arrival order, never sorted or dropped"
        );
        assert_eq!(
            accumulated.iter().map(|s| s.end_time).collect::<Vec<_>>(),
            [5.5, 1.5, 9.5]
        );
        assert_eq!(guard.as_ref().unwrap().persisted_new_count, 0);
        assert!(
            meeting
                .db
                .load_meeting("accumulate")
                .unwrap()
                .segments
                .is_empty(),
            "nothing is written below the flush threshold"
        );
    }

    #[test]
    fn the_batch_is_flushed_when_the_threshold_is_reached_not_before() {
        let meeting = live_meeting("threshold");
        let persisted = || {
            let guard = meeting.accumulator.lock().unwrap();
            guard.as_ref().unwrap().persisted_new_count
        };
        let on_disk = || meeting.db.load_meeting("threshold").unwrap().segments.len();

        for i in 0..MEETING_FLUSH_THRESHOLD - 1 {
            (meeting.on_segment)(timed_segment(i, true));
        }
        assert_eq!((persisted(), on_disk()), (0, 0));

        (meeting.on_segment)(timed_segment(MEETING_FLUSH_THRESHOLD - 1, true));
        assert_eq!(
            (persisted(), on_disk()),
            (MEETING_FLUSH_THRESHOLD, MEETING_FLUSH_THRESHOLD)
        );

        (meeting.on_segment)(timed_segment(MEETING_FLUSH_THRESHOLD, true));
        assert_eq!(
            (persisted(), on_disk()),
            (MEETING_FLUSH_THRESHOLD, MEETING_FLUSH_THRESHOLD),
            "the next batch starts counting from zero"
        );
    }

    /// A live paragraph edit patches the accumulator under its lock. A
    /// segment arriving meanwhile waits for that lock only, lands after the
    /// edited ones, and the flush writes the edited text.
    #[test]
    fn a_segment_received_during_a_live_edit_is_kept_and_flushes_the_edit() {
        let LiveMeeting {
            db,
            accumulator,
            sent,
            on_segment,
            _dir,
        } = live_meeting("live-edit");
        for i in 0..3 {
            on_segment(timed_segment(i, true));
        }

        let mut editing = accumulator.lock().unwrap();
        let on_segment = std::thread::scope(|scope| {
            let arriving = scope.spawn(move || {
                on_segment(timed_segment(3, true));
                on_segment
            });
            // The UI gets the segment before the callback asks for the
            // accumulator: from here it is waiting on the edit.
            while sent.lock().unwrap().len() < 4 {
                std::thread::yield_now();
            }
            let meeting = editing.as_mut().unwrap();
            assert_eq!(meeting.new_segments.len(), 3);
            meeting.new_segments[1].text = "edited".to_string();
            drop(editing);
            arriving.join().unwrap()
        });
        {
            let guard = accumulator.lock().unwrap();
            let meeting = guard.as_ref().unwrap();
            assert_eq!(start_times(&meeting.new_segments), [0.0, 1.0, 2.0, 3.0]);
            assert_eq!(meeting.new_segments[1].text, "edited");
            assert_eq!(meeting.persisted_new_count, 0);
        }

        for i in 4..MEETING_FLUSH_THRESHOLD {
            on_segment(timed_segment(i, true));
        }
        let flushed = db.load_meeting("live-edit").unwrap().segments;
        assert_eq!(flushed.len(), MEETING_FLUSH_THRESHOLD);
        for (i, segment) in flushed.iter().enumerate() {
            let expected = if i == 1 {
                "edited".to_string()
            } else {
                format!("segment {i}")
            };
            assert_eq!(segment.text, expected);
            assert_eq!(segment.start_time, i as f64, "timestamps kept as recorded");
        }
    }

    #[test]
    fn the_dictation_callback_forwards_every_segment_as_it_arrived() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&sent);
        let on_segment = build_dictation_on_segment(ProgressChannel::new(
            move |segment: TranscriptionSegment| sink.lock().unwrap().push(segment),
        ));

        on_segment(test_segment("hel", false));
        on_segment(test_segment("hello", true));
        on_segment(test_segment("wor", false));
        on_segment(test_segment("world", true));

        let sent = sent.lock().unwrap();
        assert_eq!(
            sent.iter()
                .map(|s| (s.text.as_str(), s.is_final))
                .collect::<Vec<_>>(),
            [
                ("hel", false),
                ("hello", true),
                ("wor", false),
                ("world", true)
            ]
        );
    }

    /// The dictation's segments, as (text, is_final, engine step).
    const DICTATED: [(&str, bool, u32); 7] = [
        ("hello", false, 0),
        ("hello", true, 1),
        ("world", false, 1),
        ("world", true, 2),
        ("again", false, 2),
        ("again", true, 3),
        ("", false, 3),
    ];

    /// Run [`DICTATED`] with `step` between two engine steps. Returns the
    /// accumulated text and what the pill was sent.
    fn dictate(step: Duration) -> (String, Vec<LiveTextUpdate>) {
        let mut state = DictationLiveTextState::default();
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        let mut sent = Vec::new();
        for index in 0..=3u32 {
            for (text, is_final, _) in DICTATED.iter().filter(|(_, _, at)| *at == index) {
                throttle.stage(state.absorb(text, *is_final, true));
            }
            sent.extend(throttle.commit(t0 + step * index));
        }
        (state.accumulated, sent)
    }

    #[test]
    fn a_final_skipped_by_the_throttle_is_still_accumulated() {
        // SOU-084: what is not shown is never dropped from the text.
        let (spaced, shown_spaced) = dictate(Duration::from_millis(200));
        let (rushed, shown_rushed) = dictate(Duration::from_millis(10));
        assert_eq!(shown_spaced.len(), 4, "every step is shown when spaced");
        assert_eq!(shown_rushed.len(), 1, "only the first step is shown");
        assert_eq!(rushed, "hello world again");
        assert_eq!(rushed, spaced);
    }

    #[test]
    fn a_word_closing_and_the_next_opening_show_as_one_preview() {
        // The engine emits the final of the previous word and the preview of
        // the new one back to back (`KyutaiEngine::open_word`).
        let mut state = DictationLiveTextState::default();
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        throttle.stage(state.absorb("hello", false, true));
        let first = throttle.commit(t0).expect("the first word shows at once");
        assert_eq!(
            (first.text.as_str(), first.provisional.as_str()),
            ("hello", "hello")
        );

        throttle.stage(state.absorb("hello", true, true));
        throttle.stage(state.absorb("world", false, true));
        let shown = throttle
            .commit(t0 + Duration::from_millis(200))
            .expect("the step is due");
        assert_eq!(shown.text, "hello world");
        assert_eq!(shown.provisional, "world");
        assert_eq!(state.accumulated, "hello");
    }

    #[test]
    fn with_the_echo_off_only_the_word_count_is_staged() {
        let mut state = DictationLiveTextState::default();
        state.absorb("hello", true, false);
        let update = state.absorb("world", false, false);
        assert_eq!(
            update.text,
            crate::pill::hud_live_text("hello world", false)
        );
        assert_eq!(update.confirmed, crate::pill::hud_live_text("hello", false));
        assert!(update.provisional.is_empty());
        assert!(!update.text.contains("hello"));
        assert_eq!(state.accumulated, "hello");
    }
}
