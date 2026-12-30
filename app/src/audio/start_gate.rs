//! Capture of a recording session that is still starting (SOU-260).
//!
//! Capture begins on the click, before the engine is ready for the session:
//! a diarized Kyutai reset takes seconds, and whatever is said meanwhile is
//! buffered and fed to the engine once it is. A stop that lands during that
//! window (push-to-talk released early, Stop clicked on "Starting…") cannot
//! stop the session yet, since the session does not exist until the engine
//! answers; the UI replays it once it does (SOU-258). The microphone must
//! not keep recording until then, though: this gate stops capture at the
//! moment the user asked, whichever of "capture started" and "stop asked"
//! comes first, and remembers when that was so the meeting's duration ends
//! there too.
//!
//! A stop can land earlier still, before the start path has opened the gate
//! with [`CaptureStartGate::begin`] (it is still looking up the model). A
//! start the UI announced keeps such a stop, and `begin` takes it over.

use std::sync::Mutex;

use chrono::{DateTime, Utc};

use crate::dictation_client::StillWanted;

/// Shared by the start path (worker thread) and the UI's stop handler.
#[derive(Default)]
pub struct CaptureStartGate {
    state: Mutex<Option<StartingSession>>,
    /// A start was announced and has not begun: whether a stop landed since.
    /// Locked after `state` when both are held.
    announced_stop: Mutex<Option<bool>>,
    /// Long Settings effects exclude capture without blocking the UI's halt.
    boundary: Mutex<()>,
}

struct StartingSession {
    session_id: u64,
    capture_running: bool,
    /// When the user stopped the session while it was starting.
    halted_at: Option<DateTime<Utc>>,
    /// The engine answered: the session exists and stops the normal way.
    settled: bool,
    /// Set for a dictation another program asked for.
    wanted: Option<StillWanted>,
}

impl CaptureStartGate {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_state<T>(&self, f: impl FnOnce(&mut Option<StartingSession>) -> T) -> T {
        match self.state.lock() {
            Ok(mut guard) => f(&mut guard),
            Err(poisoned) => f(&mut poisoned.into_inner()),
        }
    }

    fn with_announced_stop<T>(&self, f: impl FnOnce(&mut Option<bool>) -> T) -> T {
        match self.announced_stop.lock() {
            Ok(mut guard) => f(&mut guard),
            Err(poisoned) => f(&mut poisoned.into_inner()),
        }
    }

    /// The user asked for a recording and its start path has not reached
    /// [`Self::begin`] yet: from here a [`Self::halt`] is remembered for it.
    /// Forgets a stop left by an earlier announcement.
    pub fn announce(&self) {
        self.with_announced_stop(|announced| *announced = Some(false));
    }

    /// The announced start is over, begun or not. A start that failed before
    /// `begin` must not leave its stop to the next one.
    pub fn withdraw_announcement(&self) {
        self.with_announced_stop(|announced| *announced = None);
    }

    /// A start for `session_id` is under way. Forgets any previous one. A
    /// stop that landed since the announcement already halts this session:
    /// its capture is cut right after it starts.
    pub fn begin(&self, session_id: u64) {
        self.with_state(|state| {
            let stopped = self.with_announced_stop(|announced| announced.take()) == Some(true);
            *state = Some(StartingSession {
                session_id,
                capture_running: false,
                halted_at: stopped.then(Utc::now),
                settled: false,
                wanted: None,
            });
        });
        // Publish before waiting: Stop can remember its timestamp while a
        // reset/rebind/install is finishing. Pipeline setup starts only after
        // that effect releases the boundary, and start_capture observes halt.
        let _boundary = self.boundary.lock().unwrap_or_else(|p| p.into_inner());
    }

    /// The microphone only opens for `session_id` while `wanted` says so.
    pub fn open_only_while(&self, session_id: u64, wanted: StillWanted) {
        self.with_state(|state| {
            if let Some(session) = state.as_mut().filter(|s| s.session_id == session_id) {
                session.wanted = Some(wanted);
            }
        });
    }

