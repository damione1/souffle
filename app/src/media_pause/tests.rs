//! Nothing here reads or commands what the Mac plays: the holder is either a
//! shell stand-in that writes down its orders, or the real script on a media
//! made of two files.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use super::holder::{self, Holder};
use super::keeper::{Keeper, Surroundings};
use super::{Event, Recording};

const PLAYER: i32 = 4242;

fn wait_for<T: PartialEq + std::fmt::Debug>(expected: T, read: impl Fn() -> T) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while read() != expected && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(read(), expected);
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

mod keeping {
    use super::*;

    const MUSIC: &str = "/Applications/Spotify.app";
    const CALL: &str = "/Applications/zoom.us.app";

    struct FakeMac {
        wanted: Vec<Recording>,
        player: Option<PathBuf>,
        on_microphone: Option<Vec<Option<PathBuf>>>,
        on_speakers: Arc<AtomicBool>,
        next_dictation: Arc<AtomicBool>,
        script: &'static str,
        log: PathBuf,
    }

    impl Surroundings for FakeMac {
        fn wants_pause(&self, recording: Recording) -> bool {
            self.wanted.contains(&recording)
        }
        fn next_dictation_waits(&self) -> bool {
            self.next_dictation.load(Ordering::SeqCst)
        }
        fn holder_command(&self) -> Option<Command> {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", self.script, "holder"]).arg(&self.log);
            Some(command)
        }
        fn apps_on_microphone(&self) -> Option<Vec<Option<PathBuf>>> {
            self.on_microphone.clone()
        }
        fn app_of(&self, pid: i32) -> Option<PathBuf> {
            assert_eq!(pid, PLAYER);
            self.player.clone()
        }
        fn plays_on_speakers(&self) -> bool {
            self.on_speakers.load(Ordering::SeqCst)
        }
    }

    const OBEYS: &str = r#"echo start >> "$1"; echo 4242
        while read order; do echo "$order" >> "$1"; done; echo end >> "$1""#;

    struct Desk {
        events: Sender<Event>,
        keeper: std::thread::JoinHandle<()>,
        on_speakers: Arc<AtomicBool>,
        next_dictation: Arc<AtomicBool>,
        log: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Desk {
        fn new(grace: Duration, change: impl FnOnce(&mut FakeMac)) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut mac = FakeMac {
                wanted: vec![Recording::Dictation, Recording::Meeting],
                player: Some(MUSIC.into()),
                on_microphone: Some(Vec::new()),
                on_speakers: Arc::default(),
                next_dictation: Arc::default(),
                script: OBEYS,
                log: dir.path().join("log"),
            };
            change(&mut mac);
            let on_speakers = Arc::clone(&mac.on_speakers);
            let next_dictation = Arc::clone(&mac.next_dictation);
            let log = mac.log.clone();
            let (events, inbox) = crossbeam_channel::unbounded();
            let keeper = std::thread::spawn(move || Keeper::new(mac, grace).run(&inbox));
            Self {
                events,
                keeper,
                on_speakers,
                next_dictation,
                log,
                _dir: dir,
            }
        }

        fn quick() -> Self {
            Self::new(Duration::from_millis(20), |_| {})
        }

        fn begins(&self, id: u64, recording: Recording) {
            self.events.send(Event::Began { id, recording }).unwrap();
        }

        fn ends(&self) {
            self.events.send(Event::Ended).unwrap();
        }

        fn saw(&self, expected: &[&str]) {
            wait_for(
                expected.iter().map(|line| (*line).to_string()).collect(),
                || lines(&self.log),
            );
        }

        /// Everything the holders were told, once every event was handled.
        fn close(self) -> Vec<String> {
            drop(self.events);
            self.keeper.join().unwrap();
            lines(&self.log)
        }
    }

    fn left_alone(recording: Recording, change: impl FnOnce(&mut FakeMac)) {
        let desk = Desk::new(Duration::ZERO, change);
        desk.begins(1, recording);
        desk.saw(&["start", "end"]);
        desk.ends();
        assert_eq!(desk.close(), ["start", "end"], "{recording:?}");
    }

    /// SOU-440 AC2, AC4, AC15.
    #[test]
    fn what_plays_is_paused_then_given_back() {
        for recording in [Recording::Dictation, Recording::Meeting] {
            let desk = Desk::quick();
            desk.begins(1, recording);
            desk.saw(&["start", "pause"]);
            desk.ends();
            desk.saw(&["start", "pause", "resume", "end"]);
            desk.ends();
            assert_eq!(desk.close().len(), 4, "a second end gives nothing back");
        }
    }

