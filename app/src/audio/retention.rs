//! Retention sweep for recorded meeting audio: deletes recording directories
//! older than the configured policy. Driven by [`scheduler`] at launch, at
//! least daily, on wake and when the policy changes; `off` never deletes
//! existing recordings (the user may re-enable recording later), only
//! `keep_7d`/`keep_30d` do.

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::meeting_access::MeetingDeleteError;
use crate::settings::MeetingAudioRetention;
use crate::state::AppState;

use super::recorder;

const DAY: Duration = Duration::from_secs(24 * 3600);

/// Pure decision: is a meeting recording whose newest file has `age` old
/// past the retention window for `policy`?
pub fn is_expired(age: Duration, policy: MeetingAudioRetention) -> bool {
    match policy {
        MeetingAudioRetention::Off | MeetingAudioRetention::KeepForever => false,
        MeetingAudioRetention::Keep7d => age > DAY * 7,
        MeetingAudioRetention::Keep30d => age > DAY * 30,
    }
}

fn newest_mtime(dir: &Path) -> Option<SystemTime> {
    let entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    let primary = entries
        .iter()
        // A diagnostic may finish asynchronously after the primary. Its
        // timestamp must never extend the existing primary retention age.
        .filter(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|extension| extension == "ogg")
                && path
                    .file_stem()
                    .is_some_and(|stem| stem.to_string_lossy().parse::<u32>().is_ok())
        })
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max();
    // An orphan partial after a crash must not survive forever merely
    // because its primary is missing. The fallback changes no live primary
    // age and uses the same retention window for the remaining artifacts.
    primary.or_else(|| {
        entries
            .iter()
            .filter_map(|entry| entry.metadata().ok()?.modified().ok())
            .max()
    })
}

/// Hand every meeting recording directory directly under `root` whose
/// newest file is older than `policy`'s window, as of `now`, to `remove`
/// with its meeting id. Best-effort: missing/unreadable entries are skipped
/// rather than failing the sweep.
fn sweep_dir_with(
    root: &Path,
    policy: MeetingAudioRetention,
    now: SystemTime,
    mut remove: impl FnMut(&str, &Path),
) {
    if matches!(
        policy,
        MeetingAudioRetention::Off | MeetingAudioRetention::KeepForever
    ) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(newest) = newest_mtime(&path) else {
            continue;
        };
        let age = now.duration_since(newest).unwrap_or_default();
        if !is_expired(age, policy) {
            continue;
        }
        let Some(meeting_id) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        remove(meeting_id, &path);
    }
}

#[cfg(test)]
fn sweep_dir(root: &Path, policy: MeetingAudioRetention, now: SystemTime) {
    sweep_dir_with(root, policy, now, |_, path| {
        let _ = std::fs::remove_dir_all(path);
    });
}

/// Sweep `state`'s recordings directory. Each deletion goes through the
/// meeting access guard, so a meeting that is starting, recording or
/// finalizing keeps its audio even when its directory looks expired.
pub fn sweep_expired_recordings(state: &AppState, policy: MeetingAudioRetention, now: SystemTime) {
    sweep_dir_with(&state.recordings_root, policy, now, |meeting_id, path| {
        let removed = state.meeting_access.delete(&state.machine, meeting_id, || {
            std::fs::remove_dir_all(path).map_err(|e| e.to_string())
        });
        match removed {
            Ok(()) => tracing::info!(dir = %path.display(), "Deleted expired meeting recording"),
            Err(MeetingDeleteError::Blocked(reason)) => tracing::info!(
                dir = %path.display(),
                ?reason,
                "Kept expired recording of an active meeting"
            ),
            Err(e @ (MeetingDeleteError::Lock(_) | MeetingDeleteError::Failed(_))) => {
                tracing::warn!(dir = %path.display(), "Failed to delete expired meeting recording: {e}")
            }
        }
    });
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                dir_size_bytes(&path)
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            }
        })
        .sum()
}

/// Total size on disk of every meeting recording, for the Settings > Data
/// stats line.
pub fn recordings_size_bytes() -> u64 {
    dir_size_bytes(&recorder::recordings_root())
}

/// Background sweeps for the lifetime of the app. The policy is counted in
/// wall-clock days, so the task ticks hourly and compares `SystemTime`
/// rather than sleeping a day: timers do not advance while the Mac sleeps.
pub mod scheduler {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use tokio::sync::Notify;
    use tracing::warn;

    use crate::settings::{AppSettings, MeetingAudioRetention};
    use crate::state::AppState;

    const TICK: Duration = Duration::from_secs(60 * 60);

    /// Minimum gap between two periodic sweeps. Under a day on purpose, so
    /// hourly ticks always land a sweep within each day.
    const MIN_GAP: Duration = Duration::from_secs(20 * 60 * 60);