    pub fn wanted(&self, session_id: u64) -> Option<StillWanted> {
        self.with_state(|state| {
            let session = state.as_ref().filter(|s| s.session_id == session_id);
            session.and_then(|session| session.wanted.clone())
        })
    }

    /// Start capture for `session_id` with `start`. If the user already
    /// stopped the session, `stop` runs right after, so capture never
    /// outlives the stop. Both run under the gate's lock: a concurrent
    /// [`Self::halt`] sees capture either not started (and leaves the stop to
    /// this call) or running (and stops it itself), never in between.
    pub fn start_capture(
        &self,
        session_id: u64,
        start: impl FnOnce() -> Result<(), String>,
        stop: impl FnOnce(),
    ) -> Result<(), String> {
        let _boundary = self.boundary.lock().unwrap_or_else(|p| p.into_inner());
        self.with_state(|state| {
            start()?;
            if let Some(session) = state.as_mut().filter(|s| s.session_id == session_id) {
                session.capture_running = true;
                if session.halted_at.is_some() {
                    stop();
                    // Capture ran until now, not until the earlier stop:
                    // the session's end must not precede its start, which
                    // the caller took just before this call.
                    session.halted_at = Some(Utc::now());
                }
            }
            Ok(())
        })
    }

    /// The user stopped while a start is in flight: stop capture now (or as
    /// soon as it starts). Returns whether a starting session took the stop,
    /// or an announced start that has not begun kept it; `false` means there
    /// is neither, and the caller stops the normal way.
    pub fn halt(&self, stop: impl FnOnce()) -> bool {
        self.with_state(|state| {
            let Some(session) = state.as_mut().filter(|s| !s.settled) else {
                return self.with_announced_stop(|announced| {
                    announced.as_mut().map(|stopped| *stopped = true).is_some()
                });
            };
            if session.halted_at.is_none() {
                session.halted_at = Some(Utc::now());
                if session.capture_running {
                    stop();
                }
            }
            true
        })
    }

    /// The engine is ready: from here on the session stops the normal way.
    pub fn settle(&self, session_id: u64) {
        self.with_state(|state| {
            if let Some(session) = state.as_mut().filter(|s| s.session_id == session_id) {
                session.settled = true;
            }
        });
    }

    /// The start failed: nothing is left to stop.
    pub fn abandon(&self, session_id: u64) {
        self.with_state(|state| {
            if state.as_ref().is_some_and(|s| s.session_id == session_id) {
                *state = None;
            }
        });
    }

    /// Called by the stop of the session: when it was stopped during its
    /// start, the time the user asked, which is when capture ended. Clears
    /// the gate either way.
    pub fn take_halted_at(&self) -> Option<DateTime<Utc>> {
        self.with_state(|state| state.take().and_then(|s| s.halted_at))
    }

    /// The user already stopped the start in flight, begun or only announced.
    pub fn stop_requested(&self) -> bool {
        self.with_state(|state| {
            state
                .as_ref()
                .is_some_and(|s| !s.settled && s.halted_at.is_some())
                || self.with_announced_stop(|announced| *announced == Some(true))
        })
    }

    /// A start is under way and the engine has not answered yet.
    pub fn start_in_flight(&self) -> bool {
        self.with_state(|state| state.as_ref().is_some_and(|s| !s.settled))
    }

    /// Nonblocking read for UI intent guards. A capture start or a settings
    /// effect holding the boundary counts as busy, so the UI never waits on
    /// CoreAudio while deciding whether to accept another destructive click.
    pub fn start_in_flight_or_locked(&self) -> bool {
        let Ok(_boundary) = self.boundary.try_lock() else {
            return true;
        };
        match self.state.try_lock() {
            Ok(state) => state.as_ref().is_some_and(|session| !session.settled),
            Err(std::sync::TryLockError::WouldBlock | std::sync::TryLockError::Poisoned(_)) => true,
        }
    }

