//! The one owner of what Soufflé paused.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use tracing::{info, warn};

use super::holder::Holder;
use super::{Event, Recording};

/// How often a pause kept for a dictation that waits looks again.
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
    fn plays_on_speakers(&self) -> bool;
}

struct Paused {
    holder: Holder,
    on_speakers: bool,
}

pub(super) struct Keeper<S> {
    surroundings: S,
    grace: Duration,
    /// The recording in progress, whether or not something is paused for it.
    recording: Option<u64>,
    paused: Option<Paused>,
}

impl<S: Surroundings> Keeper<S> {
    pub(super) fn new(surroundings: S, grace: Duration) -> Self {
        Self {
            surroundings,
            grace,
            recording: None,
            paused: None,
        }
    }

    pub(super) fn run(mut self, events: &Receiver<Event>) {
        let mut give_back_at = None;
        loop {
            let event = match give_back_at {
                Some(at) => events.recv_deadline(at),
                None => events.recv().map_err(RecvTimeoutError::from),
            };
            match event {
                // A dictation refused during a meeting must not touch what
                // the meeting holds.
                Ok(Event::Began { .. }) if self.recording.is_some() => {}
                Ok(Event::Began { id, recording }) => {
                    self.recording = Some(id);
                    give_back_at = None;
                    // What a dictation paused may be what the meeting records.
                    if recording == Recording::Meeting {
                        self.give_back();
                    }
                    if self.paused.is_none() {
                        self.paused = self.pause(recording, events);
                    }
                }
                Ok(Event::StartFailed { id }) if self.recording != Some(id) => {}
                Ok(Event::StartFailed { .. } | Event::Ended) => {
                    if self.recording.take().is_some() && self.paused.is_some() {
                        give_back_at = Some(Instant::now() + self.grace);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.surroundings.next_dictation_waits() {
                        give_back_at = Some(Instant::now() + NEXT_DICTATION_CHECK);
                    } else {
                        give_back_at = None;
                        self.give_back();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn pause(&self, recording: Recording, events: &Receiver<Event>) -> Option<Paused> {
        if !self.surroundings.wants_pause(recording) {
            return None;
        }
        let mut holder = match Holder::start(self.surroundings.holder_command()?) {
            Ok(Some(holder)) => holder,
            Ok(None) => {
                info!(?recording, "Nothing plays, nothing to pause");
                return None;
            }
            Err(error) => {
                warn!(?recording, %error, "Cannot tell what plays, nothing paused");
                return None;
            }
        };
        let kept_playing = self
            .reason_to_keep_playing(recording, holder.player)
            .or_else(|| (!events.is_empty()).then_some("the recording is already over"));
        if let Some(reason) = kept_playing {
            info!(?recording, reason, "Media left playing");
            holder.finish();
            return None;
        }
        let on_speakers = self.surroundings.plays_on_speakers();
        holder.order("pause");
        info!(?recording, "Media paused");
        Some(Paused {
            holder,
            on_speakers,
        })
    }

    fn reason_to_keep_playing(&self, recording: Recording, player: i32) -> Option<&'static str> {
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

    fn give_back(&mut self) {
        let Some(Paused {
            mut holder,
            on_speakers,
        }) = self.paused.take()
        else {
            return;
        };
        // Headphones came off: the room did not ask for the music.
        let now_aloud = !on_speakers && self.surroundings.plays_on_speakers();
        holder.order(if now_aloud { "leave" } else { "resume" });
        info!(now_aloud, "Media given back");
        holder.finish();
    }
}