    /// Raised on system wake and on every settings save. `notify_one` keeps
    /// a permit while a sweep runs, so a signal raised mid-pass is not lost.
    static RETENTION_CHECK: Notify = Notify::const_new();

    /// Ask the scheduler to re-evaluate the policy now.
    pub fn wake() {
        RETENTION_CHECK.notify_one();
    }

    pub fn spawn(state: Arc<AppState>) {
        crate::async_runtime::spawn(run(state));
    }

    #[derive(Debug, Clone, Copy)]
    struct LastSweep {
        at: SystemTime,
        policy: MeetingAudioRetention,
    }

    /// Whether to sweep now. Never during a recording: the per-directory
    /// guard would keep the active meeting anyway, but the walk can wait.
    /// Otherwise sweep on first run, when the policy differs from the one
    /// last swept with, or when `MIN_GAP` of wall-clock time has passed. A
    /// clock moved backwards sweeps rather than going quiet until it
    /// catches up.
    fn sweep_is_due(
        now: SystemTime,
        last: Option<LastSweep>,
        policy: MeetingAudioRetention,
        recording: bool,
    ) -> bool {
        if recording {
            return false;
        }
        let Some(last) = last else {
            return true;
        };
        last.policy != policy
            || now
                .duration_since(last.at)
                .map_or(true, |elapsed| elapsed >= MIN_GAP)
    }

    async fn run(state: Arc<AppState>) {
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last: Option<LastSweep> = None;

        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = RETENTION_CHECK.notified() => {}
            }

            let policy = match AppSettings::load_read_only(&state.db) {
                Ok(settings) => settings.meeting_audio_retention,
                Err(e) => {
                    warn!("Retention sweep: settings load failed: {e}");
                    continue;
                }
            };
            let recording = state
                .current_machine_state()
                .map(|machine| machine.is_recording())
                .unwrap_or(true);
            let now = SystemTime::now();
            if !sweep_is_due(now, last, policy, recording) {
                continue;
            }

            let sweep_state = Arc::clone(&state);
            if let Err(e) = crate::async_runtime::spawn_blocking(move || {
                super::sweep_expired_recordings(&sweep_state, policy, now);
            })
            .await
            {
                warn!("Retention sweep: task failed: {e}");
                continue;
            }
            last = Some(LastSweep { at: now, policy });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const HOUR: Duration = Duration::from_secs(3600);

        fn swept(at: SystemTime, policy: MeetingAudioRetention) -> Option<LastSweep> {
            Some(LastSweep { at, policy })
        }

        #[test]
        fn first_pass_sweeps() {
            assert!(sweep_is_due(
                SystemTime::now(),
                None,
                MeetingAudioRetention::Keep7d,
                false
            ));
        }

        #[test]
        fn periodic_sweep_waits_for_the_gap_on_a_fake_clock() {
            let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
            let last = swept(start, MeetingAudioRetention::Keep7d);
            let mut now = start;
            for _ in 0..19 {
                now += HOUR;
                assert!(!sweep_is_due(
                    now,
                    last,
                    MeetingAudioRetention::Keep7d,
                    false
                ));
            }
            now += HOUR;
            assert!(sweep_is_due(
                now,
                last,
                MeetingAudioRetention::Keep7d,
                false
            ));
            assert!(sweep_is_due(
                start + HOUR * 24 * 30,
                last,
                MeetingAudioRetention::Keep7d,
                false
            ));
        }

        #[test]
        fn a_policy_change_sweeps_at_once() {
            let now = SystemTime::now();
            let last = swept(now, MeetingAudioRetention::KeepForever);
            assert!(sweep_is_due(
                now,
                last,
                MeetingAudioRetention::Keep7d,
                false
            ));
            assert!(!sweep_is_due(
                now,
                swept(now, MeetingAudioRetention::Keep7d),
                MeetingAudioRetention::Keep7d,
                false
            ));
        }

        #[test]
        fn a_recording_defers_every_sweep() {
            let now = SystemTime::now();
            assert!(!sweep_is_due(
                now,
                None,
                MeetingAudioRetention::Keep7d,
                true
            ));
            assert!(!sweep_is_due(
                now + HOUR * 48,
                swept(now, MeetingAudioRetention::KeepForever),
                MeetingAudioRetention::Keep7d,
                true
            ));
        }