    /// Serializes a settings decision/effect with pipeline setup and capture.
    /// The session lock is only held for a snapshot, so the UI can still halt
    /// a queued start. Lock order is boundary then machine; callers must not
    /// invoke window operations or re-enter the boundary in `operation`.
    pub(crate) fn with_start_boundary<T>(&self, operation: impl FnOnce(bool) -> T) -> T {
        let _boundary = self.boundary.lock().unwrap_or_else(|p| p.into_inner());
        let starting = self.start_in_flight();
        operation(starting)
    }

    /// UI callers must refuse a competing effect instead of waiting for it.
    /// `None` also fails closed after a poisoned boundary.
    pub(crate) fn try_with_start_boundary<T>(
        &self,
        operation: impl FnOnce(bool) -> T,
    ) -> Option<T> {
        let _boundary = self.boundary.try_lock().ok()?;
        let starting = self
            .state
            .try_lock()
            .ok()?
            .as_ref()
            .is_some_and(|s| !s.settled);
        Some(operation(starting))
    }
}

#[cfg(test)]
mod tests {
    use super::CaptureStartGate;
    use std::cell::RefCell;

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Sent {
        Start,
        Stop,
    }

    fn start_capture(gate: &CaptureStartGate, session_id: u64, log: &RefCell<Vec<Sent>>) {
        gate.start_capture(
            session_id,
            || {
                log.borrow_mut().push(Sent::Start);
                Ok(())
            },
            || log.borrow_mut().push(Sent::Stop),
        )
        .unwrap();
    }

