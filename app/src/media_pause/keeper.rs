//! The one owner of what Soufflé paused.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use tracing::{info, warn};

use super::holder::Holder;
use super::{Event, Recording};

/// How often a pause about to end looks for a dictation that waits.
const NEXT_DICTATION_CHECK: Duration = Duration::from_millis(100);

/// What the keeper asks the app and the Mac.
pub(super) trait Surroundings {
    fn wants_pause(&self, recording: Recording) -> bool;
    fn next_dictation_waits(&self) -> bool;
    fn holder_command(&self) -> Option<Command>;
    /// The app of each process that uses the microphone, `None` for a process
    /// that belongs to no app. `None` altogether when they cannot be read.
    fn apps_on_microphone(&self) -> Option<Vec<Option<PathBuf>>>;
    fn app_of(&self, pid: i32) -> Option<PathBuf>;
    /// `None` when the output cannot be read.
    fn plays_on_speakers(&self) -> Option<bool>;
}

pub(super) struct Timing {
    /// From the end of a recording until the media comes back.
    pub(super) grace: Duration,
    /// A start handled later than this pauses nothing: what plays by then may
    /// have been started for the recording.
    pub(super) latest_start: Duration,
    /// From the order to pause until the holder can act on the next one: what
    /// is checked earlier may have changed by then.
    pub(super) settling: Duration,
}

struct Paused {
    holder: Holder,
    recording: Recording,
    on_speakers: Option<bool>,
    settled_at: Instant,
}

pub(super) struct Keeper<S> {
    surroundings: S,
    timing: Timing,
    /// The recording in progress, whether or not something is paused for it.
    recording: Option<u64>,
    paused: Option<Paused>,
}

impl<S: Surroundings> Keeper<S> {
    pub(super) fn new(surroundings: S, timing: Timing) -> Self {
        Self {
            surroundings,
            timing,
            recording: None,
            paused: None,
        }
    }

    pub(super) fn run(mut self, events: &Receiver<Event>) {
        let mut grace = self.timing.grace;
        let mut give_back_at: Option<Instant> = None;
        loop {
            let due = give_back_at
                .zip(self.paused.as_ref())
                .map(|(at, paused)| at.max(paused.settled_at));
            let event = match due {
                Some(at) => events.recv_deadline(at.min(Instant::now() + NEXT_DICTATION_CHECK)),
                None => events.recv().map_err(RecvTimeoutError::from),
            };
            match event {
                // A dictation refused during a meeting must not touch what
                // the meeting holds.
                Ok(Event::Began { .. }) if self.recording.is_some() => {}
                Ok(Event::Began {
                    id,
                    recording,
                    asked,
                }) => {
                    self.recording = Some(id);
                    grace = self.timing.grace;
                    give_back_at = None;
                    let wanted = self.surroundings.wants_pause(recording);
                    // What a dictation paused may be what the meeting records.
                    if recording == Recording::Meeting || !wanted {
                        self.give_back();
                    }
                    // Its process ends early when it could not hold the media.
                    self.paused.take_if(|paused| !paused.holder.is_running());
                    if let Some(paused) = &mut self.paused {
                        paused.recording = recording;
                    } else if wanted {
                        self.paused = self.pause(recording, asked, events);
                    }
                }
                Ok(Event::StartFailed { id }) if self.recording != Some(id) => {}
                Ok(Event::StartFailed { .. } | Event::Ended) => {
                    if self.recording.take().is_some() && self.paused.is_some() {
                        give_back_at = Some(Instant::now() + grace);
                    }
                }
                Ok(Event::Quitting) => {
                    grace = Duration::ZERO;
                    give_back_at = give_back_at.map(|_| Instant::now());
                    if let Some(paused) = &mut self.paused {
                        paused.settled_at = Instant::now();
                    }
                }
                // Once it no longer waits, its start is on its way.
                Err(RecvTimeoutError::Timeout) if self.surroundings.next_dictation_waits() => {
                    give_back_at = Some(Instant::now() + grace);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if due.is_some_and(|at| at <= Instant::now()) {
                        give_back_at = None;
                        self.give_back();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn pause(
        &self,
        recording: Recording,
        asked: Instant,
        events: &Receiver<Event>,
    ) -> Option<Paused> {
        let too_late = || {
            (asked.elapsed() > self.timing.latest_start)
                .then_some("the recording began too long ago")
        };
        if let Some(reason) = too_late() {
            info!(?recording, reason, "Media left playing");
            return None;
        }
        let mut holder = match Holder::start(self.surroundings.holder_command()?) {
            Ok(Some(holder)) => holder,
            Ok(None) => {
                info!(?recording, "Nothing plays that can be paused");
                return None;
            }
            Err(error) => {
                warn!(?recording, %error, "Cannot tell what plays, nothing paused");
                return None;
            }
        };
        let on_speakers = self.surroundings.plays_on_speakers();
        let kept_playing = self
            .reason_to_leave_alone(recording, holder.player)
            .or_else(too_late)
            .or_else(|| (!events.is_empty()).then_some("the recording is already over"));
        if let Some(reason) = kept_playing {
            info!(?recording, reason, "Media left playing");
            holder.finish();
            return None;
        }
        holder.order("pause");
        info!(?recording, "Asked for the media to pause");
        Some(Paused {
            holder,
            recording,
            on_speakers,
            settled_at: Instant::now() + self.timing.settling,
        })
    }

    /// Asked before the pause and again before the media comes back: a call
    /// can have started meanwhile.
    fn reason_to_leave_alone(&self, recording: Recording, player: i32) -> Option<&'static str> {
        let Some(on_microphone) = self.surroundings.apps_on_microphone() else {
            return Some("the apps on the microphone are unknown");
        };
        match recording {
            Recording::Dictation => {
                (!on_microphone.is_empty()).then_some("another app uses the microphone")
            }
            Recording::Meeting => {
                let Some(player) = self.surroundings.app_of(player) else {
                    return Some("the app that plays is unknown");
                };
                on_microphone.iter().find_map(|app| match app {
                    None => Some("an unknown process uses the microphone"),
                    Some(app) if *app == player => Some("the app that plays uses the microphone"),
                    Some(_) => None,
                })
            }
        }
    }

    /// Headphones came off: the room did not ask for the music.
    fn reason_to_stay_silent(&self, on_speakers_before: Option<bool>) -> Option<&'static str> {
        match self.surroundings.plays_on_speakers() {
            Some(false) => None,
            Some(true) if on_speakers_before == Some(true) => None,
            Some(true) => Some("the sound moved to the speakers of the Mac"),
            None => Some("the sound output is unknown"),
        }
    }

    fn give_back(&mut self) {
        let Some(Paused {
            mut holder,
            recording,
            on_speakers,
            settled_at,
        }) = self.paused.take()
        else {
            return;
        };
        std::thread::sleep(settled_at.saturating_duration_since(Instant::now()));
        let left_paused = self
            .reason_to_leave_alone(recording, holder.player)
            .or_else(|| self.reason_to_stay_silent(on_speakers));
        match left_paused {
            Some(reason) => {
                holder.order("leave");
                info!(?recording, reason, "Did not ask for the media to resume");
            }
            None => {
                holder.order("resume");
                info!(?recording, "Asked for the media to resume");
            }
        }
        holder.finish();
    }
}