        #[test]
        fn a_clock_moved_backwards_still_sweeps() {
            let now = SystemTime::now();
            let last = swept(now + HOUR * 24, MeetingAudioRetention::Keep7d);
            assert!(sweep_is_due(
                now,
                last,
                MeetingAudioRetention::Keep7d,
                false
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch_with_age(path: &Path, age: Duration, now: SystemTime) {
        std::fs::write(path, b"opus data").expect("write");
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open");
        file.set_modified(now - age).expect("set_modified");
    }

    #[test]
    fn is_expired_matrix() {
        assert!(!is_expired(DAY * 1000, MeetingAudioRetention::Off));
        assert!(!is_expired(DAY * 1000, MeetingAudioRetention::KeepForever));

        assert!(!is_expired(DAY * 6, MeetingAudioRetention::Keep7d));
        assert!(!is_expired(DAY * 7, MeetingAudioRetention::Keep7d));
        assert!(is_expired(DAY * 8, MeetingAudioRetention::Keep7d));

        assert!(!is_expired(DAY * 29, MeetingAudioRetention::Keep30d));
        assert!(is_expired(DAY * 31, MeetingAudioRetention::Keep30d));
    }

    #[test]
    fn sweep_deletes_only_expired_meeting_dirs() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();

        let old_meeting = root.path().join("old-meeting");
        std::fs::create_dir_all(&old_meeting).expect("mkdir");
        touch_with_age(&old_meeting.join("0.ogg"), DAY * 10, now);

        let recent_meeting = root.path().join("recent-meeting");
        std::fs::create_dir_all(&recent_meeting).expect("mkdir");
        touch_with_age(
            &recent_meeting.join("0.ogg"),
            Duration::from_secs(3600),
            now,
        );

        sweep_dir(root.path(), MeetingAudioRetention::Keep7d, now);

        assert!(
            !old_meeting.exists(),
            "expired meeting recording must be deleted"
        );
        assert!(
            recent_meeting.exists(),
            "recent meeting recording must survive"
        );
    }

    #[test]
    fn diagnostic_mtime_never_prolongs_primary_retention() {
        let root = tempfile::tempdir().unwrap();
        let meeting = root.path().join("meeting");
        std::fs::create_dir(&meeting).unwrap();
        let now = SystemTime::now();
        touch_with_age(&meeting.join("0.ogg"), DAY * 10, now);
        touch_with_age(&meeting.join("0.pre-aec.wav"), Duration::ZERO, now);
        touch_with_age(&meeting.join("0.pre-aec.wav.partial"), Duration::ZERO, now);
        sweep_dir(root.path(), MeetingAudioRetention::Keep7d, now);
        assert!(
            !meeting.exists(),
            "diagnostics must be deleted with expired primary audio"
        );
    }

    #[test]
    fn orphan_diagnostic_and_partial_follow_retention_window() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for name in ["0.pre-aec.wav", "0.pre-aec.wav.partial"] {
            let meeting = root.path().join(name);
            std::fs::create_dir(&meeting).unwrap();
            touch_with_age(&meeting.join(name), DAY * 10, now);
            sweep_dir(root.path(), MeetingAudioRetention::Keep7d, now);
            assert!(!meeting.exists());
        }
    }

    #[test]
    fn sweep_keeps_a_multi_session_meeting_whose_newest_session_is_recent() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();

        let meeting = root.path().join("resumed-meeting");
        std::fs::create_dir_all(&meeting).expect("mkdir");
        touch_with_age(&meeting.join("0.ogg"), DAY * 20, now); // old first session
        touch_with_age(&meeting.join("1.ogg"), Duration::from_secs(60), now); // fresh resumed session

        sweep_dir(root.path(), MeetingAudioRetention::Keep7d, now);

        assert!(
            meeting.exists(),
            "a meeting with any recent session file must survive"
        );
    }

    #[test]
    fn sweep_is_noop_when_off_or_forever() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let meeting = root.path().join("ancient-meeting");
        std::fs::create_dir_all(&meeting).expect("mkdir");
        touch_with_age(&meeting.join("0.ogg"), DAY * 365, now);

        sweep_dir(root.path(), MeetingAudioRetention::Off, now);
        assert!(
            meeting.exists(),
            "off must never delete existing recordings"
        );

        sweep_dir(root.path(), MeetingAudioRetention::KeepForever, now);
        assert!(meeting.exists(), "forever must never delete");
    }

    #[test]
    fn sweep_on_missing_root_does_not_panic() {
        let root = tempfile::tempdir().expect("tempdir");
        let missing = root.path().join("does-not-exist");
        sweep_dir(&missing, MeetingAudioRetention::Keep7d, SystemTime::now());
    }

    #[test]
    fn dir_size_bytes_sums_nested_files() {
        let root = tempfile::tempdir().expect("tempdir");
        let meeting = root.path().join("m1");
        std::fs::create_dir_all(&meeting).expect("mkdir");
        std::fs::write(meeting.join("0.ogg"), vec![0u8; 100]).expect("write");
        std::fs::write(meeting.join("1.ogg"), vec![0u8; 250]).expect("write");

        assert_eq!(dir_size_bytes(root.path()), 350);
    }
}