    /// SOU-440 AC1, AC9.
    #[test]
    fn no_process_starts_for_a_recording_whose_switch_is_off() {
        for (wanted, recording) in [
            (vec![], Recording::Dictation),
            (vec![], Recording::Meeting),
            (vec![Recording::Dictation], Recording::Meeting),
        ] {
            let desk = Desk::new(Duration::ZERO, |mac| mac.wanted = wanted);
            desk.begins(1, recording);
            desk.ends();
            assert!(desk.close().is_empty(), "{recording:?}");
        }
    }

    /// SOU-440 AC8.
    #[test]
    fn a_dictation_leaves_everything_alone_during_a_call() {
        for on_microphone in [
            Some(vec![Some(CALL.into())]),
            Some(vec![Some(MUSIC.into())]),
            Some(vec![None]),
            None,
        ] {
            left_alone(Recording::Dictation, |mac| {
                mac.on_microphone = on_microphone
            });
        }
    }

    /// SOU-440 AC12.
    #[test]
    fn a_meeting_pauses_the_music_and_not_the_call_of_another_app() {
        let desk = Desk::new(Duration::ZERO, |mac| {
            mac.on_microphone = Some(vec![Some(CALL.into())]);
        });
        desk.begins(1, Recording::Meeting);
        desk.saw(&["start", "pause"]);
    }

    /// SOU-440 AC13.
    #[test]
    fn a_meeting_leaves_alone_an_app_in_the_call_or_unknown() {
        left_alone(Recording::Meeting, |mac| {
            mac.on_microphone = Some(vec![Some(CALL.into()), Some(MUSIC.into())]);
        });
        left_alone(Recording::Meeting, |mac| {
            mac.on_microphone = Some(vec![Some(CALL.into()), None]);
        });
        left_alone(Recording::Meeting, |mac| mac.on_microphone = None);
        left_alone(Recording::Meeting, |mac| mac.player = None);
    }

