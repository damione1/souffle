//! Nothing here reads or commands what the Mac plays: the holder is either a
//! shell stand-in that writes down its orders, or the real script on a media
//! made of two files.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use super::holder::{self, Holder};
use super::keeper::{Keeper, Surroundings, Timing};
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

    /// What the Mac answers at the moment.
    struct Now {
        wanted: Vec<Recording>,
        player: Option<PathBuf>,
        on_microphone: Option<Vec<Option<PathBuf>>>,
        on_speakers: Option<bool>,
        next_dictation: bool,
        /// Told once, while the output is being read.
        ends_meanwhile: Option<Sender<Event>>,
    }

    struct FakeMac {
        now: Arc<Mutex<Now>>,
        script: &'static str,
        log: PathBuf,
    }

    impl Surroundings for FakeMac {
        fn wants_pause(&self, recording: Recording) -> bool {
            self.now.lock().unwrap().wanted.contains(&recording)
        }
        fn next_dictation_waits(&self) -> bool {
            self.now.lock().unwrap().next_dictation
        }
        fn holder_command(&self) -> Option<Command> {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", self.script, "holder"]).arg(&self.log);
            Some(command)
        }
        fn apps_on_microphone(&self) -> Option<Vec<Option<PathBuf>>> {
            self.now.lock().unwrap().on_microphone.clone()
        }
        fn app_of(&self, pid: i32) -> Option<PathBuf> {
            assert_eq!(pid, PLAYER);
            self.now.lock().unwrap().player.clone()
        }
        fn plays_on_speakers(&self) -> Option<bool> {
            let mut now = self.now.lock().unwrap();
            if let Some(events) = now.ends_meanwhile.take() {
                events.send(Event::Ended).unwrap();
            }
            now.on_speakers
        }
    }

    const OBEYS: &str = r#"echo start >> "$1"; echo 4242
        while read order; do echo "$order" >> "$1"; done; echo end >> "$1""#;
    const FOREVER: Duration = Duration::from_secs(60);
    const SOON: Timing = Timing {
        grace: Duration::ZERO,
        latest_start: FOREVER,
        settling: Duration::ZERO,
    };

    struct Desk {
        events: Sender<Event>,
        keeper: std::thread::JoinHandle<()>,
        now: Arc<Mutex<Now>>,
        log: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Desk {
        fn new(grace: Duration, change: impl FnOnce(&mut Now)) -> Self {
            Self::with(Timing { grace, ..SOON }, OBEYS, change)
        }

        fn with(timing: Timing, script: &'static str, change: impl FnOnce(&mut Now)) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log");
            let mut now = Now {
                wanted: vec![Recording::Dictation, Recording::Meeting],
                player: Some(MUSIC.into()),
                on_microphone: Some(Vec::new()),
                on_speakers: Some(false),
                next_dictation: false,
                ends_meanwhile: None,
            };
            change(&mut now);
            let now = Arc::new(Mutex::new(now));
            let mac = FakeMac {
                now: Arc::clone(&now),
                script,
                log: log.clone(),
            };
            let (events, inbox) = crossbeam_channel::unbounded();
            let keeper = std::thread::spawn(move || Keeper::new(mac, timing).run(&inbox));
            Self {
                events,
                keeper,
                now,
                log,
                _dir: dir,
            }
        }

        fn quick() -> Self {
            Self::new(Duration::from_millis(20), |_| {})
        }

        fn change(&self, change: impl FnOnce(&mut Now)) {
            change(&mut self.now.lock().unwrap());
        }

        fn begins(&self, id: u64, recording: Recording) {
            self.begins_asked(id, recording, Instant::now());
        }

        fn begins_asked(&self, id: u64, recording: Recording, asked: Instant) {
            let began = Event::Began {
                id,
                recording,
                asked,
            };
            self.events.send(began).unwrap();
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

    fn left_alone(recording: Recording, change: impl FnOnce(&mut Now)) {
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
            let desk = Desk::new(Duration::ZERO, |now| now.wanted = wanted);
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
            left_alone(Recording::Dictation, |now| {
                now.on_microphone = on_microphone
            });
        }
    }

    /// SOU-440 AC12.
    #[test]
    fn a_meeting_pauses_the_music_and_not_the_call_of_another_app() {
        let desk = Desk::new(Duration::ZERO, |now| {
            now.on_microphone = Some(vec![Some(CALL.into())]);
        });
        desk.begins(1, Recording::Meeting);
        desk.saw(&["start", "pause"]);
    }

    /// SOU-440 AC13.
    #[test]
    fn a_meeting_leaves_alone_an_app_in_the_call_or_unknown() {
        left_alone(Recording::Meeting, |now| {
            now.on_microphone = Some(vec![Some(CALL.into()), Some(MUSIC.into())]);
        });
        left_alone(Recording::Meeting, |now| {
            now.on_microphone = Some(vec![Some(CALL.into()), None]);
        });
        left_alone(Recording::Meeting, |now| now.on_microphone = None);
        left_alone(Recording::Meeting, |now| now.player = None);
    }

    /// SOU-440 AC4, AC15: a call can start during the recording.
    #[test]
    fn what_was_paused_stays_so_when_a_call_started_meanwhile() {
        let (music, call) = (|| Some(MUSIC.into()), || Some(CALL.into()));
        for (recording, on_microphone, player, order) in [
            (Recording::Dictation, Some(vec![]), music(), "resume"),
            (Recording::Dictation, Some(vec![call()]), music(), "leave"),
            (Recording::Dictation, Some(vec![None]), music(), "leave"),
            (Recording::Dictation, None, music(), "leave"),
            (Recording::Meeting, Some(vec![call()]), music(), "resume"),
            (Recording::Meeting, Some(vec![music()]), music(), "leave"),
            (Recording::Meeting, Some(vec![None]), music(), "leave"),
            (Recording::Meeting, None, music(), "leave"),
            (Recording::Meeting, Some(vec![]), None, "leave"),
        ] {
            let desk = Desk::quick();
            desk.begins(1, recording);
            desk.saw(&["start", "pause"]);
            desk.change(|now| {
                now.on_microphone = on_microphone;
                now.player = player;
            });
            desk.ends();
            desk.saw(&["start", "pause", order, "end"]);
        }
    }

    /// SOU-440 AC21: a meeting goes along with a call, a dictation does not.
    #[test]
    fn a_dictation_that_keeps_the_pause_of_a_meeting_applies_its_own_rule() {
        let desk = Desk::new(Duration::from_millis(300), |_| {});
        desk.begins(1, Recording::Meeting);
        desk.saw(&["start", "pause"]);
        desk.ends();
        desk.begins(2, Recording::Dictation);
        desk.change(|now| now.on_microphone = Some(vec![Some(CALL.into())]));
        desk.ends();
        desk.saw(&["start", "pause", "leave", "end"]);
    }

    /// SOU-440 AC11, AC21: an order given earlier would wait in the pipe while
    /// a call starts or the headphones come off.
    #[test]
    fn nothing_is_checked_before_the_holder_can_act_on_it() {
        let call: fn(&mut Now) = |now| now.on_microphone = Some(vec![Some(CALL.into())]);
        let headphones_off: fn(&mut Now) = |now| now.on_speakers = Some(true);
        for meeting_follows in [false, true] {
            for (change, order) in [
                (call, "leave"),
                (headphones_off, "leave"),
                (|_| {}, "resume"),
            ] {
                let timing = Timing {
                    settling: Duration::from_millis(600),
                    ..SOON
                };
                let desk = Desk::with(timing, OBEYS, |_| {});
                desk.begins(1, Recording::Dictation);
                desk.saw(&["start", "pause"]);
                desk.ends();
                let mut told = vec!["start", "pause", order, "end"];
                if meeting_follows {
                    desk.begins(2, Recording::Meeting);
                    told.extend(["start", "pause"]);
                }
                std::thread::sleep(Duration::from_millis(200));
                desk.change(change);
                desk.saw(&told);
            }
        }
    }

    /// SOU-440 AC7.
    #[test]
    fn a_dictation_that_starts_before_the_pause_settled_keeps_it() {
        for waits in [false, true] {
            let timing = Timing {
                settling: Duration::from_secs(1),
                ..SOON
            };
            let desk = Desk::with(timing, OBEYS, |now| now.next_dictation = waits);
            desk.begins(1, Recording::Dictation);
            desk.saw(&["start", "pause"]);
            desk.ends();
            std::thread::sleep(Duration::from_millis(250));
            desk.change(|now| now.next_dictation = false);
            std::thread::sleep(Duration::from_millis(250));
            desk.begins(2, Recording::Dictation);
            std::thread::sleep(Duration::from_millis(800));
            desk.saw(&["start", "pause"]);
        }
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

    /// SOU-440 AC7: the previous one can take longer than the grace to end, and
    /// the next one is told some time after it stopped waiting.
    #[test]
    fn a_dictation_that_waits_for_the_previous_one_keeps_its_pause() {
        let desk = Desk::new(Duration::from_secs(1), |now| now.next_dictation = true);
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        desk.ends();
        std::thread::sleep(Duration::from_millis(1300));
        desk.change(|now| now.next_dictation = false);
        std::thread::sleep(Duration::from_millis(400));
        desk.saw(&["start", "pause"]);
        desk.begins(2, Recording::Dictation);
        std::thread::sleep(Duration::from_millis(1300));
        desk.saw(&["start", "pause"]);
        desk.ends();
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    #[test]
    fn a_dictation_that_waited_and_never_starts_gives_the_media_back() {
        let desk = Desk::new(Duration::from_millis(20), |now| now.next_dictation = true);
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        desk.ends();
        desk.change(|now| now.next_dictation = false);
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    /// SOU-440 AC1: switched off between the two.
    #[test]
    fn a_dictation_whose_switch_is_off_does_not_inherit_a_pause() {
        let desk = Desk::new(FOREVER, |_| {});
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        desk.ends();
        desk.change(|now| now.wanted.clear());
        desk.begins(2, Recording::Dictation);
        desk.saw(&["start", "pause", "resume", "end"]);
    }

    /// The process ends by itself when it could not hold the media.
    #[test]
    fn a_pause_its_process_gave_up_is_not_handed_to_the_next_dictation() {
        let timing = Timing {
            grace: FOREVER,
            ..SOON
        };
        let gives_up = r#"echo start >> "$1"; echo 4242; read order; echo "$order" >> "$1""#;
        let desk = Desk::with(timing, gives_up, |_| {});
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        std::thread::sleep(Duration::from_millis(300));
        desk.ends();
        desk.begins(2, Recording::Dictation);
        desk.saw(&["start", "pause", "start", "pause"]);
    }

    /// SOU-440 AC14: what plays by then may be what the meeting records.
    #[test]
    fn a_start_handled_late_pauses_nothing() {
        let late = Duration::from_millis(300);
        let timing = || Timing {
            grace: FOREVER,
            latest_start: late,
            ..SOON
        };
        let desk = Desk::with(timing(), OBEYS, |_| {});
        desk.begins_asked(1, Recording::Meeting, Instant::now() - 2 * late);
        desk.ends();
        assert!(desk.close().is_empty(), "late before the reading");

        let slow_to_read = r#"echo start >> "$1"; sleep 0.6; echo 4242
            while read order; do echo "$order" >> "$1"; done; echo end >> "$1""#;
        let desk = Desk::with(timing(), slow_to_read, |_| {});
        desk.begins(1, Recording::Meeting);
        desk.saw(&["start", "end"]);
    }

    /// A video paused for a dictation may be what the meeting records.
    #[test]
    fn a_meeting_right_after_a_dictation_starts_from_its_own_reading() {
        let desk = Desk::new(FOREVER, |_| {});
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "pause"]);
        desk.ends();
        desk.begins(2, Recording::Meeting);
        desk.saw(&["start", "pause", "resume", "end", "start", "pause"]);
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
        let desk = Desk::with(SOON, r#"echo start >> "$1""#, |_| {});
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
    fn a_recording_over_before_the_pause_pauses_nothing() {
        let slow_to_read = r#"echo start >> "$1"; sleep 0.3; echo 4242
            while read order; do echo "$order" >> "$1"; done; echo end >> "$1""#;
        let desk = Desk::with(SOON, slow_to_read, |_| {});
        desk.begins(1, Recording::Dictation);
        desk.ends();
        assert_eq!(desk.close(), ["start", "end"]);

        let desk = Desk::new(Duration::ZERO, |_| {});
        desk.change(|now| now.ends_meanwhile = Some(desk.events.clone()));
        desk.begins(1, Recording::Dictation);
        desk.saw(&["start", "end"]);
    }

    /// SOU-440 AC11.
    #[test]
    fn nothing_resumes_aloud_when_the_headphones_came_off() {
        for (before, after, order) in [
            (Some(false), Some(true), "leave"),
            (Some(true), Some(true), "resume"),
            (Some(true), Some(false), "resume"),
            (Some(true), None, "leave"),
            (Some(false), None, "leave"),
            (None, Some(true), "leave"),
            (None, Some(false), "resume"),
        ] {
            let desk = Desk::new(Duration::from_millis(20), |now| now.on_speakers = before);
            desk.begins(1, Recording::Dictation);
            desk.saw(&["start", "pause"]);
            desk.change(|now| now.on_speakers = after);
            desk.ends();
            desk.saw(&["start", "pause", order, "end"]);
        }
    }

    /// The process exits soon after: there is no second to wait for.
    #[test]
    fn a_quit_gives_back_at_once_through_the_same_rules() {
        for (on_speakers, order) in [(Some(false), "resume"), (Some(true), "leave")] {
            for ends_first in [true, false] {
                let timing = Timing {
                    grace: FOREVER,
                    settling: FOREVER,
                    ..SOON
                };
                let desk = Desk::with(timing, OBEYS, |_| {});
                desk.begins(1, Recording::Dictation);
                desk.saw(&["start", "pause"]);
                desk.change(|now| now.on_speakers = on_speakers);
                let mut told = [Event::Quitting, Event::Ended];
                if ends_first {
                    told.reverse();
                }
                for event in told {
                    desk.events.send(event).unwrap();
                }
                desk.saw(&["start", "pause", order, "end"]);
            }
        }
    }

    /// SOU-440 AC3, AC20: what cannot be read is left alone, and the next
    /// recording is served as usual.
    #[test]
    fn a_holder_that_fails_or_never_answers_pauses_nothing() {
        for script in [
            r#"echo $$ >> "$1"; exit 1"#,
            r#"echo $$ >> "$1"; echo nonsense; exec sleep 60"#,
            r#"echo $$ >> "$1"; echo 0; read order; echo "$order" >> "$1""#,
            r#"echo $$ >> "$1"; exec sleep 60"#,
            r#"echo $$ >> "$1"; exec sleep 60 >&-"#,
        ] {
            let asked = Instant::now();
            let desk = Desk::with(SOON, script, |_| {});
            desk.begins(1, Recording::Dictation);
            desk.ends();
            desk.begins(2, Recording::Dictation);
            desk.ends();
            let started = desk.close();
            assert!(asked.elapsed() < Duration::from_secs(30), "{script}");
            assert_eq!(started.len(), 2, "{script}");
            for pid in started {
                // SAFETY: signal 0 only asks whether the process exists.
                let gone = unsafe { libc::kill(pid.parse().unwrap(), 0) } == -1;
                assert!(gone, "{script}");
            }
        }
    }

    /// A security tool can refuse the signal.
    #[test]
    fn a_process_that_cannot_be_killed_sees_its_input_close_and_is_not_waited_for() {
        for (script, ends) in [("read order", true), ("exec sleep 5", false)] {
            let process = Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let asked = Instant::now();
            let refused = |_: &mut _| Err(std::io::ErrorKind::PermissionDenied.into());
            assert_eq!(holder::end(process, refused).is_some(), ends, "{script}");
            assert!(asked.elapsed() < Duration::from_secs(4), "{script}");
        }
    }
}

/// The shipped script, with `run` replaced so it never loads MediaRemote.
#[cfg(feature = "private-media")]
mod script {
    use serde_json::{Value, json};

    use super::*;

    /// `atRead` changes what one reading finds, counted from 0.
    const FAKE_MEDIA: &str = r"
        function fakeMedia(folder, hangsAfter) {
            const utf8 = $.NSUTF8StringEncoding;
            const load = (name) => ObjC.unwrap(
                $.NSString.stringWithContentsOfFileEncodingError(folder + name, utf8, null)) || '';
            const save = (name, text) =>
                $(text).writeToFileAtomicallyEncodingError(folder + name, true, utf8, null);
            const media = () => JSON.parse(load('media'));
            let reads = 0;
            return {
                pid: () => media().recipient,
                read() {
                    if (reads === hangsAfter) $.NSThread.sleepForTimeInterval(60);
                    const now = Object.assign(media(), media().atRead[reads]);
                    if (now.elapsed === 'nan') now.elapsed = NaN;
                    reads += 1;
                    save('reads', load('reads') + 'read\n');
                    return now;
                },
                send(command) {
                    save('sent', load('sent') + command + '\n');
                    const now = media();
                    now.playing = command === 0;
                    save('media', JSON.stringify(now));
                    return now.obeys;
                },
            };
        }";

    /// What each reading is for.
    const BEFORE_THE_PAUSE: usize = 1;
    const CONFIRMATION: usize = 2;
    const SETTLED: usize = 3;
    const BEFORE_THE_RESUME: usize = 4;
    const NEVER: i32 = -1;

    struct Media(tempfile::TempDir);

    impl Media {
        fn new(change: Value) -> Self {
            let media = Self(tempfile::tempdir().unwrap());
            media.becomes(change);
            media
        }

        fn playing() -> Self {
            Self::new(json!({}))
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        /// A song that plays, apart from `change`.
        fn becomes(&self, change: Value) {
            let mut now = json!({
                "playing": true, "pid": PLAYER, "recipient": PLAYER, "obeys": true,
                "title": "Song", "identifier": null, "elapsed": 10.0, "atRead": {},
            });
            for (name, value) in change.as_object().unwrap() {
                now[name] = value.clone();
            }
            let next = self.path("next");
            std::fs::write(&next, now.to_string()).unwrap();
            std::fs::rename(next, self.path("media")).unwrap();
        }

        /// 0 is play and 1 is pause.
        fn sent(&self) -> Vec<String> {
            lines(&self.path("sent"))
        }

        fn holder(&self, limit: u32, hangs_after: i32) -> Result<Option<Holder>, String> {
            let folder = format!("{}/", self.0.path().display());
            running(&format!(
                "{FAKE_MEDIA}
                function run() {{ hold(() => fakeMedia('{folder}', {hangs_after}), {limit}); }}"
            ))
        }

        fn held(&self) -> Holder {
            let mut holder = self.holder(30, NEVER).unwrap().unwrap();
            holder.order("pause");
            wait_for(SETTLED + 1, || lines(&self.path("reads")).len());
            assert_eq!(self.sent(), ["1"]);
            holder
        }

        /// What was sent once both orders were given.
        fn paused_then_resumed(&self) -> Vec<String> {
            let mut holder = self.holder(30, NEVER).unwrap().unwrap();
            holder.order("pause");
            holder.order("resume");
            holder.finish();
            self.sent()
        }
    }

    fn running(end: &str) -> Result<Option<Holder>, String> {
        let shipped = holder::SCRIPT.unwrap();
        Holder::start(holder::running(&format!("{shipped}{end}")))
    }

    /// SOU-440 AC2, AC4.
    #[test]
    fn it_names_the_player_then_pauses_and_resumes_it() {
        let media = Media::playing();
        let mut holder = media.held();
        assert_eq!(holder.player, PLAYER);
        holder.order("resume");
        holder.finish();
        assert_eq!(media.sent(), ["1", "0"]);
    }

    /// SOU-440 AC3.
    #[test]
    fn it_sends_nothing_when_nothing_plays_that_it_could_find_again() {
        for change in [
            json!({"playing": false}),
            json!({"title": null}),
            json!({"pid": 0, "recipient": 0}),
        ] {
            let media = Media::new(change.clone());
            assert!(media.holder(30, NEVER).unwrap().is_none(), "{change}");
            assert!(media.sent().is_empty(), "{change}");
        }
    }

    /// SOU-440 AC5: at every reading, down to the last.
    #[test]
    fn it_sends_nothing_more_once_the_item_is_another_one() {
        for (reading, sent) in [
            (BEFORE_THE_PAUSE, &[][..]),
            (CONFIRMATION, &["1"]),
            (SETTLED, &["1"]),
            (BEFORE_THE_RESUME, &["1"]),
        ] {
            for change in [
                json!({"pid": 7}),
                json!({"title": "Other song"}),
                json!({"identifier": "other"}),
            ] {
                let media = Media::new(json!({"atRead": {reading.to_string(): change}}));
                assert_eq!(media.paused_then_resumed(), sent, "{change} at {reading}");
            }
        }
        let paused_by_hand = json!({"playing": false});
        let media = Media::new(json!({"atRead": {BEFORE_THE_PAUSE.to_string(): paused_by_hand}}));
        assert!(media.paused_then_resumed().is_empty());
    }

    #[test]
    fn it_sends_nothing_to_a_player_that_is_no_longer_the_one_it_read() {
        let media = Media::new(json!({"recipient": 7}));
        assert!(media.paused_then_resumed().is_empty());

        let media = Media::playing();
        let mut holder = media.held();
        media.becomes(json!({"playing": false, "recipient": 7}));
        holder.order("resume");
        holder.finish();
        assert_eq!(media.sent(), ["1"]);
    }

    /// SOU-440 AC5: the media stops all the same, by another hand.
    #[test]
    fn it_does_not_own_a_pause_that_was_refused() {
        let media = Media::new(json!({"obeys": false}));
        assert_eq!(media.paused_then_resumed(), ["1"]);
    }

    /// SOU-440 AC5.
    #[test]
    fn it_leaves_a_media_the_person_touched() {
        for (what, change) in [
            ("started again", json!({"playing": true})),
            ("listened to, then stopped", json!({"elapsed": 12.0})),
            ("moved back", json!({"elapsed": 1.0})),
            ("without its position", json!({"elapsed": null})),
        ] {
            let media = Media::playing();
            let mut holder = media.held();
            let mut now = json!({"playing": false});
            now.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            media.becomes(now);
            holder.order("resume");
            holder.finish();
            assert_eq!(media.sent(), ["1"], "{what}");
        }
    }

    /// A live stream has none, and then only its two names tell it.
    #[test]
    fn without_a_position_it_resumes_only_what_it_can_name_twice() {
        for (change, sent) in [
            (json!({"elapsed": null, "identifier": "7"}), &["1", "0"][..]),
            (json!({"elapsed": null}), &["1"]),
            (
                json!({"elapsed": null, "identifier": "7", "title": null}),
                &["1"],
            ),
            (json!({"elapsed": "nan", "identifier": "7"}), &["1"]),
        ] {
            let media = Media::new(change.clone());
            assert_eq!(media.paused_then_resumed(), sent, "{change}");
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
        media.becomes(json!({"playing": false, "elapsed": 95.0}));
        wait_for(SETTLED + 1, || lines(&media.path("reads")).len());
        media.becomes(json!({"playing": false, "elapsed": 95.4}));
        holder.order("resume");
        holder.finish();
        assert_eq!(media.sent(), ["1", "0"]);
    }

    /// SOU-440 AC11.
    #[test]
    fn it_leaves_the_media_paused_when_told_to() {
        let media = Media::playing();
        let mut holder = media.held();
        holder.order("leave");
        holder.finish();
        assert_eq!(media.sent(), ["1"]);
    }

    /// SOU-440 AC6, AC19: its input closes when the app dies.
    #[test]
    fn it_gives_the_media_back_when_the_app_is_gone() {
        let media = Media::playing();
        drop(media.held());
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
        let hung = [
            running("function run() { hold(() => $.NSThread.sleepForTimeInterval(60), 1); }"),
            Media::playing().holder(1, 0),
        ];
        for started in hung {
            let error = started.err().unwrap();
            assert!(error.contains("signal: 14"), "{error}");
        }

        for hangs_at in [BEFORE_THE_PAUSE, CONFIRMATION, SETTLED, BEFORE_THE_RESUME] {
            let media = Media::playing();
            let hangs_after = i32::try_from(hangs_at).unwrap();
            let mut holder = media.holder(3, hangs_after).unwrap().unwrap();
            holder.order("pause");
            let asked = Instant::now();
            holder.finish();
            assert!(
                asked.elapsed() < Duration::from_secs(8),
                "hung at reading {hangs_at}"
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