    #[test]
    fn stop_during_a_settings_effect_halts_the_waiting_start_without_blocking() {
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};
        let gate = Arc::new(CaptureStartGate::new());
        let (stop_tx, stop_rx) = mpsc::channel();
        let (starter, stopper, observed) = gate.with_start_boundary(|_| {
            let worker_gate = gate.clone();
            let starter = std::thread::spawn(move || {
                worker_gate.begin(1);
                let log = RefCell::new(Vec::new());
                start_capture(&worker_gate, 1, &log);
                log.into_inner()
            });
            let deadline = Instant::now() + Duration::from_secs(1);
            while !gate.start_in_flight() && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let worker_gate = gate.clone();
            let stopper = std::thread::spawn(move || {
                let halted = worker_gate.halt(|| panic!("capture must still wait for the effect"));
                let _ = stop_tx.send(halted);
            });
            let observed = stop_rx.recv_timeout(Duration::from_secs(1));
            (starter, stopper, observed)
        });
        stopper.join().unwrap();
        let sent = starter.join().unwrap();
        assert_eq!(
            observed,
            Ok(true),
            "Stop must finish before the Settings effect releases"
        );
        assert_eq!(sent, vec![Sent::Start, Sent::Stop]);
        assert!(gate.take_halted_at().is_some());
    }

    #[test]
    fn a_stop_after_capture_started_stops_it_at_once() {
        let gate = CaptureStartGate::new();
        let log = RefCell::new(Vec::new());
        gate.begin(1);
        start_capture(&gate, 1, &log);

        assert!(gate.halt(|| log.borrow_mut().push(Sent::Stop)));
        // A second stop (tray + shortcut) does not stop twice.
        assert!(gate.halt(|| log.borrow_mut().push(Sent::Stop)));

        assert_eq!(*log.borrow(), vec![Sent::Start, Sent::Stop]);
        assert!(gate.take_halted_at().is_some());
    }

    #[test]
    fn a_stop_before_capture_started_stops_it_right_after_it_starts() {
        let gate = CaptureStartGate::new();
        let log = RefCell::new(Vec::new());
        gate.begin(1);

        assert!(gate.halt(|| log.borrow_mut().push(Sent::Stop)));
        assert!(log.borrow().is_empty(), "nothing to stop yet");
        let capture_started_at = chrono::Utc::now();
        start_capture(&gate, 1, &log);

        assert_eq!(*log.borrow(), vec![Sent::Start, Sent::Stop]);
        // The session ends when its capture did, never before it began.
        let ended = gate.take_halted_at().expect("halted");
        assert!(ended >= capture_started_at);
    }

    #[test]
    fn once_the_engine_answered_a_stop_goes_the_normal_way() {
        let gate = CaptureStartGate::new();
        let log = RefCell::new(Vec::new());
        gate.begin(1);
        start_capture(&gate, 1, &log);
        assert!(gate.start_in_flight());
        gate.settle(1);
        assert!(!gate.start_in_flight());

        assert!(!gate.halt(|| log.borrow_mut().push(Sent::Stop)));
        assert_eq!(*log.borrow(), vec![Sent::Start]);
        assert!(gate.take_halted_at().is_none());
    }

    #[test]
    fn no_start_under_way_takes_no_stop() {
        let gate = CaptureStartGate::new();
        assert!(!gate.halt(|| panic!("nothing to stop")));
        gate.begin(1);
        gate.abandon(1);
        assert!(!gate.halt(|| panic!("the start failed")));
    }

    #[test]
    fn a_new_start_forgets_the_previous_stop() {
        let gate = CaptureStartGate::new();
        gate.begin(1);
        assert!(gate.halt(|| {}));
        gate.begin(2);
        let log = RefCell::new(Vec::new());
        start_capture(&gate, 2, &log);
        assert_eq!(*log.borrow(), vec![Sent::Start]);
        assert!(gate.take_halted_at().is_none());
    }

    #[test]
    fn a_stop_before_the_gate_opens_halts_the_announced_start() {
        let gate = CaptureStartGate::new();
        let log = RefCell::new(Vec::new());
        gate.announce();
        assert!(!gate.stop_requested());

        assert!(gate.halt(|| panic!("no capture to stop yet")));
        assert!(gate.stop_requested());
        assert!(!gate.start_in_flight(), "the session does not exist yet");

        gate.begin(1);
        assert!(gate.stop_requested());
        start_capture(&gate, 1, &log);
        assert_eq!(*log.borrow(), vec![Sent::Start, Sent::Stop]);
        assert!(gate.take_halted_at().is_some());
    }

    #[test]
    fn a_stop_without_an_announced_start_is_not_remembered() {
        let gate = CaptureStartGate::new();
        let log = RefCell::new(Vec::new());
        assert!(!gate.halt(|| panic!("nothing to stop")));
        gate.begin(1);
        start_capture(&gate, 1, &log);
        assert_eq!(*log.borrow(), vec![Sent::Start]);
        assert!(!gate.stop_requested());
    }

    #[test]
    fn a_start_that_failed_before_the_gate_leaves_no_stop_to_the_next_one() {
        let gate = CaptureStartGate::new();
        let log = RefCell::new(Vec::new());
        gate.announce();
        assert!(gate.halt(|| {}));
        gate.withdraw_announcement();
        assert!(!gate.stop_requested());
        assert!(!gate.halt(|| panic!("nothing to stop")));

        // A stop kept by an announcement that was never withdrawn does not
        // reach the next announced start either.
        gate.announce();
        assert!(gate.halt(|| {}));
        gate.announce();
        gate.begin(2);
        start_capture(&gate, 2, &log);
        assert_eq!(*log.borrow(), vec![Sent::Start]);
    }

    #[test]
    fn a_stop_after_the_announced_start_settled_goes_the_normal_way() {
        let gate = CaptureStartGate::new();
        let log = RefCell::new(Vec::new());
        gate.announce();
        gate.begin(1);
        start_capture(&gate, 1, &log);
        gate.settle(1);
        gate.withdraw_announcement();

        assert!(!gate.halt(|| log.borrow_mut().push(Sent::Stop)));
        assert!(!gate.stop_requested());
        assert_eq!(*log.borrow(), vec![Sent::Start]);
    }

    #[test]
    fn a_failed_capture_start_is_reported() {
        let gate = CaptureStartGate::new();
        gate.begin(1);
        let result = gate.start_capture(1, || Err("Audio start: closed".into()), || {});
        assert_eq!(result, Err("Audio start: closed".to_string()));
    }
}
