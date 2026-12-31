//! Pauses what plays while someone dictates, or from the start of a meeting,
//! and gives it back.
//!
//! One thread owns what is paused, in the form of a holder process
//! (`holder.js`) that resumes the media when it is told to, and also when its
//! input closes, which is what the death of the app does. The rest of the app
//! only sends events here, so no recording waits for a pause.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use crate::audio::{mic_capture_probe, output_route};
use crate::settings::AppSettings;
use crate::state::AppState;

mod holder;
mod keeper;
#[cfg(test)]
mod tests;

/// Chained dictations keep the media paused across this gap.
const GRACE: Duration = Duration::from_secs(1);
pub(crate) const LATEST_START: Duration = Duration::from_secs(1);
/// The second `holder.js` gives the position, and half of one for the player
/// to pause.
const SETTLING: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recording {
    Dictation,
    Meeting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    Began {
        id: u64,
        recording: Recording,
        asked: Instant,
    },
    StartFailed {
        id: u64,
    },
    Ended,
    Quitting,
}

/// Whether this build and this Mac can pause what plays. Before macOS 14.4
/// nothing says which app uses the microphone, so a call would go unseen.
pub fn supported() -> bool {
    holder::SCRIPT.is_some() && crate::platform::system_audio_capture_supported()
}

/// Without its thread (tests, headless commands), nothing is ever paused.
#[derive(Default)]
pub struct MediaPause {
    events: OnceLock<Sender<Event>>,
    last_id: AtomicU64,
}

impl MediaPause {
    pub(crate) fn install(&self, state: &Arc<AppState>) {
        if !supported() {
            return;
        }
        let (events, inbox) = crossbeam_channel::unbounded();
        let timing = keeper::Timing {
            grace: GRACE,
            latest_start: LATEST_START,
            settling: SETTLING,
        };
        let keeper = keeper::Keeper::new(ThisMac(Arc::downgrade(state)), timing);
        match std::thread::Builder::new()
            .name("media-pause".into())
            .spawn(move || keeper.run(&inbox))
        {
            Ok(_) => {
                let _ = self.events.set(events);
            }
            Err(error) => tracing::error!(%error, "Media pause thread did not start"),
        }
    }

    /// A recording `asked` for then is starting. Its end is told by
    /// [`StartingPause`] while it starts, then by [`Self::recording_ended`].
    pub(crate) fn recording_starts(&self, recording: Recording, asked: Instant) -> StartingPause {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed);
        self.send(Event::Began {
            id,
            recording,
            asked,
        });
        StartingPause {
            id,
            events: self.events.get().cloned(),
        }
    }

    /// The microphone closed. Told more than once for one recording, and for
    /// recordings that paused nothing.
    pub(crate) fn recording_ended(&self) {
        self.send(Event::Ended);
    }

    /// The media comes back without the usual second, while the app is still
    /// there to check the microphone and the headphones.
    pub(crate) fn app_quits(&self) {
        self.send(Event::Quitting);
    }

    fn send(&self, event: Event) {
        if let Some(events) = self.events.get() {
            let _ = events.send(event);
        }
    }

    #[cfg(test)]
    pub(crate) fn watch(&self) -> crossbeam_channel::Receiver<Event> {
        let (events, inbox) = crossbeam_channel::unbounded();
        self.events.set(events).expect("already installed");
        inbox
    }
}

/// Gives the media back if the start it stands for never becomes a recording.
#[must_use]
pub(crate) struct StartingPause {
    id: u64,
    events: Option<Sender<Event>>,
}

impl StartingPause {
    pub(crate) fn recording_started(mut self) {
        self.events = None;
    }
}

impl Drop for StartingPause {
    fn drop(&mut self) {
        if let Some(events) = &self.events {
            let _ = events.send(Event::StartFailed { id: self.id });
        }
    }
}

struct ThisMac(Weak<AppState>);

impl keeper::Surroundings for ThisMac {
    fn wants_pause(&self, recording: Recording) -> bool {
        let Some(state) = self.0.upgrade() else {
            return false;
        };
        match AppSettings::load_read_only(&state.db) {
            Ok(settings) => settings.pauses_media_for(recording),
            Err(error) => {
                tracing::warn!(%error, "Media pause settings unreadable");
                false
            }
        }
    }

    fn next_dictation_waits(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|state| state.next_dictation.is_queued())
    }

    fn holder_command(&self) -> Option<std::process::Command> {
        holder::command()
    }

    fn apps_on_microphone(&self) -> Option<Vec<Option<std::path::PathBuf>>> {
        mic_capture_probe::apps_on_microphone()
    }

    fn app_of(&self, pid: i32) -> Option<std::path::PathBuf> {
        mic_capture_probe::app_of_process(pid)
    }

    fn plays_on_speakers(&self) -> Option<bool> {
        output_route::plays_on_builtin_speakers()
    }
}