    /// SOU-440 AC7.
    #[test]
    fn chained_dictations_keep_one_pause() {
        let desk = Desk::new(Duration::from_secs(2), |_| {});
        for id in 1..=3 {
            desk.begins(id, Recording::Dictation);
            desk.saw(&["start", "pause"]);
            desk.ends();
            std::thread::sleep(Duration::from_millis(200));
            desk.saw(&["start", "pause"]);
        }
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    /// SOU-440 AC7: the previous one can take longer than the grace to end.
    #[test]
    fn a_dictation_that_waits_for_the_previous_one_keeps_its_pause() {
        let desk = Desk::quick();
        desk.next_dictation.store(true, Ordering::SeqCst);
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        desk.ends();
        std::thread::sleep(Duration::from_millis(300));
        desk.saw(&["start", "pause"]);

        desk.next_dictation.store(false, Ordering::SeqCst);
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    /// A video paused for a dictation may be what the meeting records.
    #[test]
    fn a_meeting_right_after_a_dictation_starts_from_its_own_reading() {
        let desk = Desk::new(Duration::from_secs(60), |mac| {
            mac.wanted = vec![Recording::Dictation];
        });
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        desk.ends();
        desk.begins(2, Recording::Meeting);
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    /// SOU-440 AC14, AC17.
    #[test]
    fn a_dictation_refused_during_a_meeting_changes_nothing() {
        let desk = Desk::quick();
        desk.begins(1, Recording::Meeting);
        desk.saw(&["start", "pause"]);
        desk.begins(2, Recording::Dictation);
        desk.events.send(Event::StartFailed { id: 2 }).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        desk.saw(&["start", "pause"]);
        desk.ends();
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    /// SOU-440 AC14: what starts to play later may be what it records.
    #[test]
    fn a_meeting_that_paused_nothing_does_not_look_again() {
        let desk = Desk::new(Duration::ZERO, |mac| {
            mac.script = r#"echo start >> "$1""#;
        });
        desk.begins(1, Recording::Meeting);
        desk.saw(&["start"]);
        desk.begins(2, Recording::Dictation);
        desk.ends();
        assert_eq!(desk.close(), ["start"]);
    }

    /// SOU-440 AC4.
    #[test]
    fn a_start_that_fails_gives_the_media_back() {
        let desk = Desk::quick();
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        desk.events.send(Event::StartFailed { id: 1 }).unwrap();
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    #[test]
    fn a_recording_over_before_the_reading_pauses_nothing() {
        let desk = Desk::new(Duration::ZERO, |mac| {
            mac.script = r#"echo start >> "$1"; sleep 0.3; echo 4242
                while read order; do echo "$order" >> "$1"; done; echo end >> "$1""#;
        });
        desk.begins(1, Recording::Dictation);
        desk.ends();
        assert_eq!(desk.close(), ["start", "end"]);
    }

    /// SOU-440 AC11.
    #[test]
    fn nothing_resumes_aloud_when_the_headphones_came_off() {
        for (before, after, order) in [
            (false, true, "leave"),
            (true, true, "resume"),
            (true, false, "resume"),
        ] {
            let desk = Desk::quick();
            desk.on_speakers.store(before, Ordering::SeqCst);
            desk.begins(1, Recording::Dictation);
            desk.saw(&["start", "pause"]);
            desk.on_speakers.store(after, Ordering::SeqCst);
            desk.ends();
            desk.saw(&["start", "pause", order, "end"]);
        }
    }

    /// SOU-440 AC3, AC20: what cannot be read is left alone, and the next
    /// recording is served as usual.
    #[test]
    fn a_holder_that_fails_or_never_answers_pauses_nothing() {
        for script in [
            r#"echo $$ >> "$1"; exit 1"#,
            r#"echo $$ >> "$1"; echo nonsense; exec sleep 60"#,
            r#"echo $$ >> "$1"; exec sleep 60"#,
        ] {
            let desk = Desk::new(Duration::ZERO, |mac| mac.script = script);
            desk.begins(1, Recording::Dictation);
            desk.ends();
            desk.begins(2, Recording::Dictation);
            desk.ends();
            let started = desk.close();
            assert_eq!(started.len(), 2, "{script}");
            for pid in started {
                // SAFETY: signal 0 only asks whether the process exists.
                let gone = unsafe { libc::kill(pid.parse().unwrap(), 0) } == -1;
                assert!(gone, "{script}");
            }
        }
    }
}

/// The shipped script, with `run` replaced so it never loads MediaRemote.
#[cfg(feature = "private-media")]
mod script {
    use super::*;

    const FAKE_MEDIA: &str = r"
        function fakeMedia(folder, hangsAfter) {
            const utf8 = $.NSUTF8StringEncoding;
            const load = (name) => ObjC.unwrap(
                $.NSString.stringWithContentsOfFileEncodingError(folder + name, utf8, null)) || '';
            const save = (name, text) =>
                $(text).writeToFileAtomicallyEncodingError(folder + name, true, utf8, null);
            let reads = 0;
            return {
                read() {
                    if (reads === hangsAfter) $.NSThread.sleepForTimeInterval(60);
                    reads += 1;
                    const now = JSON.parse(load('media'));
                    save('reads', load('reads') + 'read\n');
                    return now;
                },
                send(command) {
                    save('sent', load('sent') + command + '\n');
                    const now = JSON.parse(load('media'));
                    now.playing = command === 0;
                    save('media', JSON.stringify(now));
                },
            };
        }";

    /// Reads made once the pause is confirmed and its position known.
    const READS_TO_HOLD: usize = 4;
    const NEVER: i32 = -1;

    struct Media(tempfile::TempDir);

    impl Media {
        fn playing() -> Self {
            let media = Self(tempfile::tempdir().unwrap());
            media.becomes(true, PLAYER, "Song", 10.0);
            media
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        fn becomes(&self, playing: bool, pid: i32, title: &str, elapsed: f64) {
            let now = serde_json::json!({
                "playing": playing, "pid": pid, "title": title, "elapsed": elapsed,
            });
            let next = self.path("next");
            std::fs::write(&next, now.to_string()).unwrap();
            std::fs::rename(next, self.path("media")).unwrap();
        }

        /// 0 is play and 1 is pause.
        fn sent(&self) -> Vec<String> {
            lines(&self.path("sent"))
        }

        fn holder(&self, limit: u32, hangs_after: i32) -> Result<Option<Holder>, String> {
            let shipped = holder::SCRIPT.unwrap();
            let folder = format!("{}/", self.0.path().display());
            Holder::start(holder::running(&format!(
                "{shipped}{FAKE_MEDIA}
                function run() {{ hold(fakeMedia('{folder}', {hangs_after}), {limit}); }}"
            )))
        }

        fn paused(&self) -> Holder {
            let mut holder = self.holder(30, NEVER).unwrap().unwrap();
            holder.order("pause");
            wait_for(READS_TO_HOLD, || lines(&self.path("reads")).len());
            assert_eq!(self.sent(), ["1"]);
            holder
        }
    }

    /// SOU-440 AC2, AC4.
    #[test]
    fn it_names_the_player_then_pauses_and_resumes_it() {
        let media = Media::playing();
        let mut holder = media.paused();
        assert_eq!(holder.player, PLAYER);
        holder.order("resume");
        holder.finish();
        assert_eq!(media.sent(), ["1", "0"]);
    }

    /// SOU-440 AC3.
    #[test]
    fn it_sends_nothing_when_nothing_plays() {
        let media = Media::playing();
        media.becomes(false, PLAYER, "Song", 10.0);
        assert!(media.holder(30, NEVER).unwrap().is_none());
        assert!(media.sent().is_empty());
    }

    #[test]
    fn it_sends_nothing_when_the_player_changed_before_the_order() {
        for (playing, pid) in [(false, PLAYER), (true, 7)] {
            let media = Media::playing();
            let mut holder = media.holder(30, NEVER).unwrap().unwrap();
            media.becomes(playing, pid, "Song", 10.0);
            holder.order("pause");
            holder.order("resume");
            holder.finish();
            assert!(media.sent().is_empty());
        }
    }

    /// SOU-440 AC5.
    #[test]
    fn it_leaves_a_media_the_person_touched() {
        for (what, playing, pid, title, elapsed) in [
            ("started again", true, PLAYER, "Song", 10.0),
            ("listened to, then stopped", false, PLAYER, "Song", 12.0),
            ("moved back", false, PLAYER, "Song", 1.0),
            ("changed", false, PLAYER, "Other song", 10.0),
            ("left for another player", false, 7, "Song", 10.0),
        ] {
            let media = Media::playing();
            let mut holder = media.paused();
            media.becomes(playing, pid, title, elapsed);
            holder.order("resume");
            holder.finish();
            assert_eq!(media.sent(), ["1"], "{what}");
        }
    }

    /// Until they pause, players can go on giving the position they started
    /// from. The one they stopped at comes late.
    #[test]
    fn it_resumes_a_media_whose_position_settled_after_the_pause() {
        let media = Media::playing();
        let mut holder = media.holder(30, NEVER).unwrap().unwrap();
        holder.order("pause");
        wait_for(vec!["1".to_string()], || media.sent());
        std::thread::sleep(Duration::from_millis(300));
        media.becomes(false, PLAYER, "Song", 95.0);
        wait_for(READS_TO_HOLD, || lines(&media.path("reads")).len());
        media.becomes(false, PLAYER, "Song", 95.4);
        holder.order("resume");
        holder.finish();
        assert_eq!(media.sent(), ["1", "0"]);
    }

    /// SOU-440 AC11.
    #[test]
    fn it_leaves_the_media_paused_when_told_to() {
        let media = Media::playing();
        let mut holder = media.paused();
        holder.order("leave");
        holder.finish();
        assert_eq!(media.sent(), ["1"]);
    }

    /// SOU-440 AC6, AC19: its input closes when the app dies.
    #[test]
    fn it_gives_the_media_back_when_the_app_is_gone() {
        let media = Media::playing();
        drop(media.paused());
        wait_for(vec!["1".to_string(), "0".to_string()], || media.sent());

        let never_ordered = Media::playing();
        never_ordered.holder(30, NEVER).unwrap().unwrap().finish();
        assert!(never_ordered.sent().is_empty());
    }

    /// SOU-440 AC6: the app can go right after the order, before the pause is
    /// confirmed.
    #[test]
    fn it_gives_back_a_pause_the_app_did_not_live_to_see() {
        let media = Media::playing();
        let mut holder = media.holder(30, NEVER).unwrap().unwrap();
        holder.order("pause");
        drop(holder);
        wait_for(vec!["1".to_string(), "0".to_string()], || media.sent());
    }

    /// SOU-440 AC19.
    #[test]
    fn a_call_that_hangs_ends_it_in_every_phase() {
        let media = Media::playing();
        let error = media.holder(1, 0).err().unwrap();
        assert!(error.contains("signal: 14"), "{error}");

        for hangs_after in [1, 2, 3] {
            let media = Media::playing();
            let mut holder = media.holder(3, hangs_after).unwrap().unwrap();
            holder.order("pause");
            let asked = Instant::now();
            holder.finish();
            assert!(
                asked.elapsed() < Duration::from_secs(8),
                "hung after {hangs_after} reads"
            );
        }
    }

    /// SOU-440 AC20.
    #[test]
    fn nothing_from_outside_reaches_it() {
        let shipped = holder::command().unwrap();
        assert_eq!(shipped.get_program(), "/usr/bin/osascript");
        let args: Vec<_> = shipped.get_args().collect();
        assert_eq!(args, ["-l", "JavaScript", "-e", holder::SCRIPT.unwrap()]);

        assert!(std::env::vars().any(|(name, _)| name.starts_with("CARGO")));
        let seen = holder::running(
            "ObjC.import('Foundation'); $.NSProcessInfo.processInfo.environment.description.js",
        )
        .output()
        .unwrap();
        let seen = String::from_utf8(seen.stdout).unwrap();
        assert!(seen.contains('{') && !seen.contains("CARGO"), "{seen}");
    }

    #[test]
    fn a_missing_program_is_an_error_and_not_a_panic() {
        assert!(Holder::start(Command::new("/nonexistent/osascript")).is_err());
    }
}

/// SOU-440 AC4: every way out of a recording that the machine accepts.
mod ends {
    use super::*;
    use crate::engine::default_transcription_profile;
    use crate::state::AppState;
    use crate::state_machine::{AppStateMachine, EngineAfterFile, FailureSource, StateAction};

    fn app() -> (AppState, tempfile::TempDir) {
        let (db, dir) = crate::test_helpers::fixtures::test_db();
        let (_audio, audio) = crossbeam_channel::unbounded();
        let actor = crate::pipeline::EngineActorHandle::spawn(
            audio,
            Arc::default(),
            Arc::default(),
            Box::new(|_| Err("no engine".into())),
        )
        .unwrap();
        let (commands, _) = crossbeam_channel::unbounded();
        let state = AppState::new(commands, Arc::new(actor), Arc::new(db), Arc::default());
        (state, dir)
    }

    fn actions() -> Vec<StateAction> {
        let profile = default_transcription_profile;
        vec![
            StateAction::StartDownload { profile: profile() },
            StateAction::DownloadComplete,
            StateAction::StartLoad { profile: profile() },
            StateAction::LoadComplete,
            StateAction::StartDictation { session_id: 2 },
            StateAction::StartMeeting {
                session_id: 2,
                meeting_id: "other".into(),
            },
            StateAction::StopRecording,
            StateAction::StopComplete,
            StateAction::StartFile { profile: profile() },
            StateAction::EndFile {
                engine: EngineAfterFile::Loaded,
            },
            StateAction::GiveUpFile {
                before: Box::new(AppStateMachine::Idle),
            },
            StateAction::Unload { next_profile: None },
            StateAction::UnloadComplete,
            StateAction::EngineGone,
            StateAction::Fail {
                source: FailureSource::AudioCapture,
                message: "microphone lost".into(),
            },
            StateAction::Recover,
            StateAction::ModelDeleted { profile: profile() },
        ]
    }

    #[test]
    fn every_exit_from_a_recording_is_told() {
        let (state, _dir) = app();
        let events = state.media_pause.watch();
        for recording in [
            AppStateMachine::RecordingDictation {
                profile: default_transcription_profile(),
                session_id: 1,
            },
            AppStateMachine::RecordingMeeting {
                profile: default_transcription_profile(),
                session_id: 1,
                meeting_id: "weekly".into(),
            },
        ] {
            let mut exits = 0;
            for action in actions() {
                *state.machine.lock().unwrap() = recording.clone();
                let left = state
                    .apply_transition(action)
                    .is_ok_and(|now| now.variant_name() != recording.variant_name());
                let told: Vec<_> = events.try_iter().collect();
                if left {
                    exits += 1;
                    assert_eq!(told, [Event::Ended], "{recording:?}");
                } else {
                    assert!(told.is_empty(), "{recording:?}");
                }
            }
            assert_eq!(exits, 2, "a stop and a failure");
        }
    }

    /// It plays nothing and hears nothing.
    #[test]
    fn a_file_transcription_tells_nothing() {
        let (state, _dir) = app();
        let events = state.media_pause.watch();
        let profile = default_transcription_profile();
        state
            .apply_transition(StateAction::StartFile { profile })
            .unwrap();
        state
            .apply_transition(StateAction::EndFile {
                engine: EngineAfterFile::Loaded,
            })
            .unwrap();
        assert!(events.is_empty());
    }
}
