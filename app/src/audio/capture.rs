use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig, SupportedStreamConfigRange};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use ringbuf::HeapRb;
use ringbuf::traits::{Producer, Split};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, error, info, warn};

use super::mixer::MeetingMixer;
use super::recorder::{MeetingRecorder, interleave_stereo};
use super::resampler::Resampler;
use crate::audio::device::AudioInputDevice;
use crate::audio::priority::{InputPriority, ResolveInputParams, resolve_input};
use crate::dictation_client::StillWanted;
use crate::state::AudioCommand;

/// Last `SystemAudioStatus` emitted for the current meeting session. The
/// event is edge-triggered (it only fires when the leg is decided or
/// changes), so a webview that reloads mid-meeting has nothing to listen to;
/// bootstrap reads this snapshot instead (SOU-073). Cleared in `stop` so a
/// stale reason can't outlive its session.
static SYSTEM_AUDIO_STATUS: Mutex<Option<crate::app_events::SystemAudioStatus>> = Mutex::new(None);

/// Frames the system-audio leg has delivered in the current session, and how
/// many of them carried far-end signal. Written by the meeting tick on the
/// capture thread and read from command threads, hence atomics: they must
/// never make a real-time callback wait (SOU-119).
static SYSTEM_AUDIO_SAMPLES: AtomicU64 = AtomicU64::new(0);
static SYSTEM_AUDIO_SIGNAL: AtomicU64 = AtomicU64::new(0);

/// The session those counters belong to. A stop that times out can leave the
/// old session's tick running past the next session's start; without this,
/// its totals would land on the new meeting and hide a silent leg.
static SYSTEM_AUDIO_SESSION: AtomicU64 = AtomicU64::new(0);

fn capture_panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    let detail = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    match detail {
        Some(detail) => format!("Audio capture failed: {detail}"),
        None => "Audio capture failed: capture worker panicked without a text diagnostic".into(),
    }
}

#[cfg(test)]
mod capture_failure_tests {
    use super::capture_panic_message;

    #[test]
    fn panic_detail_survives_both_rust_text_payloads() {
        let diagnostic = "invalid AVAudioInputNode audioUnit encoding";
        assert_eq!(
            capture_panic_message(&diagnostic),
            format!("Audio capture failed: {diagnostic}")
        );
        assert_eq!(
            capture_panic_message(&diagnostic.to_owned()),
            format!("Audio capture failed: {diagnostic}")
        );
        assert_eq!(
            capture_panic_message(&42_u32),
            "Audio capture failed: capture worker panicked without a text diagnostic"
        );
    }
}

/// Snapshot of the system-audio leg for `commands::get_system_audio_status`.
/// A read, never a rebuild: it does not touch the capture thread. The counts
/// are refreshed on the way out, since the stored status only holds them as
/// of the last emit.
pub fn system_audio_status() -> Option<crate::app_events::SystemAudioStatus> {
    let Ok(guard) = SYSTEM_AUDIO_STATUS.lock() else {
        return None;
    };
    let mut status = (*guard).clone()?;
    status.samples = SYSTEM_AUDIO_SAMPLES.load(Ordering::Relaxed);
    status.signal_samples = SYSTEM_AUDIO_SIGNAL.load(Ordering::Relaxed);
    Some(status)
}

/// `(frames delivered, frames carrying signal)` so far in this session.
pub fn system_audio_counts() -> (u64, u64) {
    (
        SYSTEM_AUDIO_SAMPLES.load(Ordering::Relaxed),
        SYSTEM_AUDIO_SIGNAL.load(Ordering::Relaxed),
    )
}

/// Start a new session's tallies and drop any leftover snapshot. Called once
/// where the session is set up, never on a mic rebuild or a tap retry.
/// Clearing here is what stops an aborted meeting's reason from showing on
/// the next one: `Stop` is a no-op once the capture thread has already
/// exited (AudioGone).
pub fn begin_system_audio_session(session_id: u64) {
    let Ok(mut guard) = SYSTEM_AUDIO_STATUS.lock() else {
        return;
    };
    SYSTEM_AUDIO_SESSION.store(session_id, Ordering::Relaxed);
    SYSTEM_AUDIO_SAMPLES.store(0, Ordering::Relaxed);
    SYSTEM_AUDIO_SIGNAL.store(0, Ordering::Relaxed);
    *guard = None;
}

/// Publish the running totals of `session_id`. A tick belonging to an older
/// session is ignored rather than allowed to overwrite the current one.
/// Takes the snapshot lock so a concurrent `begin` cannot zero the session
/// id between the check and the store (both run on the capture tick / command
/// threads, never in the IOProc).
fn publish_system_audio_counts(session_id: u64, samples: u64, signal: u64) {
    let Ok(_guard) = SYSTEM_AUDIO_STATUS.lock() else {
        return;
    };
    if SYSTEM_AUDIO_SESSION.load(Ordering::Relaxed) != session_id {
        return;
    }
    SYSTEM_AUDIO_SAMPLES.store(samples, Ordering::Relaxed);
    SYSTEM_AUDIO_SIGNAL.store(signal, Ordering::Relaxed);
}

/// What to persist on the meeting about its system-audio leg. Must be read
/// before the capture stop clears the session snapshot, so it misses
/// whatever the final flush still drains: a tick's worth of frames, which
/// changes no verdict here (SOU-119).
pub fn session_system_audio() -> Option<crate::app_events::MeetingSystemAudio> {
    let status = system_audio_status()?;
    let mut audio = crate::app_events::MeetingSystemAudio {
        active: status.active,
        reason: status.reason,
        reason_code: status.reason_code,
        samples: status.samples,
        signal_samples: status.signal_samples,
    };
    if audio.active && audio.signal_samples == 0 && audio.reason_code.is_none() {
        // A tap on the device clock delivers frames whether or not anything
        // plays, so these two are genuinely different failures: nothing came
        // out of the queue at all, versus everything that came out was
        // silence.
        audio.reason_code = Some(if audio.samples == 0 {
            crate::app_events::SystemAudioReason::NoSamples
        } else {
            crate::app_events::SystemAudioReason::Silent
        });
    }
    Some(audio)
}

fn store_system_audio_status(status: Option<crate::app_events::SystemAudioStatus>) {
    if let Ok(mut guard) = SYSTEM_AUDIO_STATUS.lock() {
        *guard = status;
    }
}

/// Drop the snapshot only if it still belongs to `session_id`. A stop that
/// times out can run after the next session has already published its own
/// status; clearing unconditionally would hide that meeting's reason.
fn clear_system_audio_status_if_current_session(session_id: u64) {
    let Ok(mut guard) = SYSTEM_AUDIO_STATUS.lock() else {
        return;
    };
    if SYSTEM_AUDIO_SESSION.load(Ordering::Relaxed) == session_id {
        *guard = None;
    }
}

/// Drop the snapshot after it has been persisted (abort salvage). The
/// capture thread may already be gone, so `Stop` will never clear it.
pub fn discard_system_audio_status() {
    store_system_audio_status(None);
}

/// Why a microphone is reported as not answering CoreAudio. Every variant
/// means the same thing to the user — this device is stuck, and only a
/// relaunch of the app is sure to free it — but not the same sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicStallKind {
    /// The open ran past `MIC_OPEN_TIMEOUT` just now.
    TimedOut,
    /// Not attempted: the device ran past the bound moments ago.
    Parked,
    /// Not attempted: the previous open of this device is still inside
    /// CoreAudio (SOU-126).
    Busy,
}

/// A microphone the capture thread gave up on, for the UI to name and offer
/// a relaunch for. `device_name` is data (the device's display name), not a
/// closed set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicStallNotice {
    pub kind: MicStallKind,
    pub device_name: String,
}

/// Last stall the capture thread hit, until an open succeeds on any device.
/// Read by the UI on each `NativeAction::MicStallChanged`. The capture thread may already have exited after a
/// stalled dictation start, so the snapshot outlives it on purpose.
static MIC_STALL_NOTICE: Mutex<Option<MicStallNotice>> = Mutex::new(None);

/// Snapshot of the stuck microphone, if any, for `commands::get_mic_stall_notice`.
pub fn mic_stall_notice() -> Option<MicStallNotice> {
    MIC_STALL_NOTICE.lock().ok().and_then(|guard| guard.clone())
}

fn store_mic_stall_notice(notice: Option<MicStallNotice>) {
    if let Ok(mut guard) = MIC_STALL_NOTICE.lock() {
        *guard = notice;
    }
}

/// Record whether the system-audio leg of a meeting is live, for a UI that
/// queries after the fact (`get_system_audio_status`). Every path that gives
/// up on system audio goes through here, including the ones that decide it
/// before the capture thread is even asked to start (SOU-119).
pub fn emit_system_audio_status(
    active: bool,
    reason_code: Option<crate::app_events::SystemAudioReason>,
    reason: Option<String>,
) {
    let Ok(mut guard) = SYSTEM_AUDIO_STATUS.lock() else {
        return;
    };
    *guard = Some(crate::app_events::SystemAudioStatus {
        active,
        reason,
        reason_code,
        samples: SYSTEM_AUDIO_SAMPLES.load(Ordering::Relaxed),
        signal_samples: SYSTEM_AUDIO_SIGNAL.load(Ordering::Relaxed),
    });
}

/// Test-only access to the process-wide session statics above. Every test
/// that touches them takes [`LOCK`] first, whichever module it lives in.
#[cfg(test)]
pub(crate) mod status_test_support {
    use super::*;

    pub(crate) static LOCK: Mutex<()> = Mutex::new(());

    /// Back to "no session has ever run".
    pub(crate) fn reset() {
        store_system_audio_status(None);
        begin_system_audio_session(0);
    }

    pub(crate) fn set_counts(samples: u64, signal: u64) {
        publish_system_audio_counts(
            SYSTEM_AUDIO_SESSION.load(Ordering::Relaxed),
            samples,
            signal,
        );
    }
}

/// Mixer cadence while a meeting session is active. It only paces the mixer;
/// the real-time callbacks never wait on it, and the rings they fill hold
/// ~2s. Audio arrives in 10ms frames, so waking twice per frame is already
/// generous, and every wake-up here lands on a UserInteractive thread that
/// would otherwise let the CPU idle.
const MEETING_TICK: Duration = Duration::from_millis(20);

/// SOU-260: capture starts on the click, while the engine is still being
/// reset for the session (seconds for a diarized Kyutai rebuild), and the
/// audio captured meanwhile waits in the capture-to-engine queue until the
/// engine reads it, faster than real time. This bounds that wait: past it,
/// chunks are dropped (and logged) instead of piling up behind an engine
/// that never comes back.
pub const AUDIO_BACKLOG_CAP_SECONDS: u64 = 30;

/// The busiest producer is a diarized meeting: one Me and one Them chunk
/// per mixer tick. Dictation sends one ~21 ms resampler block at a time,
/// about half as many, so the same queue holds about a minute of it.
const PEAK_CHUNKS_PER_SECOND: usize = 2 * (1000 / MEETING_TICK.as_millis() as usize);

/// Capacity in single-lane chunks. A diarized payload costs two slots, so
/// the shared admission budget preserves both mono and dual lane-chunk bounds,
/// including mixed backlogs across sessions, without another buffer. At nominal
/// 20-ms ticks this holds 30 seconds / ~5.76 MB PCM of meeting audio; variable
/// chunks do not provide a strict byte or duration bound.
pub const AUDIO_QUEUE_CAPACITY: usize = AUDIO_BACKLOG_CAP_SECONDS as usize * PEAK_CHUNKS_PER_SECOND;

/// Queue slots audio can never take, as its budget stops at
/// [`AUDIO_QUEUE_CAPACITY`]: a session's end or failure still fits when the
/// engine reads nothing.
const CONTROL_MESSAGE_ROOM: usize = 64;

/// What the user is told once the capture thread is dead: only a restart of
/// the app brings it back. `error_labels.slint` translates it.
pub const CAPTURE_WORKER_GONE: &str = "AUDIO_CAPTURE_GONE";

/// Admission is measured in lane chunks, independently of message count.
#[derive(Debug)]
pub(crate) struct AudioQueueBudget {
    capacity: usize,
    reserved: std::sync::atomic::AtomicUsize,
    released: std::sync::Condvar,
    wait_lock: Mutex<()>,
    closed: std::sync::atomic::AtomicBool,
}

impl AudioQueueBudget {
    pub(crate) fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            reserved: std::sync::atomic::AtomicUsize::new(0),
            released: std::sync::Condvar::new(),
            wait_lock: Mutex::new(()),
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn reserve(self: &Arc<Self>, lanes: usize) -> Option<Arc<AudioQueuePermit>> {
        self.reserved
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(lanes)
                    .filter(|next| *next <= self.capacity)
            })
            .ok()
            .map(|_| {
                Arc::new(AudioQueuePermit {
                    budget: Arc::clone(self),
                    lanes,
                })
            })
    }
}

impl AudioQueueBudget {
    fn reserve_tail_with_wait(
        self: &Arc<Self>,
        deadline: Instant,
        mut on_wait: impl FnMut(),
    ) -> Option<Arc<AudioQueuePermit>> {
        let mut guard = self.wait_lock.lock().unwrap();
        loop {
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            if let Some(permit) = self.reserve(1) {
                return Some(permit);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            on_wait();
            guard = self.released.wait_timeout(guard, remaining).unwrap().0;
        }
    }
}

/// Opaque ownership of a queue reservation; clones share one reservation.
#[derive(Debug)]
pub struct AudioQueuePermit {
    budget: Arc<AudioQueueBudget>,
    lanes: usize,
}

impl Drop for AudioQueuePermit {
    fn drop(&mut self) {
        let _guard = self.budget.wait_lock.lock().unwrap();
        self.budget.reserved.fetch_sub(self.lanes, Ordering::AcqRel);
        self.budget.released.notify_one();
    }
}

/// Stop-only tail seam: bounded admission/delivery, explicit loss accounting.
/// The caller sends EOS afterwards regardless of this result.
fn offer_stop_tail(
    sender: &Sender<AudioMessage>,
    mut tail: AudioChunk,
    dropped: &AtomicU64,
    budget: &Arc<AudioQueueBudget>,
    deadline: Instant,
    on_wait: impl FnMut(),
) -> bool {
    let samples = tail.samples.len();
    if let Some(permit) = budget.reserve_tail_with_wait(deadline, on_wait) {
        tail.queue_permit = Some(permit);
        if sender
            .send_timeout(AudioMessage::Chunk(tail), Duration::from_secs(1))
            .is_ok()
        {
            return true;
        }
    }
    dropped.fetch_add(1, Ordering::Relaxed);
    warn!(
        samples,
        "Lost resampler stop tail: capacity/delivery deadline expired or receiver closed"
    );
    false
}

/// Hand one chunk to the engine without blocking (this runs on the
/// real-time mic callback for dictation). A full queue means the engine has
/// not read anything for [`AUDIO_BACKLOG_CAP_SECONDS`]: the chunk is dropped
/// and counted, which is what bounds the startup buffer.
fn offer_chunk(
    sender: &Sender<AudioMessage>,
    mut chunk: AudioChunk,
    dropped_counter: &AtomicU64,
    budget: &Arc<AudioQueueBudget>,
) -> bool {
    if let Some(permit) = budget.reserve(1) {
        chunk.queue_permit = Some(permit);
        if sender.try_send(AudioMessage::Chunk(chunk)).is_ok() {
            return true;
        }
    }
    let dropped = dropped_counter.fetch_add(1, Ordering::Relaxed) + 1;
    if dropped == 1 || dropped.is_multiple_of(100) {
        warn!(
            "Audio queue full (about {AUDIO_BACKLOG_CAP_SECONDS} s waiting for the engine), \
             dropping samples ({dropped} chunks dropped this session)"
        );
    }
    false
}

/// Hand one diarized tick (a Me and a Them chunk covering the same span) to
/// the engine, both or neither. The engine pairs the two lanes sample for
/// sample, so dropping only one of them would shift that lane for the rest
/// of the session. The meeting tick is the only producer while a meeting
/// records. A single reservation and payload make admission and consumption atomic.
pub(crate) fn offer_chunk_pair(
    sender: &Sender<AudioMessage>,
    me: AudioChunk,
    them: AudioChunk,
    dropped_counter: &AtomicU64,
    budget: &Arc<AudioQueueBudget>,
) -> bool {
    if let Some(permit) = budget.reserve(2)
        && sender
            .try_send(AudioMessage::DiarizedPair {
                session_id: me.session_id,
                captured_at: me.captured_at.min(them.captured_at),
                me: me.samples,
                them: them.samples,
                queue_permit: Some(permit),
            })
            .is_ok()
    {
        return true;
    }
    let dropped = dropped_counter.fetch_add(2, Ordering::Relaxed) + 2;
    if dropped <= 2 || dropped % 100 < 2 {
        warn!(
            "Audio queue full (about {AUDIO_BACKLOG_CAP_SECONDS} s waiting for the engine), dropping samples ({dropped} chunks dropped this session)"
        );
    }
    false
}

/// How often the meeting tick re-checks the default output route. Property
/// reads are a handful of cheap HAL calls; polling keeps everything on this
/// thread instead of a listener callback.
const ROUTE_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const ROUTE_CHECK_TICKS: u32 = (ROUTE_CHECK_INTERVAL.as_millis() / MEETING_TICK.as_millis()) as u32;

/// Wake-up cadence during dictation sessions: fast enough to feed the
/// AudioLevel stream for the waveform (the mic health check keeps its own
/// coarser MIC_CHECK_INTERVAL gate, so it does not run this often).
const DICTATION_TICK: Duration = LEVEL_EMIT_INTERVAL;

/// How often an active session verifies its input device is still alive and
/// still the system default (closing the laptop lid switches the default
/// input to a headset or webcam mic — the stream must follow it).
const MIC_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// A live input stream delivers callbacks many times a second. If none
/// arrive for this long the AudioUnit is a zombie (USB dock reboot that
/// never fires cpal's error callback) and the mic leg must be rebuilt.
const MIC_STALE_AFTER: Duration = Duration::from_secs(2);

/// Ceiling on how often AudioLevel is pushed to the frontend. The meeting
/// tick is faster than this; the dictation tick matches this interval, so both
/// modes stream levels at ~15Hz.
const LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(66);

/// Consecutive rebuild failures after which a dictation session (mic is the
/// only source) gives up and ends itself, rather than retrying forever
/// while the UI still claims to be recording. ~10s at the `MIC_CHECK_INTERVAL`
/// cadence — failures closer together than that interval do not increment
/// the counter (a BT/dock DeviceList burst must not burn the 5 slots in ms
/// and then end the session).
const DICTATION_ABORT_AFTER_FAILURES: u32 = 5;

/// `spawn_tap` can block this thread for up to 5s. A missing tap is retried
/// on the next mic rebuild, but not more often than this, so a flapping
/// mic does not stall the mixer every `MIC_CHECK_INTERVAL`.
const TAP_RETRY_INTERVAL: Duration = Duration::from_secs(15);

/// Ceiling on opening the microphone: `build_input_stream` plus `play()`.
/// Both are synchronous CoreAudio calls with no deadline of their own, and
/// one session was measured blocking 72s inside `play()` while coreaudiod
/// failed to start the device's IO thread. A user starting a meeting waits
/// on this call, so the wait has to end even though the cause of the stall
/// is not understood. Well above a healthy open (tens of ms) and above a
/// Bluetooth route switch, far below the minute-scale stall observed.
const MIC_OPEN_TIMEOUT: Duration = Duration::from_secs(8);

/// A device that just blew through `MIC_OPEN_TIMEOUT` fails the same way on
/// the next attempt, and every attempt freezes the capture thread (hence
/// the meeting mixer) for the whole bound. Park it for this long before
/// spending another bound on it, the way `TAP_RETRY_INTERVAL` parks a tap:
/// retrying on the `MIC_CHECK_INTERVAL` cadence would cost the system-audio
/// leg more than the missing microphone does. The park is keyed by device,
/// so picking another input is never delayed by it; a route event does not
/// clear it, because CoreAudio emits one every time this app's own tap
/// retry creates or destroys an aggregate.
const MIC_OPEN_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// What asked `check_mic_health` to look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicCheckTrigger {
    /// The periodic `MIC_CHECK_INTERVAL` tick.
    Tick,
    /// A route event: a device picked, the policy changed, a device came or
    /// went (`refresh_input_route`).
    RouteEvent,
}

/// Decision for one mic-loss episode in `check_mic_health`, given how many
/// rebuilds have failed in a row, whether the session has another audio
/// source to fall back on, and whether this episode already warned once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicLossAction {
    /// Nothing to surface yet; keep retrying at the normal cadence.
    KeepRetrying,
    /// Surface a one-time, non-fatal warning: the mic is gone but another
    /// source (system audio) is still capturing.
    WarnOnce,
    /// No other source exists; give up and end the session.
    Abort,
}

/// Pure decision function backing `check_mic_health`'s mic-loss ladder, kept
/// free of any capture state so it can be unit-tested directly.
fn decide_mic_loss(
    consecutive_failures: u32,
    has_other_source: bool,
    already_warned_this_episode: bool,
) -> MicLossAction {
    if consecutive_failures == 0 {
        return MicLossAction::KeepRetrying;
    }
    if has_other_source {
        if already_warned_this_episode {
            MicLossAction::KeepRetrying
        } else {
            MicLossAction::WarnOnce
        }
    } else if consecutive_failures >= DICTATION_ABORT_AFTER_FAILURES {
        MicLossAction::Abort
    } else {
        MicLossAction::KeepRetrying
    }
}

/// Why opening the microphone did not yield a stream.
enum MicOpenError {
    /// cpal itself refused: bad config, device gone mid-open.
    Failed(String),
    /// The open ran past `MIC_OPEN_TIMEOUT`. A device failure, never a
    /// permission denial: a TCC refusal delivers silent buffers or fails
    /// the build outright, it does not stall inside CoreAudio.
    TimedOut(Duration),
    /// Not attempted: the last open on this device hit the bound less than
    /// `MIC_OPEN_RETRY_INTERVAL` ago.
    Parked,
    /// Not attempted: the previous open on this device is still inside
    /// CoreAudio. Spawning another would stack a second stuck thread and a
    /// second AUHAL instance on a device that is already not answering.
    Busy,
}

impl std::fmt::Display for MicOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(f, "{error}"),
            Self::TimedOut(elapsed) => write!(
                f,
                "Microphone device did not open within {:.1}s (CoreAudio never returned)",
                elapsed.as_secs_f32()
            ),
            Self::Parked => write!(
                f,
                "Microphone device is not responding; not reopened yet after the last timeout"
            ),
            Self::Busy => write!(
                f,
                "Microphone device is not responding; the previous open has not returned yet"
            ),
        }
    }
}

/// An open still inside CoreAudio after the caller stopped waiting.
///
/// Two things can be done with it and the caller decides which: `abandon`
/// it, so it releases whatever it builds instead of starting a device for
/// nobody; or keep it and `try_take` the stream when it finally arrives.
/// The thread is never killed and never joined — one stuck in the HAL would
/// never return — so `is_running` is the only question that can be asked
/// of it.
struct PendingOpen<T> {
    thread: JoinHandle<()>,
    /// Gone once the open has been abandoned: the worker's `send` then fails
    /// and it releases the value itself.
    rx: Option<std::sync::mpsc::Receiver<Result<T, String>>>,
    abandoned: Arc<AtomicBool>,
    started: Instant,
}

impl<T> PendingOpen<T> {
    fn is_running(&self) -> bool {
        !self.thread.is_finished()
    }

    /// Tell the worker nobody is waiting any more, and stop listening.
    ///
    /// Returns a value the worker had already delivered before the flag was
    /// set: dropping the receiver on it would drop it without the release
    /// its `discard` performs, so the caller has to do that itself. An
    /// abandoned open is still worth keeping around — `is_running` is what
    /// stops a second open being spawned on a device that has not answered
    /// the first.
    fn abandon(&mut self) -> Option<T> {
        self.abandoned.store(true, Ordering::Relaxed);
        self.rx
            .take()
            .and_then(|rx| rx.try_recv().ok())
            .and_then(Result::ok)
    }

    /// The stream, if the open has answered since the last look. `Err` is
    /// the open's own failure; `Ok(None)` means it is still inside
    /// CoreAudio, or nobody is listening any more.
    fn try_take(&self) -> Result<Option<T>, String> {
        let Some(rx) = self.rx.as_ref() else {
            return Ok(None);
        };
        match rx.try_recv() {
            Ok(Ok(value)) => Ok(Some(value)),
            Ok(Err(error)) => Err(error),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("Mic open thread died".into()),
        }
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// What a meeting needs to put a late microphone stream to work: the ring
/// its callback already writes into, and the mixer parameters to hand that
/// ring back with. Held while the open is still out, dropped with it.
struct MicAdoption {
    session_id: u64,
    /// UID of the device this open targeted. A session that has moved to
    /// another input since must not be handed this one: `mic_device_uid`
    /// and friends would then describe one device while the live stream
    /// runs on another, and the health check would watch the wrong object.
    device_uid: Option<String>,
    mic_cons: ringbuf::HeapCons<f32>,
    sample_rate: u32,
    channels: u16,
    mic_gain: f32,
}

/// Whether a late microphone stream is still the right one to install.
#[derive(Debug, PartialEq, Eq)]
enum AdoptionVerdict {
    Install,
    Release(&'static str),
}

/// Everything the decision depends on, so it can be made without a device.
struct AdoptionContext<'a> {
    adoption_session: u64,
    active_session: Option<u64>,
    meeting_session: Option<u64>,
    adoption_device: Option<&'a str>,
    current_device: Option<&'a str>,
    has_stream: bool,
}

/// A stream that took a minute to arrive can easily belong to a world that
/// no longer exists. Every reason it might is checked here.
fn adoption_verdict(ctx: AdoptionContext<'_>) -> AdoptionVerdict {
    let Some(active_session) = ctx.active_session else {
        return AdoptionVerdict::Release("the session has ended");
    };
    if active_session != ctx.adoption_session {
        return AdoptionVerdict::Release("it belongs to a session that has ended");
    }
    // The session may have been pointed at another input while this open was
    // out — the user picking one, or a route change resolving elsewhere.
    // Installing it then would leave `mic_device_name/uid/object_id`
    // describing one device and the live stream running on another: the
    // health check would watch the wrong HAL object, and no rebuild would
    // ever correct it.
    if ctx.current_device != ctx.adoption_device {
        return AdoptionVerdict::Release("the session has moved to another input device");
    }
    match ctx.meeting_session {
        None => return AdoptionVerdict::Release("the meeting is gone"),
        Some(meeting_session) if meeting_session != ctx.adoption_session => {
            return AdoptionVerdict::Release("the meeting moved on to another session");
        }
        Some(_) => {}
    }
    if ctx.has_stream {
        return AdoptionVerdict::Release("the session already rebuilt its microphone");
    }
    AdoptionVerdict::Install
}

/// Release a microphone stream nobody is going to install, the way
/// `release_capture_stream` does: pause, then drop, or a Bluetooth headset
/// stays in HFP/mono.
fn release_late_mic_stream(stream: Stream, why: &str) {
    debug!("Late microphone stream released: {why}");
    if let Err(e) = stream.pause() {
        debug!("Pause of a released late mic stream: {e}");
    }
}

/// Run `open` on a throwaway thread and wait at most `timeout` for it.
///
/// A value `open` returns once nobody is waiting is handed to `discard`,
/// which releases it the way `release_capture_stream` does — pause, then
/// drop — so a Bluetooth headset leaves HFP instead of staying in mono. The
/// one case `discard` cannot cover is a value already delivered when the
/// caller gives up; `PendingOpen::abandon` hands that one back for the
/// caller to release. Moving the stream between threads is fine: cpal's
/// CoreAudio `Stream` is `Send` (cpal 0.16 added it).
///
/// On timeout the worker is handed back rather than cut loose, so the
/// caller can either abandon it or wait for its stream on its own clock.
/// The open is given the abandoned flag and must check it before any step
/// with an effect outside this process.
#[allow(clippy::type_complexity)]
fn open_with_timeout<T, F, D>(
    timeout: Duration,
    open: F,
    discard: D,
) -> (Option<PendingOpen<T>>, Result<T, MicOpenError>)
where
    T: Send + 'static,
    F: FnOnce(&AtomicBool) -> Result<T, String> + Send + 'static,
    D: FnOnce(T) + Send + 'static,
{
    let started = Instant::now();
    let abandoned = Arc::new(AtomicBool::new(false));
    let worker_abandoned = Arc::clone(&abandoned);
    let (tx, rx) = std::sync::mpsc::channel::<Result<T, String>>();
    let spawned = std::thread::Builder::new()
        .name("mic-open".into())
        .spawn(move || {
            let outcome = open(&worker_abandoned);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            // Nobody is waiting: this is the only place the true cost of
            // the stall can be reported, and the only place the stream can
            // still be released.
            if worker_abandoned.load(Ordering::Relaxed) {
                match &outcome {
                    Ok(_) => warn!(
                        elapsed_ms,
                        "Microphone open returned after the caller gave up; releasing the stream"
                    ),
                    Err(error) => warn!(
                        elapsed_ms,
                        error, "Microphone open failed after the caller gave up"
                    ),
                }
                if let Ok(value) = outcome {
                    discard(value);
                }
                return;
            }
            match outcome {
                Ok(value) => {
                    // A receiver that is gone means the caller dropped the
                    // pending open without abandoning it: release the stream
                    // here rather than letting it drop without its pause.
                    if let Err(std::sync::mpsc::SendError(Ok(unclaimed))) = tx.send(Ok(value)) {
                        discard(unclaimed);
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                }
            }
        });
    let thread = match spawned {
        Ok(thread) => thread,
        Err(e) => {
            return (
                None,
                Err(MicOpenError::Failed(format!(
                    "Failed to spawn mic open thread: {e}"
                ))),
            );
        }
    };

    match rx.recv_timeout(timeout) {
        Ok(Ok(value)) => (None, Ok(value)),
        Ok(Err(error)) => (None, Err(MicOpenError::Failed(error))),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (
            Some(PendingOpen {
                thread,
                rx: Some(rx),
                abandoned,
                started,
            }),
            Err(MicOpenError::TimedOut(started.elapsed())),
        ),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => (
            None,
            Err(MicOpenError::Failed("Mic open thread died".into())),
        ),
    }
}

/// Whether `device_name` is the device that just ran past the bound, still
/// inside `MIC_OPEN_RETRY_INTERVAL`. Keyed by device so that switching input
/// is never delayed, and a route event resolving back to the same wedged
/// device does not get a fresh bound to burn.
fn mic_open_is_parked(timed_out: Option<&(String, Instant)>, device_name: &str) -> bool {
    timed_out
        .is_some_and(|(parked, at)| parked == device_name && at.elapsed() < MIC_OPEN_RETRY_INTERVAL)
}

/// An open still inside CoreAudio, and the device it targeted. The device
/// name is the same key as the park (`mic_open_timed_out`).
struct PendingMicOpen<T> {
    device_name: String,
    open: PendingOpen<T>,
}

/// Whether an open of `device_name` must be refused because a previous open
/// *of that same device* has not come back from CoreAudio (SOU-126). An open
/// stuck on another device does not block this one: at worst one stuck
/// `mic-open` thread is left per device tried, a trade-off accepted so that
/// switching to a working input never needs a relaunch. If `coreaudiod` is
/// wedged as a whole, each device tried may leave one; none is killed.
fn mic_open_is_busy<T>(
    pending: Option<&PendingMicOpen<T>>,
    orphans: &[PendingMicOpen<T>],
    device_name: &str,
) -> bool {
    pending
        .into_iter()
        .chain(orphans)
        .any(|p| p.device_name == device_name && p.open.is_running())
}

/// Opens still inside CoreAudio after the caller stopped waiting for them,
/// and what a meeting needs to put a late value to work. Generic over the
/// value and the adoption so the poll, adopt and reap sequence runs without
/// a device.
struct MicOpenSlot<T, A> {
    /// The `mic-open` worker of the last attempt, once the caller stopped
    /// waiting for it. A new open *of the same device* is refused while it
    /// runs, so a wedged device cannot stack one stuck thread and one AUHAL
    /// per retry; on a meeting it is also where the stream comes from when
    /// the device finally answers.
    pending: Option<PendingMicOpen<T>>,
    /// Abandoned opens still inside CoreAudio, left behind when an open of
    /// another device started. Nothing is waited for from them any more;
    /// they are kept only so a new open of their device stays `Busy`, and
    /// dropped as soon as their worker returns.
    orphans: Vec<PendingMicOpen<T>>,
    /// Everything needed to put a late stream to work, set when a meeting
    /// gave up waiting for one. Absent on the dictation path, which has
    /// nothing to adopt into and ends the session instead.
    adoption: Option<A>,
}

/// A value the kept open delivered after the caller stopped waiting, with
/// the adoption that was held for it, if any.
struct LateMicOpen<T, A> {
    value: T,
    adoption: Option<A>,
    elapsed_ms: u64,
}

impl<T, A> MicOpenSlot<T, A> {
    fn new() -> Self {
        Self {
            pending: None,
            orphans: Vec::new(),
            adoption: None,
        }
    }

    /// Keep the adoption of an open that ran past the bound: `poll` hands
    /// it over if the device ever answers. Only a timeout gets here with an
    /// open of its own; `Busy` belongs to an earlier attempt whose adoption
    /// is already held, and must not clobber it.
    fn hold_adoption(&mut self, error: &MicOpenError, adoption: A) {
        if matches!(error, MicOpenError::TimedOut(_)) {
            self.adoption = Some(adoption);
        }
    }

    /// Look at the kept open once. Anything but an open still inside
    /// CoreAudio clears it along with its adoption; a delivered value is
    /// handed back with that adoption.
    fn poll(&mut self) -> Option<LateMicOpen<T, A>> {
        let pending = &self.pending.as_ref()?.open;
        let elapsed_ms = pending.elapsed().as_millis() as u64;
        // Asked first, and on purpose: a worker that sends and exits between
        // the look and this question would otherwise be read as a dead end
        // while its value sits unread in the channel.
        let was_running = pending.is_running();
        let value = match pending.try_take() {
            Ok(None) if was_running => return None,
            Ok(None) => None,
            Ok(Some(value)) => Some(value),
            Err(error) => {
                warn!(elapsed_ms, error, "Late microphone open failed");
                None
            }
        };
        self.pending = None;
        let adoption = self.adoption.take();
        value.map(|value| LateMicOpen {
            value,
            adoption,
            elapsed_ms,
        })
    }

    /// Forget a worker that has come back. Keeping a finished one only hides
    /// the next open behind a guard that no longer guards anything.
    ///
    /// Drains first: a value delivered between the last `poll` and here (the
    /// gap inside `check_mic_health` between poll and `start`) would
    /// otherwise be dropped with the receiver and never released: the cpal
    /// 0.15 `StreamInner` leak, and a missed adoption.
    fn reap(&mut self) -> Option<LateMicOpen<T, A>> {
        self.orphans.retain(|p| p.open.is_running());
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.open.is_running())
        {
            return None;
        }
        let delivered = self
            .pending
            .take()
            .and_then(|mut pending| pending.open.abandon());
        let adoption = self.adoption.take();
        delivered.map(|value| LateMicOpen {
            value,
            adoption,
            elapsed_ms: 0,
        })
    }

    /// Abandon the current open and, while its worker still runs, keep it
    /// among the orphans keyed by its device. Drains before forgetting, same
    /// reason as `reap`: the value it returns was delivered between the last
    /// look and now, and the worker will not release it.
    fn orphan(&mut self) -> Option<T> {
        let mut pending = self.pending.take()?;
        self.adoption = None;
        let delivered = pending.open.abandon();
        if pending.open.is_running() {
            self.orphans.push(pending);
        }
        delivered
    }
}

/// What the UI is told about an open that did not yield a stream. A refusal
/// by cpal is not a stall: the device answered, and a retry may work.
fn mic_stall_kind(error: &MicOpenError) -> Option<MicStallKind> {
    match error {
        MicOpenError::Failed(_) => None,
        MicOpenError::TimedOut(_) => Some(MicStallKind::TimedOut),
        MicOpenError::Parked => Some(MicStallKind::Parked),
        MicOpenError::Busy => Some(MicStallKind::Busy),
    }
}

fn log_mic_open_timeout(device_name: &str, elapsed: Duration) {
    warn!(
        device = device_name,
        elapsed_ms = elapsed.as_millis() as u64,
        "Microphone stream did not open within the bound; giving up on the device for now"
    );
}

#[cfg(test)]
mod mic_open_tests {
    use super::*;

    /// Stands in for the cpal stream: the wrapper is what is under test,
    /// not CoreAudio.
    const OPENED: u32 = 7;

    /// Wait for the kept open to answer, the way `poll_pending_mic_open`
    /// does on the capture thread's clock, but without its 2 s cadence.
    fn take_within(pending: &PendingOpen<u32>, bound: Duration) -> Result<Option<u32>, String> {
        let deadline = Instant::now() + bound;
        loop {
            match pending.try_take() {
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                other => return other,
            }
        }
    }

    #[test]
    fn a_stalled_open_gives_the_caller_back_a_timeout() {
        let (discarded_tx, discarded_rx) = std::sync::mpsc::channel();
        let waited = Instant::now();
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(50),
            |_abandoned| {
                std::thread::sleep(Duration::from_millis(400));
                Ok(OPENED)
            },
            move |value| {
                let _ = discarded_tx.send(value);
            },
        );

        let Err(MicOpenError::TimedOut(elapsed)) = opened else {
            panic!("an open past the bound must report a timeout");
        };
        // What every caller but a meeting does with the worker it is handed.
        pending
            .expect("a spawned worker must be handed back")
            .abandon();
        assert!(
            elapsed >= Duration::from_millis(50),
            "the reported elapsed time must cover the bound, got {elapsed:?}"
        );
        assert!(
            waited.elapsed() < Duration::from_millis(400),
            "the caller waited for the stalled open instead of giving up"
        );

        // Released by the thread that built it, never by this one.
        assert_eq!(
            discarded_rx.recv_timeout(Duration::from_secs(5)),
            Ok(OPENED),
            "the abandoned value must be discarded on its own thread"
        );
    }

    /// The wedge was measured inside `play()`, so the flag has to reach the
    /// open before it starts the device: an abandoned attempt that still
    /// starts IO runs a device for a stream nobody will ever receive.
    #[test]
    fn an_abandoned_open_is_told_before_it_starts_the_device() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(50),
            move |abandoned| {
                std::thread::sleep(Duration::from_millis(300));
                let _ = started_tx.send(abandoned.load(Ordering::Relaxed));
                Ok(OPENED)
            },
            |_| {},
        );
        assert!(matches!(opened, Err(MicOpenError::TimedOut(_))));
        pending
            .expect("a spawned worker must be handed back")
            .abandon();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "the worker must see the abandoned flag once the caller gave up"
        );
    }

    /// The handle is what lets the caller refuse a second open while the
    /// first is still inside CoreAudio.
    #[test]
    fn a_stalled_open_leaves_a_worker_the_caller_can_still_see_running() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(50),
            move |_abandoned| {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(OPENED)
            },
            |_| {},
        );
        assert!(matches!(opened, Err(MicOpenError::TimedOut(_))));
        let pending = pending.expect("a spawned worker must be handed back");
        assert!(pending.is_running(), "the worker is still in the open");
        assert_eq!(pending.try_take(), Ok(None), "nothing to take yet");
        let _ = release_tx.send(());
        pending.thread.join().expect("the worker must end cleanly");
    }

    /// The whole point of keeping the worker: a device that answers a minute
    /// late still hands its stream over, instead of the open being cut loose
    /// and the session left without a microphone for good.
    #[test]
    fn a_late_open_still_delivers_its_stream_to_whoever_kept_it() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(50),
            move |abandoned| {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                assert!(
                    !abandoned.load(Ordering::Relaxed),
                    "an open nobody abandoned must not be told it was"
                );
                Ok(OPENED)
            },
            |_| panic!("a stream the caller kept waiting for must not be discarded"),
        );
        assert!(matches!(opened, Err(MicOpenError::TimedOut(_))));
        let pending = pending.expect("a spawned worker must be handed back");

        let _ = release_tx.send(());
        assert_eq!(
            take_within(&pending, Duration::from_secs(5)),
            Ok(Some(OPENED)),
            "the late stream must reach the caller that kept the open"
        );
    }

    /// An open that fails late reports its own error rather than looking
    /// like a stream that never came.
    #[test]
    fn a_late_open_that_fails_reports_its_error() {
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(50),
            |_abandoned| {
                std::thread::sleep(Duration::from_millis(200));
                Err::<u32, String>("Failed to start stream: device gone".into())
            },
            |_| {},
        );
        assert!(matches!(opened, Err(MicOpenError::TimedOut(_))));
        let pending = pending.expect("a spawned worker must be handed back");
        assert_eq!(
            take_within(&pending, Duration::from_secs(5)),
            Err("Failed to start stream: device gone".into())
        );
    }

    /// Forgetting a finished worker without draining drops a delivered stream
    /// without its `pause()` — the race inside `check_mic_health` between
    /// poll (still running, empty) and `start`/`reap` (finished, value waiting).
    #[test]
    fn a_finished_open_still_hands_over_what_it_delivered() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(50),
            move |_abandoned| {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(OPENED)
            },
            |_| panic!("a kept open must not discard on its own thread"),
        );
        assert!(matches!(opened, Err(MicOpenError::TimedOut(_))));
        let mut pending = pending.expect("a spawned worker must be handed back");
        assert!(pending.is_running());
        assert_eq!(pending.try_take(), Ok(None));

        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while pending.is_running() {
            assert!(
                Instant::now() < deadline,
                "worker must finish once released"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // What `reap_pending_mic_open` must do instead of `pending = None`.
        assert_eq!(pending.abandon(), Some(OPENED));
    }

    #[test]
    fn an_open_that_answers_in_time_returns_its_stream() {
        let (_pending, opened) = open_with_timeout(
            Duration::from_secs(5),
            |_abandoned| Ok(OPENED),
            |_| panic!("a delivered value must not be discarded"),
        );
        assert!(matches!(opened, Ok(OPENED)));
    }

    #[test]
    fn a_refused_open_is_a_failure_rather_than_a_timeout() {
        let (_pending, opened) = open_with_timeout(
            Duration::from_secs(5),
            |_abandoned| Err::<u32, String>("Failed to build input stream: device gone".into()),
            |_| {},
        );
        let Err(MicOpenError::Failed(error)) = opened else {
            panic!("cpal's own error must be reported as a failure");
        };
        assert_eq!(error, "Failed to build input stream: device gone");
    }

    /// A stalled device is not a denied microphone: the text a timeout
    /// carries into the log and the session error must not read as one.
    #[test]
    fn a_timeout_never_reads_as_a_permission_denial() {
        for message in [
            MicOpenError::TimedOut(Duration::from_secs(8)).to_string(),
            MicOpenError::Parked.to_string(),
            MicOpenError::Busy.to_string(),
        ] {
            let lowered = message.to_lowercase();
            for permission_word in ["permission", "denied", "access", "authoriz", "privacy"] {
                assert!(
                    !lowered.contains(permission_word),
                    "a device stall must not be worded as a permission problem: {message}"
                );
            }
        }
    }

    /// A worker that stays inside "CoreAudio" until `release` is dropped or
    /// sent to, handed back as a pending open of `device_name`.
    fn stuck_open(device_name: &str) -> (PendingMicOpen<u32>, std::sync::mpsc::Sender<()>) {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(20),
            move |_abandoned| {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(OPENED)
            },
            |_| {},
        );
        assert!(matches!(opened, Err(MicOpenError::TimedOut(_))));
        let open = pending.expect("a spawned worker must be handed back");
        (
            PendingMicOpen {
                device_name: device_name.to_string(),
                open,
            },
            release_tx,
        )
    }

    fn wait_finished(pending: &PendingMicOpen<u32>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while pending.open.is_running() {
            assert!(
                Instant::now() < deadline,
                "worker must finish once released"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A slot as a meeting leaves it after a timeout: the open still out,
    /// and the adoption of session 9 on the built-in microphone held for it.
    fn slot_waiting_on(pending: PendingMicOpen<u32>) -> MicOpenSlot<u32, (u64, &'static str)> {
        let mut slot = MicOpenSlot::new();
        slot.pending = Some(pending);
        slot.hold_adoption(
            &MicOpenError::TimedOut(MIC_OPEN_TIMEOUT),
            (9, "BuiltInMicrophoneDevice"),
        );
        slot
    }

    fn verdict_for(
        late: &LateMicOpen<u32, (u64, &'static str)>,
        active_session: Option<u64>,
        current_device: &str,
    ) -> AdoptionVerdict {
        let (session, device) = late
            .adoption
            .expect("the held adoption must come with the value");
        adoption_verdict(AdoptionContext {
            adoption_session: session,
            active_session,
            meeting_session: Some(session),
            adoption_device: Some(device),
            current_device: Some(current_device),
            has_stream: false,
        })
    }

    /// The `cb8e105` guard: a worker that delivered and returned between two
    /// looks must hand its value over at the reap, not drop it unreleased.
    #[test]
    fn a_reap_hands_over_what_a_finished_open_delivered() {
        let (pending, release) = stuck_open("Dock Mic");
        let mut slot = slot_waiting_on(pending);
        let _ = release.send(());
        wait_finished(slot.pending.as_ref().unwrap());

        let late = slot
            .reap()
            .expect("the value a finished open delivered must not be forgotten");
        assert_eq!(late.value, OPENED);
        assert_eq!(late.adoption, Some((9, "BuiltInMicrophoneDevice")));
        assert!(slot.pending.is_none(), "a finished worker guards nothing");
        assert!(slot.adoption.is_none());
    }

    #[test]
    fn a_reap_leaves_an_open_still_out_alone_and_drops_returned_orphans() {
        let (pending, _release) = stuck_open("Dock Mic");
        let mut slot = slot_waiting_on(pending);
        let (orphan, release_orphan) = stuck_open("AirPods");
        slot.orphans.push(orphan);
        let _ = release_orphan.send(());
        wait_finished(&slot.orphans[0]);

        assert!(slot.reap().is_none());
        assert!(slot.pending.is_some(), "the open is still inside CoreAudio");
        assert!(slot.adoption.is_some(), "the meeting still waits on it");
        assert!(slot.orphans.is_empty(), "a returned orphan guards nothing");
    }

    #[test]
    fn a_poll_waits_while_the_open_is_still_out() {
        let (pending, _release) = stuck_open("Dock Mic");
        let mut slot = slot_waiting_on(pending);

        assert!(slot.poll().is_none());
        assert!(slot.pending.is_some());
        assert_eq!(slot.adoption, Some((9, "BuiltInMicrophoneDevice")));
    }

    /// A worker that sent and returned before the poll looked is read as a
    /// delivery, never as a dead end, and its value goes to the meeting that
    /// held an adoption for it.
    #[test]
    fn a_poll_hands_a_late_value_to_the_meeting_waiting_for_it() {
        let (pending, release) = stuck_open("Dock Mic");
        let mut slot = slot_waiting_on(pending);
        let _ = release.send(());
        wait_finished(slot.pending.as_ref().unwrap());

        let late = slot.poll().expect("a delivered value must be handed over");
        assert_eq!(late.value, OPENED);
        assert!(slot.pending.is_none());
        assert!(slot.adoption.is_none());
        assert_eq!(
            verdict_for(&late, Some(9), "BuiltInMicrophoneDevice"),
            AdoptionVerdict::Install
        );
    }

    #[test]
    fn a_poll_hands_over_a_value_the_world_moved_away_from_for_release() {
        for (what, active_session, current_device) in [
            ("session ended", None, "BuiltInMicrophoneDevice"),
            ("device changed", Some(9), "AirPodsDevice"),
        ] {
            let (pending, release) = stuck_open("Dock Mic");
            let mut slot = slot_waiting_on(pending);
            let _ = release.send(());
            wait_finished(slot.pending.as_ref().unwrap());

            let late = slot
                .poll()
                .unwrap_or_else(|| panic!("{what}: the value must come back to be released"));
            assert!(
                matches!(
                    verdict_for(&late, active_session, current_device),
                    AdoptionVerdict::Release(_)
                ),
                "{what}: a stream nobody can use must be released"
            );
            assert!(slot.pending.is_none() && slot.adoption.is_none());
        }
    }

    #[test]
    fn a_poll_clears_an_open_that_failed_late() {
        let (pending, opened) = open_with_timeout(
            Duration::from_millis(20),
            |_abandoned| {
                std::thread::sleep(Duration::from_millis(100));
                Err::<u32, String>("Failed to start stream: device gone".into())
            },
            |_| {},
        );
        assert!(matches!(opened, Err(MicOpenError::TimedOut(_))));
        let pending = PendingMicOpen {
            device_name: "Dock Mic".into(),
            open: pending.expect("a spawned worker must be handed back"),
        };
        wait_finished(&pending);
        let mut slot = slot_waiting_on(pending);

        assert!(slot.poll().is_none());
        assert!(slot.pending.is_none(), "a failed open guards nothing");
        assert!(slot.adoption.is_none(), "nothing will arrive for it");
    }

    /// Nobody listening any more and the worker gone: a dead end, cleared
    /// rather than kept as a guard on a device that has answered.
    #[test]
    fn a_poll_clears_a_returned_open_nobody_listens_to() {
        let (mut pending, release) = stuck_open("Dock Mic");
        assert_eq!(pending.open.abandon(), None);
        let _ = release.send(());
        wait_finished(&pending);
        let mut slot = slot_waiting_on(pending);

        assert!(slot.poll().is_none());
        assert!(slot.pending.is_none());
        assert!(slot.adoption.is_none());
    }

    /// Only a timeout leaves an open of its own out. A `Busy` start belongs
    /// to the earlier attempt whose adoption is already held.
    #[test]
    fn only_a_timeout_replaces_the_held_adoption() {
        let mut slot = MicOpenSlot::<u32, u64>::new();
        slot.hold_adoption(&MicOpenError::TimedOut(MIC_OPEN_TIMEOUT), 9);
        for refused in [
            MicOpenError::Busy,
            MicOpenError::Parked,
            MicOpenError::Failed("gone".into()),
        ] {
            slot.hold_adoption(&refused, 10);
            assert_eq!(slot.adoption, Some(9), "{refused} clobbered the adoption");
        }
        slot.hold_adoption(&MicOpenError::TimedOut(MIC_OPEN_TIMEOUT), 11);
        assert_eq!(slot.adoption, Some(11));
    }

    #[test]
    fn orphaning_releases_what_was_delivered_and_keeps_only_a_running_worker() {
        let (pending, release) = stuck_open("Dock Mic");
        let mut slot = slot_waiting_on(pending);
        let _ = release.send(());
        wait_finished(slot.pending.as_ref().unwrap());
        assert_eq!(slot.orphan(), Some(OPENED), "the caller must release it");
        assert!(slot.orphans.is_empty(), "a returned worker guards nothing");
        assert!(slot.adoption.is_none());

        let (pending, _release) = stuck_open("AirPods");
        let mut slot = slot_waiting_on(pending);
        assert_eq!(slot.orphan(), None);
        assert!(slot.pending.is_none());
        assert!(slot.adoption.is_none());
        assert_eq!(
            slot.orphans.len(),
            1,
            "a running worker keeps its device Busy"
        );
    }

    /// SOU-126 AC1/AC2: a stuck open refuses its own device only.
    #[test]
    fn a_stuck_open_is_busy_for_its_device_and_not_for_another() {
        let (pending, release) = stuck_open("Dock Mic");
        assert!(mic_open_is_busy(Some(&pending), &[], "Dock Mic"));
        assert!(!mic_open_is_busy(Some(&pending), &[], "AirPods"));

        let _ = release.send(());
        wait_finished(&pending);
        assert!(
            !mic_open_is_busy(Some(&pending), &[], "Dock Mic"),
            "an open that came back guards nothing"
        );
    }

    /// An abandoned open left behind by a switch to another device keeps
    /// its own device Busy, and only that one.
    #[test]
    fn an_orphaned_open_still_refuses_its_device() {
        let (mut orphan, _release) = stuck_open("Dock Mic");
        let _ = orphan.open.abandon();
        let (current, _release_current) = stuck_open("AirPods");
        let orphans = [orphan];

        assert!(mic_open_is_busy(Some(&current), &orphans, "Dock Mic"));
        assert!(mic_open_is_busy(Some(&current), &orphans, "AirPods"));
        assert!(!mic_open_is_busy(
            Some(&current),
            &orphans,
            "MacBook Pro Microphone"
        ));
        assert!(!mic_open_is_busy::<u32>(None, &[], "Dock Mic"));
    }

    #[test]
    fn only_a_device_that_does_not_answer_is_reported_as_stalled() {
        assert_eq!(mic_stall_kind(&MicOpenError::Failed("gone".into())), None);
        assert_eq!(
            mic_stall_kind(&MicOpenError::TimedOut(Duration::from_secs(8))),
            Some(MicStallKind::TimedOut)
        );
        assert_eq!(
            mic_stall_kind(&MicOpenError::Parked),
            Some(MicStallKind::Parked)
        );
        assert_eq!(
            mic_stall_kind(&MicOpenError::Busy),
            Some(MicStallKind::Busy)
        );
    }

    fn adoption_of(session: u64) -> AdoptionContext<'static> {
        AdoptionContext {
            adoption_session: session,
            active_session: Some(session),
            meeting_session: Some(session),
            adoption_device: Some("BuiltInMicrophoneDevice"),
            current_device: Some("BuiltInMicrophoneDevice"),
            has_stream: false,
        }
    }

    #[test]
    fn a_late_stream_for_the_running_meeting_is_installed() {
        assert_eq!(adoption_verdict(adoption_of(9)), AdoptionVerdict::Install);
    }

    /// Everything a minute-late stream can outlive. Each of these installed
    /// would be worse than no microphone: a stream nobody drains, or one the
    /// health check is not watching.
    #[test]
    fn a_late_stream_is_released_when_the_world_moved_on() {
        for (what, ctx) in [
            (
                "session ended",
                AdoptionContext {
                    active_session: None,
                    ..adoption_of(9)
                },
            ),
            (
                "another session",
                AdoptionContext {
                    active_session: Some(10),
                    ..adoption_of(9)
                },
            ),
            (
                "meeting gone",
                AdoptionContext {
                    meeting_session: None,
                    ..adoption_of(9)
                },
            ),
            (
                "meeting moved on",
                AdoptionContext {
                    meeting_session: Some(10),
                    ..adoption_of(9)
                },
            ),
            (
                "microphone already rebuilt",
                AdoptionContext {
                    has_stream: true,
                    ..adoption_of(9)
                },
            ),
        ] {
            assert!(
                matches!(adoption_verdict(ctx), AdoptionVerdict::Release(_)),
                "a late stream must not be installed after {what}"
            );
        }
    }

    /// The wedged built-in answers a minute after the user plugged in a
    /// headset. Installing it would leave the session recording the device
    /// the user moved away from, with the health check watching the other
    /// one — and no rebuild would ever notice.
    #[test]
    fn a_late_stream_from_a_device_the_session_left_is_released() {
        let ctx = AdoptionContext {
            adoption_device: Some("BuiltInMicrophoneDevice"),
            current_device: Some("com.shure.mv7"),
            ..adoption_of(9)
        };
        assert_eq!(
            adoption_verdict(ctx),
            AdoptionVerdict::Release("the session has moved to another input device")
        );
    }

    /// The park belongs to the device that stalled. CoreAudio emits a
    /// device-list notification every time the app's own tap retry creates
    /// or destroys an aggregate, and those used to clear the park and hand
    /// the same dead device another full bound.
    #[test]
    fn the_park_holds_for_the_stalled_device_only() {
        let timed_out = ("MacBook Pro Microphone".to_string(), Instant::now());
        assert!(
            mic_open_is_parked(Some(&timed_out), "MacBook Pro Microphone"),
            "the device that just stalled must not be reopened immediately"
        );
        assert!(
            !mic_open_is_parked(Some(&timed_out), "Shure MV7"),
            "picking another input must never be delayed by the park"
        );
        assert!(
            !mic_open_is_parked(None, "MacBook Pro Microphone"),
            "nothing has stalled yet"
        );
    }

    #[test]
    fn the_park_expires_with_the_retry_interval() {
        let stale = (
            "MacBook Pro Microphone".to_string(),
            Instant::now() - (MIC_OPEN_RETRY_INTERVAL + Duration::from_secs(1)),
        );
        assert!(!mic_open_is_parked(Some(&stale), "MacBook Pro Microphone"));
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// True when the cpal input callback has been silent longer than `threshold`.
fn mic_callbacks_stale(last_callback_ms: u64, now_ms: u64, threshold: Duration) -> bool {
    last_callback_ms > 0 && now_ms.saturating_sub(last_callback_ms) >= threshold.as_millis() as u64
}

/// USB unplug/replug keeps the device UID and allocates a new CoreAudio
/// object. `None` current means the UID disappeared from the HAL list.
fn opened_device_replaced(opened_id: Option<u32>, current_id: Option<u32>) -> bool {
    match (opened_id, current_id) {
        (Some(opened), Some(current)) => opened != current,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Whether the capture leg should be torn down and reopened. UID-only
/// comparison misses dock reboots: the UID still resolves, the stream is
/// just bound to a dead HAL object.
fn should_rebuild_mic(
    stream_failed: bool,
    callbacks_stale: bool,
    device_replaced: bool,
    device_not_alive: bool,
    resolved_changed: bool,
) -> bool {
    stream_failed || callbacks_stale || device_replaced || device_not_alive || resolved_changed
}

/// Keep the meeting tap/mixer across a mic rebuild of the same session.
/// Tearing them down first meant a failed reopen also killed system audio,
/// after which the `capture_system_audio` *request* still counted as a
/// fallback and the session recorded silence.
///
/// `tap_owned` is a live `TapHandle`, not the request. A `MeetingState`
/// whose `spawn_tap` failed (`tap: None`) must fall through and retry —
/// unless `tap_retry_ready` is false, which rate-limits the 5s spawn.
fn should_reuse_meeting(
    existing_session: Option<u64>,
    new_session: u64,
    capture_system_audio: bool,
    tap_owned: bool,
    tap_retry_ready: bool,
) -> bool {
    if !(capture_system_audio && existing_session == Some(new_session)) {
        return false;
    }
    tap_owned || !tap_retry_ready
}

/// Why the system-audio leg is gone after a tap (re)start failed inside a
/// running session. An unsupported OS (a real version check) explains more
/// than "the tap went away"; everything else, including CreateProcessTap,
/// is a lost tap. `PermissionDenied` stays in the match so a future
/// verified TCC check still surfaces instead of being flattened.
#[cfg(target_os = "macos")]
fn mid_session_tap_reason(error: &str) -> crate::app_events::SystemAudioReason {
    use crate::app_events::SystemAudioReason;
    match crate::audio::system_tap::failure_reason(error) {
        reason @ (SystemAudioReason::PermissionDenied | SystemAudioReason::Unsupported) => reason,
        SystemAudioReason::Silent
        | SystemAudioReason::NoSamples
        | SystemAudioReason::TapLost
        | SystemAudioReason::StartFailed
        | SystemAudioReason::ProbeFailed
        | SystemAudioReason::Disabled => SystemAudioReason::TapLost,
    }
}

/// Count a rebuild failure only when `min_interval` has elapsed since the
/// last counted one. Returns the new (count, timestamp-of-this-count).
fn count_rebuild_failure(
    failures: u32,
    last_counted: Option<Instant>,
    now: Instant,
    min_interval: Duration,
) -> (u32, Instant) {
    match last_counted {
        Some(t) if now.saturating_duration_since(t) < min_interval => (failures, t),
        _ => (failures.saturating_add(1), now),
    }
}

/// The abort ladder is per-session. A meeting that KeepRetrying-ed on a
/// live tap can leave the counter at 50; the next dictation must not
/// Abort on its first transient SetInputPolicy.
fn reset_mic_loss_ladder(
    failures: &mut u32,
    last_counted: &mut Option<Instant>,
    warned: &mut bool,
) {
    *failures = 0;
    *last_counted = None;
    *warned = false;
}

/// The mic-loss ladder's "other source" is a tap that is actually running,
/// not the user's setting. A meeting that requested system audio but never
/// got a tap (or lost it) is dictation: abort rather than fake-record.
fn has_fallback_audio(tap_live: bool) -> bool {
    tap_live
}

/// Fallback rate when the device's current one can't be read. 48 kHz is what
/// every conferencing stack negotiates; the device maximum is not, and picking
/// it is what broke other apps.
const FALLBACK_INPUT_SAMPLE_RATE: u32 = 48_000;

/// Rate to open a shared input device at.
///
/// cpal writes `kAudioDevicePropertyNominalSampleRate` from
/// `build_input_stream` whenever the requested rate differs from the device's
/// current one, and that property is machine-wide: opening the built-in mic at
/// its 96 kHz maximum re-rates it for every other client. Meeting apps that
/// bring up their own pipeline afterwards (Teams) fail to start on a mic above
/// 48 kHz, so keep whatever rate the device is already on and let CoreAudio
/// stay untouched. Souffle resamples to the engine rate regardless, so a
/// higher device rate buys nothing.
///
/// A leftover high rate from ≤ v0.9.0 is repaired only when the user clicks
/// Reset in Settings. See [`super::sample_rate::reset_input_sample_rate`].
fn choose_input_sample_rate(current: Option<u32>, min: u32, max: u32) -> u32 {
    match current {
        Some(rate) if (min..=max).contains(&rate) => rate,
        _ => FALLBACK_INPUT_SAMPLE_RATE.clamp(min, max),
    }
}

/// Prefer an F32 range that already covers `current`, so we don't fall back
/// and re-rate the device just because the first listed range is narrower.
fn pick_input_config_range(
    supported: &[SupportedStreamConfigRange],
    current: Option<u32>,
) -> Option<SupportedStreamConfigRange> {
    let f32_ranges: Vec<_> = supported
        .iter()
        .filter(|c| c.sample_format() == SampleFormat::F32)
        .cloned()
        .collect();
    let candidates: &[SupportedStreamConfigRange] = if f32_ranges.is_empty() {
        supported
    } else {
        &f32_ranges
    };

    if let Some(rate) = current
        && let Some(range) = candidates
            .iter()
            .find(|c| (c.min_sample_rate()..=c.max_sample_rate()).contains(&rate))
    {
        return Some(*range);
    }
    candidates.first().cloned()
}

#[cfg(test)]
mod input_rate_tests {
    use super::*;

    /// The whole point: never move a rate another app may depend on.
    #[test]
    fn keeps_the_rate_the_device_already_runs_at() {
        assert_eq!(
            choose_input_sample_rate(Some(96_000), 8_000, 96_000),
            96_000
        );
        assert_eq!(
            choose_input_sample_rate(Some(48_000), 8_000, 96_000),
            48_000
        );
        assert_eq!(
            choose_input_sample_rate(Some(16_000), 8_000, 96_000),
            16_000
        );
    }

    #[test]
    fn falls_back_to_48k_when_the_current_rate_is_unknown() {
        assert_eq!(choose_input_sample_rate(None, 8_000, 96_000), 48_000);
    }

    /// A stale reading from another device, or a rate the range no longer
    /// covers, must not be requested: cpal would reject the whole stream.
    #[test]
    fn ignores_a_current_rate_outside_the_supported_range() {
        assert_eq!(
            choose_input_sample_rate(Some(192_000), 8_000, 96_000),
            48_000
        );
    }

    #[test]
    fn clamps_the_fallback_into_a_narrow_range() {
        assert_eq!(choose_input_sample_rate(None, 16_000, 16_000), 16_000);
        assert_eq!(choose_input_sample_rate(None, 88_200, 192_000), 88_200);
    }

    fn f32_range(min: u32, max: u32) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(
            1,
            min,
            max,
            cpal::SupportedBufferSize::Unknown,
            SampleFormat::F32,
        )
    }

    #[test]
    fn picks_later_f32_range_that_covers_current() {
        let ranges = vec![f32_range(8_000, 44_100), f32_range(48_000, 96_000)];
        let picked = pick_input_config_range(&ranges, Some(48_000)).unwrap();
        assert_eq!(picked.min_sample_rate(), 48_000);
        assert_eq!(picked.max_sample_rate(), 96_000);
        let rate = choose_input_sample_rate(
            Some(48_000),
            picked.min_sample_rate(),
            picked.max_sample_rate(),
        );
        assert_eq!(rate, 48_000);
    }

    #[test]
    fn first_f32_range_still_wins_when_it_covers_current() {
        let ranges = vec![f32_range(8_000, 96_000), f32_range(48_000, 48_000)];
        let picked = pick_input_config_range(&ranges, Some(48_000)).unwrap();
        assert_eq!(picked.min_sample_rate(), 8_000);
        assert_eq!(picked.max_sample_rate(), 96_000);
    }

    #[test]
    fn falls_back_to_first_f32_when_current_fits_none() {
        let ranges = vec![f32_range(8_000, 16_000), f32_range(44_100, 44_100)];
        let picked = pick_input_config_range(&ranges, Some(48_000)).unwrap();
        assert_eq!(picked.min_sample_rate(), 8_000);
        assert_eq!(picked.max_sample_rate(), 16_000);
    }
}

#[cfg(test)]
mod mic_loss_tests {
    use super::*;

    #[test]
    fn keeps_retrying_with_no_failures_yet() {
        assert_eq!(
            decide_mic_loss(0, false, false),
            MicLossAction::KeepRetrying
        );
        assert_eq!(decide_mic_loss(0, true, false), MicLossAction::KeepRetrying);
    }

    #[test]
    fn dictation_keeps_retrying_below_threshold() {
        for n in 1..DICTATION_ABORT_AFTER_FAILURES {
            assert_eq!(
                decide_mic_loss(n, false, false),
                MicLossAction::KeepRetrying,
                "failure {n} should not abort yet"
            );
        }
    }

    #[test]
    fn dictation_aborts_at_threshold() {
        assert_eq!(
            decide_mic_loss(DICTATION_ABORT_AFTER_FAILURES, false, false),
            MicLossAction::Abort
        );
        assert_eq!(
            decide_mic_loss(DICTATION_ABORT_AFTER_FAILURES + 3, false, false),
            MicLossAction::Abort
        );
    }

    #[test]
    fn meeting_never_aborts_even_well_past_threshold() {
        assert_eq!(
            decide_mic_loss(DICTATION_ABORT_AFTER_FAILURES + 50, true, true),
            MicLossAction::KeepRetrying
        );
    }

    #[test]
    fn meeting_warns_once_then_keeps_retrying_quietly() {
        assert_eq!(decide_mic_loss(1, true, false), MicLossAction::WarnOnce);
        assert_eq!(decide_mic_loss(2, true, true), MicLossAction::KeepRetrying);
        assert_eq!(decide_mic_loss(9, true, true), MicLossAction::KeepRetrying);
    }

    #[test]
    fn meeting_rearms_after_episode_flag_clears() {
        // A caller resets `already_warned_this_episode` to false once a
        // rebuild succeeds; the next loss episode should warn again.
        assert_eq!(decide_mic_loss(1, true, false), MicLossAction::WarnOnce);
    }

    #[test]
    fn callbacks_stale_after_threshold_not_before() {
        let t0 = 1_000;
        assert!(!mic_callbacks_stale(t0, t0 + 1_999, MIC_STALE_AFTER));
        assert!(mic_callbacks_stale(t0, t0 + 2_000, MIC_STALE_AFTER));
        assert!(
            !mic_callbacks_stale(0, t0 + 10_000, MIC_STALE_AFTER),
            "unset timestamp must not look stale (pre-start)"
        );
    }

    #[test]
    fn replaced_when_object_id_changes_or_uid_vanishes() {
        assert!(!opened_device_replaced(Some(42), Some(42)));
        assert!(opened_device_replaced(Some(42), Some(99)));
        assert!(opened_device_replaced(Some(42), None));
        assert!(!opened_device_replaced(None, Some(99)));
        assert!(!opened_device_replaced(None, None));
    }

    #[test]
    fn rebuilds_on_dock_reboot_signals_not_just_uid_change() {
        assert!(
            !should_rebuild_mic(false, false, false, false, false),
            "healthy stream must not rebuild"
        );
        assert!(
            should_rebuild_mic(false, false, true, false, false),
            "same UID, new HAL object (USB replug)"
        );
        assert!(
            should_rebuild_mic(false, true, false, false, false),
            "callbacks stopped"
        );
        assert!(
            should_rebuild_mic(false, false, false, true, false),
            "DeviceIsAlive flipped off"
        );
        assert!(should_rebuild_mic(true, false, false, false, false));
        assert!(should_rebuild_mic(false, false, false, false, true));
    }

    #[test]
    fn reuses_meeting_only_for_same_session_with_system_audio() {
        assert!(should_reuse_meeting(Some(7), 7, true, true, false));
        assert!(
            !should_reuse_meeting(Some(7), 8, true, true, false),
            "a new session must tear the old tap down"
        );
        assert!(
            !should_reuse_meeting(Some(7), 7, false, true, false),
            "dictation must not keep a leftover meeting tap"
        );
        assert!(!should_reuse_meeting(None, 7, true, true, false));
    }

    #[test]
    fn missing_tap_is_retried_once_the_window_opens() {
        assert!(
            should_reuse_meeting(Some(7), 7, true, false, false),
            "a just-failed spawn_tap must not be retried on the next 2s tick"
        );
        assert!(
            !should_reuse_meeting(Some(7), 7, true, false, true),
            "a MeetingState with tap: None must fall through to spawn_tap"
        );
        assert!(
            should_reuse_meeting(Some(7), 7, true, true, true),
            "an owned tap is never torn down just because the retry window opened"
        );
    }

    #[test]
    fn rebuild_failures_are_not_counted_inside_the_check_interval() {
        let t0 = Instant::now();
        let (n1, t1) = count_rebuild_failure(0, None, t0, MIC_CHECK_INTERVAL);
        assert_eq!(n1, 1);
        let (n2, t2) = count_rebuild_failure(
            n1,
            Some(t1),
            t0 + Duration::from_millis(10),
            MIC_CHECK_INTERVAL,
        );
        assert_eq!(n2, 1, "a DeviceList burst must not burn the abort ladder");
        assert_eq!(t2, t1);
        let (n3, _) =
            count_rebuild_failure(n2, Some(t1), t0 + MIC_CHECK_INTERVAL, MIC_CHECK_INTERVAL);
        assert_eq!(n3, 2);
    }

    #[test]
    fn mic_loss_ladder_resets_between_sessions() {
        let mut failures = 50;
        let mut last = Some(Instant::now());
        let mut warned = true;
        reset_mic_loss_ladder(&mut failures, &mut last, &mut warned);
        assert_eq!(failures, 0);
        assert_eq!(last, None);
        assert!(!warned);
        let (n, _) = count_rebuild_failure(failures, last, Instant::now(), MIC_CHECK_INTERVAL);
        assert_eq!(n, 1, "first failure of the new session counts from zero");
        assert_eq!(
            decide_mic_loss(n, false, false),
            MicLossAction::KeepRetrying,
            "a leftover meeting counter must not abort the next dictation"
        );
    }

    #[test]
    fn fallback_is_a_live_tap_not_the_system_audio_setting() {
        // The setting alone used to keep a meeting alive after a rebuild
        // had already dropped the tap — UI still "recording", no audio.
        assert!(
            !has_fallback_audio(false),
            "tap missing → abort like dictation"
        );
        assert!(has_fallback_audio(true));
        assert_eq!(
            decide_mic_loss(
                DICTATION_ABORT_AFTER_FAILURES,
                has_fallback_audio(false),
                false
            ),
            MicLossAction::Abort
        );
        assert_eq!(
            decide_mic_loss(
                DICTATION_ABORT_AFTER_FAILURES,
                has_fallback_audio(true),
                false
            ),
            MicLossAction::WarnOnce
        );
    }
}

/// Gates AudioLevel emission to at most once per `LEVEL_EMIT_INTERVAL`.
struct AudioLevelThrottle {
    last_emit: Option<Instant>,
}

impl AudioLevelThrottle {
    fn new() -> Self {
        Self { last_emit: None }
    }

    /// Whether enough time has passed since the last emit to send another one.
    /// Always true the first time (or after `reset`).
    fn should_emit(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last_emit
            && now.duration_since(last) < LEVEL_EMIT_INTERVAL
        {
            return false;
        }
        self.last_emit = Some(now);
        true
    }

    /// Forget the last emit so the next session's first tick emits immediately
    /// instead of waiting out the interval left over from a previous session.
    fn reset(&mut self) {
        self.last_emit = None;
    }
}

#[cfg(test)]
mod system_audio_status_tests {
    use super::status_test_support::{LOCK, reset, set_counts};
    use super::*;
    use crate::app_events::SystemAudioReason;

    #[test]
    fn stored_status_reports_the_live_counts() {
        let _guard = LOCK.lock().unwrap();
        reset();

        emit_system_audio_status(true, None, None);
        let stored = system_audio_status().unwrap();
        assert_eq!((stored.samples, stored.signal_samples), (0, 0));

        set_counts(96_000, 4_800);
        let stored = system_audio_status().unwrap();
        assert_eq!((stored.samples, stored.signal_samples), (96_000, 4_800));
    }

    /// SOU-119 AC8, the case the ticket exists for: the tap is up and the
    /// device clock keeps handing over frames, all of them silence.
    #[test]
    fn a_tap_delivering_only_silence_is_judged_silent() {
        let _guard = LOCK.lock().unwrap();
        reset();

        emit_system_audio_status(true, None, None);
        set_counts(48_000 * 3_600, 0);

        let audio = session_system_audio().expect("verdict must exist");
        assert!(audio.active, "the tap did run");
        assert!(audio.samples > 0, "and it did deliver frames");
        assert_eq!(audio.reason_code, Some(SystemAudioReason::Silent));
        assert!(audio.degraded());
    }

    /// And the other half of AC8: no frame at all is a different failure.
    #[test]
    fn a_tap_that_delivered_nothing_is_told_apart_from_a_silent_one() {
        let _guard = LOCK.lock().unwrap();
        reset();

        emit_system_audio_status(true, None, None);

        let audio = session_system_audio().expect("verdict must exist");
        assert_eq!(audio.samples, 0);
        assert_eq!(audio.reason_code, Some(SystemAudioReason::NoSamples));
        assert!(audio.degraded());
    }

    /// SOU-119 AC6: a leg that carried audio leaves nothing to warn about.
    #[test]
    fn healthy_leg_is_persisted_without_a_reason() {
        let _guard = LOCK.lock().unwrap();
        reset();

        emit_system_audio_status(true, None, None);
        set_counts(96_000, 96_000);

        let audio = session_system_audio().expect("verdict must exist");
        assert!(audio.active);
        assert_eq!(audio.signal_samples, 96_000);
        assert_eq!(audio.reason_code, None);
        assert!(!audio.degraded());
    }

    #[test]
    fn inactive_verdict_keeps_its_own_reason() {
        let _guard = LOCK.lock().unwrap();
        reset();

        emit_system_audio_status(
            false,
            Some(SystemAudioReason::TapLost),
            Some("aggregate device vanished".into()),
        );

        let audio = session_system_audio().expect("verdict must exist");
        assert!(!audio.active);
        assert_eq!(audio.reason_code, Some(SystemAudioReason::TapLost));
        assert_eq!(audio.reason.as_deref(), Some("aggregate device vanished"));
        assert!(audio.degraded());
    }

    /// The stop path clears the snapshot so a stale reason cannot outlive its
    /// session; whatever is persisted must be read before that.
    #[test]
    fn cleared_snapshot_yields_no_verdict() {
        let _guard = LOCK.lock().unwrap();
        reset();

        assert!(session_system_audio().is_none());
    }

    /// A stop that times out leaves the previous session's tick running past
    /// the next session's start. Its totals must not land on the new meeting
    /// and hide a silent leg.
    #[test]
    fn a_tick_from_a_previous_session_cannot_write_the_new_ones_counts() {
        let _guard = LOCK.lock().unwrap();
        reset();

        begin_system_audio_session(7);
        publish_system_audio_counts(7, 48_000, 48_000);
        begin_system_audio_session(8);
        publish_system_audio_counts(7, 96_000, 96_000);

        assert_eq!(system_audio_counts(), (0, 0));
        publish_system_audio_counts(8, 480, 0);
        assert_eq!(system_audio_counts(), (480, 0));
    }

    #[test]
    fn a_mid_session_tap_failure_keeps_the_reason_that_explains_most() {
        assert_eq!(
            mid_session_tap_reason("AudioDeviceStart failed (-66748)"),
            SystemAudioReason::TapLost
        );
        assert_eq!(
            mid_session_tap_reason("AudioHardwareCreateProcessTap failed (560227702)"),
            SystemAudioReason::TapLost,
            "CreateProcessTap is not a verified permission denial"
        );
        assert_eq!(
            mid_session_tap_reason("System audio capture requires macOS 14.4 or later"),
            SystemAudioReason::Unsupported
        );
    }

    /// A timed-out stop of session 7 must not wipe session 8's snapshot.
    #[test]
    fn stop_does_not_clear_a_newer_session_snapshot() {
        let _guard = LOCK.lock().unwrap();
        reset();

        begin_system_audio_session(7);
        emit_system_audio_status(false, Some(SystemAudioReason::Disabled), None);
        begin_system_audio_session(8);
        emit_system_audio_status(true, None, None);

        clear_system_audio_status_if_current_session(7);
        let stored = system_audio_status().expect("session 8 snapshot must survive");
        assert!(stored.active, "the late stop of 7 must not clear 8");

        clear_system_audio_status_if_current_session(8);
        assert!(system_audio_status().is_none());
    }

    /// An abort that never reaches `stop()` (AudioGone) must not leave its
    /// reason for the next meeting to inherit.
    #[test]
    fn begin_drops_the_previous_session_snapshot() {
        let _guard = LOCK.lock().unwrap();
        reset();

        begin_system_audio_session(7);
        emit_system_audio_status(false, Some(SystemAudioReason::Disabled), None);
        assert!(system_audio_status().is_some());

        begin_system_audio_session(8);
        assert!(
            system_audio_status().is_none(),
            "session 8 must start with no snapshot until it emits its own"
        );
    }
}

#[cfg(test)]
mod level_throttle_tests {
    use super::*;

    /// The route check is expressed in seconds; if the tick changes, the
    /// derived counter must still land on that interval.
    #[test]
    fn route_check_counter_matches_its_interval() {
        assert_eq!(
            MEETING_TICK * ROUTE_CHECK_TICKS,
            ROUTE_CHECK_INTERVAL,
            "ROUTE_CHECK_TICKS no longer divides evenly into the tick"
        );
    }

    #[test]
    fn emits_immediately_then_suppresses_within_interval() {
        let mut throttle = AudioLevelThrottle::new();
        let t0 = Instant::now();
        assert!(throttle.should_emit(t0));
        assert!(!throttle.should_emit(t0 + Duration::from_millis(30)));
        assert!(!throttle.should_emit(t0 + Duration::from_millis(65)));
    }

    #[test]
    fn emits_again_once_interval_elapses() {
        let mut throttle = AudioLevelThrottle::new();
        let t0 = Instant::now();
        assert!(throttle.should_emit(t0));
        assert!(throttle.should_emit(t0 + Duration::from_millis(66)));
    }

    #[test]
    fn reset_allows_immediate_emit() {
        let mut throttle = AudioLevelThrottle::new();
        let t0 = Instant::now();
        assert!(throttle.should_emit(t0));
        throttle.reset();
        assert!(throttle.should_emit(t0 + Duration::from_millis(1)));
    }
}

/// Everything needed to rebuild the capture leg mid-session when the input
/// device fails or the default input changes.
#[derive(Clone)]
struct StartParams {
    session_id: u64,
    target_sample_rate: u32,
    mic_gain: f32,
    capture_system_audio: bool,
    diarize: bool,
    /// File to record mixed meeting audio to, if the retention setting is
    /// not `off`. `None` for dictation sessions and for meetings recorded
    /// with retention off.
    record_path: Option<PathBuf>,
    meeting_audio_diagnostic: bool,
    wanted: Option<StillWanted>,
}

impl StartParams {
    /// Whether the microphone may still open for this session.
    fn is_wanted(&self) -> bool {
        self.wanted.as_ref().is_none_or(StillWanted::check)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MeetingBackend {
    Software,
    #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
    Apple,
}

impl MeetingBackend {
    fn selected() -> Self {
        #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
        {
            Self::Apple
        }
        #[cfg(not(all(target_os = "macos", feature = "experimental-native-aec")))]
        {
            Self::Software
        }
    }

    fn uses_fdaf(self, can_leak: bool) -> bool {
        match self {
            Self::Software => can_leak,
            #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
            Self::Apple => false,
        }
    }

    fn requires_microphone(self) -> bool {
        match self {
            Self::Software => false,
            #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
            Self::Apple => true,
        }
    }
}

#[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
fn native_input_uid(
    devices: &[AudioInputDevice],
    explicit: Option<&str>,
    resolved: Option<String>,
) -> Result<String, String> {
    match explicit {
        Some(requested) => {
            if let Some(device) = devices.iter().find(|device| device.uid == requested) {
                return Ok(device.uid.clone());
            }
            let mut named = devices.iter().filter(|device| device.name == requested);
            let device = named.next().ok_or_else(|| {
                format!(
                    "Apple microphone {requested:?} is unavailable; refusing another microphone"
                )
            })?;
            if named.next().is_some() {
                return Err(format!(
                    "Apple microphone name {requested:?} is ambiguous; select its UID"
                ));
            }
            Ok(device.uid.clone())
        }
        None => resolved
            .ok_or_else(|| "Apple meeting capture: no input device resolved by Soufflé".into()),
    }
}

enum CaptureStream {
    Cpal(Stream),
    #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
    Apple(Box<NativeMeeting>),
}

#[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
struct NativeMeeting {
    telemetry: Arc<super::native_voice::Telemetry>,
    log: serde_json::Value,
    callbacks: u64,
    dropped: u64,
}

#[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
impl NativeMeeting {
    fn check(
        &mut self,
        owner: &mut super::native_voice::owner::Owner,
        last_callback: &AtomicU64,
    ) -> Result<(), String> {
        let callbacks = self.telemetry.callbacks.load(Ordering::Relaxed);
        if callbacks != self.callbacks {
            self.callbacks = callbacks;
            last_callback.store(unix_now_ms(), Ordering::Relaxed);
        }
        let dropped = self.telemetry.dropped.load(Ordering::Relaxed);
        if dropped != self.dropped {
            warn!(
                "Apple microphone ring dropped {} samples (total {dropped})",
                dropped - self.dropped
            );
            self.dropped = dropped;
        }
        if self.telemetry.errors.load(Ordering::Relaxed) != 0 {
            return Err("Apple microphone callback reported an invalid buffer or timestamp".into());
        }
        self.log = owner.check(Duration::from_secs(1))?;
        Ok(())
    }
}

/// Per-session state for meeting mode (mic + system audio).
struct MeetingState {
    session_id: u64,
    mixer: MeetingMixer,
    /// None when tap creation failed — the mixer then runs mic-only.
    /// The tap itself lives on its own thread; dropping the handle tears
    /// it down without blocking this thread. Its aggregate references no
    /// physical device, so output-device changes don't require a rebuild.
    #[cfg(target_os = "macos")]
    tap: Option<super::system_tap::TapHandle>,
    /// Whether echo cancellation is currently engaged (speakers audible).
    aec_active: bool,
    backend: MeetingBackend,
    /// Emit mic (Me) and system audio (Them) as two source-tagged streams
    /// instead of one mixed stream.
    diarize: bool,
    ticks: u32,
    /// Last `spawn_tap` attempt (success or fail). Caps retries so a
    /// flapping mic rebuild cannot block this thread for 5s every 2s.
    last_tap_attempt: Instant,
}

impl MeetingState {
    /// Engage/disengage echo cancellation when the HAL output route
    /// changes: built-in speakers versus anything else (headphones,
    /// Bluetooth), and muted versus audible. Far-end silence is not a
    /// route change — the mixer keeps the instance and bypasses output.
    #[cfg(target_os = "macos")]
    fn check_output_route(&mut self) {
        use super::output_route;

        // HAL route only (speakers vs headphones / mute / volume). Tap
        // energy must not destroy the instance — a far-end pause would
        // wipe convergence and come back as raw echo (SOU-063). The mixer
        // keeps AEC fed and chooses cancelled vs raw mic per frame.
        self.apply_output_route(self.tap.is_some() && output_route::output_can_leak_into_mic());
    }

    #[cfg(target_os = "macos")]
    fn apply_output_route(&mut self, can_leak: bool) {
        use super::{aec, mixer};
        let can_leak = self.backend.uses_fdaf(can_leak);
        if can_leak != self.aec_active {
            if can_leak {
                info!("Speakers audible, echo cancellation engaged");
                self.mixer
                    .set_aec(Some(aec::Aec::new_with_default_delay_hint(mixer::MIX_RATE)));
            } else {
                info!("Output muted or off speakers, echo cancellation disengaged");
                self.mixer.set_aec(None);
            }
            self.aec_active = can_leak;
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn check_output_route(&mut self) {}
}

#[cfg(test)]
mod meeting_backend_tests {
    use super::*;

    #[test]
    fn build_opt_in_selects_only_the_meeting_backend() {
        #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
        assert_eq!(MeetingBackend::selected(), MeetingBackend::Apple);
        #[cfg(not(all(target_os = "macos", feature = "experimental-native-aec")))]
        assert_eq!(MeetingBackend::selected(), MeetingBackend::Software);
        assert!(MeetingBackend::Software.uses_fdaf(true));
        assert!(!MeetingBackend::Software.uses_fdaf(false));
        assert!(!MeetingBackend::Software.requires_microphone());
        #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
        assert!(
            MeetingBackend::Apple.requires_microphone(),
            "an Apple startup/rebuild failure must end with a visible session error, even with a working tap"
        );
    }

    #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
    #[test]
    fn disappearing_explicit_webcam_cannot_be_replaced_by_auto_resolution() {
        let internal = AudioInputDevice {
            uid: "internal".into(),
            name: "Internal microphone".into(),
            transport: super::super::device::TransportType::BuiltIn,
            is_default: true,
        };
        let webcam = AudioInputDevice {
            uid: "webcam".into(),
            name: "USB microphone".into(),
            transport: super::super::device::TransportType::Usb,
            is_default: false,
        };
        assert_eq!(
            native_input_uid(
                &[internal.clone(), webcam.clone()],
                Some("webcam"),
                Some("internal".into())
            )
            .unwrap(),
            "webcam"
        );
        // The normal resolver deliberately falls back when the clamshell
        // preference disappears. Apple QA must reject that different input.
        assert!(
            native_input_uid(
                std::slice::from_ref(&internal),
                Some("webcam"),
                Some("internal".into())
            )
            .is_err()
        );
        assert_eq!(
            native_input_uid(
                std::slice::from_ref(&internal),
                None,
                Some("internal".into())
            )
            .unwrap(),
            "internal"
        );
        assert_eq!(
            native_input_uid(&[webcam], Some("USB microphone"), None).unwrap(),
            "webcam"
        );
    }

    #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
    #[test]
    fn apple_route_flips_and_mic_replacement_keep_fdaf_off_and_lanes_separate() {
        let (mut mic, mic_cons) = HeapRb::<f32>::new(960).split();
        let (mut tap, tap_cons) = HeapRb::<f32>::new(960).split();
        let mixer = MeetingMixer::new(mic_cons, 48_000, 1, 1.0, tap_cons, 48_000, 48_000);
        let mut meeting = MeetingState {
            session_id: 1,
            mixer,
            tap: None,
            aec_active: false,
            backend: MeetingBackend::Apple,
            diarize: true,
            ticks: 0,
            last_tap_attempt: Instant::now(),
        };
        for can_leak in [true, false, true] {
            meeting.apply_output_route(can_leak);
            assert!(!meeting.aec_active);
            assert_eq!(mic.push_slice(&[0.25; 480]), 480);
            assert_eq!(tap.push_slice(&[-0.5; 480]), 480);
            let (me, them) = meeting.mixer.tick_split();
            assert_eq!(me, vec![0.25; 480]);
            assert_eq!(them, vec![-0.5; 480]);
        }
        let (mut replacement, consumer) = HeapRb::<f32>::new(960).split();
        meeting.mixer.replace_mic(consumer, 48_000, 1, 1.0);
        meeting.apply_output_route(true);
        replacement.push_slice(&[0.125; 480]);
        tap.push_slice(&[-0.25; 480]);
        let (me, them) = meeting.mixer.tick_split();
        assert!(!meeting.aec_active);
        assert_eq!(me, vec![0.125; 480]);
        assert_eq!(them, vec![-0.25; 480]);
    }
}

#[derive(Debug, Clone)]
pub struct AudioChunk {
    /// Queue admission ownership, released when the actor ingests the chunk.
    pub queue_permit: Option<Arc<AudioQueuePermit>>,
    pub session_id: u64,
    pub samples: Vec<f32>,
    /// When the chunk left the capture callback — used for lag tracking.
    pub captured_at: Instant,
    /// Source of this audio in a diarized meeting (Me = mic, Them = system
    /// audio). `None` for single-stream sessions (dictation, mixed meetings),
    /// in which case the actor routes it to the sole engine.
    pub speaker: Option<crate::engine::Speaker>,
}

/// Messages flowing from the capture thread to the engine actor.
#[derive(Debug, Clone)]
pub enum AudioMessage {
    Chunk(AudioChunk),
    /// One mixer tick: both lanes enter the actor before any frame is drained.
    DiarizedPair {
        session_id: u64,
        captured_at: Instant,
        me: Vec<f32>,
        them: Vec<f32>,
        queue_permit: Option<Arc<AudioQueuePermit>>,
    },
    /// Sent after the cpal stream is dropped and the resampler flushed —
    /// guaranteed to be the last message of a session, so the actor can
    /// drain deterministically instead of sleeping.
    EndOfStream {
        session_id: u64,
    },
    /// Capture for this session failed; the worker remains available for retry.
    SessionFailed {
        session_id: u64,
        reason: String,
    },
}

/// List all available input devices. Logged at info level (device count) so
impl AudioMessage {
    pub(crate) fn session_id(&self) -> u64 {
        match self {
            Self::Chunk(chunk) => chunk.session_id,
            Self::DiarizedPair { session_id, .. }
            | Self::EndOfStream { session_id }
            | Self::SessionFailed { session_id, .. } => *session_id,
        }
    }
}

/// Owns receiver liveness so closing the actor wakes a waiting stop tail.
pub struct AudioReceiver {
    rx: Receiver<AudioMessage>,
    budget: Option<Arc<AudioQueueBudget>>,
}

impl From<Receiver<AudioMessage>> for AudioReceiver {
    fn from(rx: Receiver<AudioMessage>) -> Self {
        Self { rx, budget: None }
    }
}

impl std::ops::Deref for AudioReceiver {
    type Target = Receiver<AudioMessage>;
    fn deref(&self) -> &Self::Target {
        &self.rx
    }
}

impl Drop for AudioReceiver {
    fn drop(&mut self) {
        if let Some(budget) = &self.budget {
            let _guard = budget.wait_lock.lock().unwrap();
            budget.closed.store(true, Ordering::Release);
            budget.released.notify_all();
        }
    }
}

/// List all available input devices. Logged at info level (device count) so
/// enumeration events show up in the Diagnostics live log.
pub fn list_input_devices() -> Vec<AudioInputDevice> {
    let devices = list_input_devices_impl();
    info!("Enumerated {} input device(s)", devices.len());
    devices
}

/// CoreAudio property queries only, no cpal enumeration: cpal's
/// `Host::input_devices()` filters every device through
/// `supported_input_configs()`, which on coreaudio opens an AudioUnit on the
/// device's input side just to check it has one. That's enough to wake a
/// Bluetooth headset's input side and flip it from A2DP to HFP mono — with
/// this list called on every Settings page mount, just opening Settings was
/// enough to do that with no recording active. `device_watch::list_devices`
/// does the same enumeration with only cheap property reads.
#[cfg(target_os = "macos")]
fn list_input_devices_impl() -> Vec<AudioInputDevice> {
    super::device_watch::list_devices()
}

#[cfg(not(target_os = "macos"))]
fn list_input_devices_impl() -> Vec<AudioInputDevice> {
    use crate::audio::device::TransportType;

    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();

    let devices = match host.input_devices() {
        Ok(d) => d,
        Err(e) => {
            warn!("Failed to list input devices: {e}");
            return vec![];
        }
    };

    devices
        .filter_map(|d| {
            let name = d.name().ok()?;
            Some(AudioInputDevice {
                uid: name.clone(),
                name,
                transport: TransportType::Unknown,
                is_default: name == default_name,
            })
        })
        .collect()
}

/// CoreAudio UID of a cpal device (`kAudioDevicePropertyDeviceUID`). Cheap
/// property read — unlike `name()` / `description()`, this does not open
/// an AudioUnit.
fn cpal_device_uid(device: &Device) -> Option<String> {
    device.id().ok().map(|id| id.1)
}

/// Locate a cpal device by UID without probing supported configs.
pub(super) fn find_cpal_device_by_uid(host: &cpal::Host, uid: &str) -> Option<Device> {
    host.devices()
        .ok()?
        .find(|device| cpal_device_uid(device).as_deref() == Some(uid))
}

fn current_mic_object_id(uid: &str) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        super::device_watch::object_id_for_uid(uid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = uid;
        None
    }
}

fn mic_device_is_alive(id: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        super::device_watch::device_is_alive(id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = id;
        true
    }
}

/// Manages audio capture from a selected input device.
/// Sends resampled 24kHz mono f32 chunks over a crossbeam channel.
///
/// Lives on a dedicated thread so CoreAudio IO and Stream lifecycle stay
/// off the UI / async runtime. (cpal 0.17's macOS Stream is Send; isolation
/// is still the right ownership model.)
pub struct AudioCapture {
    stream: Option<CaptureStream>,
    /// Retained across sessions so a stuck native start/check/Drop prevents
    /// another owner from being stacked. Contains no thread-confined object.
    #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
    native_owner: super::native_voice::owner::Owner,
    audio_sender: Sender<AudioMessage>,
    audio_budget: Arc<AudioQueueBudget>,
    /// Preferred microphone UID while the lid is closed with an external display
    /// attached (clamshell mode); `None` disables the override entirely, so
    /// `find_device` never pays for the `is_clamshell()` probe.
    clamshell_device: Option<String>,
    /// Ordered input preferences and remembered devices.
    input_priority: InputPriority,
    active_session_id: Arc<AtomicU64>,
    audio_rms: Arc<AtomicU32>,
    /// Shared with the cpal callback so stop() can flush the resampler tail
    /// after the stream is dropped (no callback runs by then, so the lock
    /// is uncontended).
    resampler: Option<Arc<Mutex<Resampler>>>,
    /// Counts chunks dropped because the audio channel was full.
    dropped_counter: Arc<AtomicU64>,
    /// Active meeting-mode session (mic + system audio mixed on this thread).
    meeting: Option<MeetingState>,
    /// System-audio tallies of the mixers this session has already retired,
    /// so a mid-session mixer rebuild adds to the session total instead of
    /// restarting it (SOU-119). Only ever touched on the capture thread.
    retired_tap_samples: u64,
    retired_tap_signal: u64,
    /// Encodes meeting audio to disk when the retention setting is not off.
    /// Lives outside `MeetingState` (not torn down/rebuilt with it) because
    /// a mic rebuild mid-session must keep recording to the same file —
    /// only a genuinely new `session_id` (or no `record_path`) replaces it.
    recorder: Option<MeetingRecorder>,
    diagnostic: super::diagnostic::DiagnosticSession,
    diagnostic_mic_generation: u64,
    recording_lease: Option<crate::meeting_access::MeetingLease>,
    /// Parameters of the running session, kept for mid-session rebuilds.
    active_params: Option<StartParams>,
    /// Name of the input device the current stream was built on.
    mic_device_name: Option<String>,
    /// UID resolved when the current stream was built (for route hot-swap).
    mic_device_uid: Option<String>,
    /// CoreAudio object ID of that UID at open. USB replug keeps the UID
    /// and issues a new ID; comparing them is how we detect a dock reboot.
    mic_device_object_id: Option<u32>,
    /// Last cpal input-callback time (unix ms). 0 = never.
    last_mic_callback_ms: Arc<AtomicU64>,
    /// Resolved target UID of the last route-change rebuild. When the opened
    /// device cannot converge on that target (duplicate device names, or a
    /// resolved device cpal cannot open), this stops the periodic health
    /// check from tearing the stream down every interval; explicit route
    /// events (`refresh_input_route`) clear it so a real change retries.
    route_attempt_uid: Option<String>,
    /// Which device last ran past `MIC_OPEN_TIMEOUT`, and when. Parks the
    /// next open *of that device* for `MIC_OPEN_RETRY_INTERVAL`; cleared on
    /// a successful open and at session start. Keyed by device on purpose:
    /// picking another input is never delayed by it, and a route event that
    /// resolves back to the same wedged device does not hand it a fresh
    /// bound to burn (the app's own tap churn emits those events).
    mic_open_timed_out: Option<(String, Instant)>,
    /// Opens still inside CoreAudio after the caller stopped waiting, and
    /// what a meeting needs to put the late stream to work.
    mic_open: MicOpenSlot<Stream, MicAdoption>,
    /// The stall the current `start` hit, if any. Tells a device that is not
    /// answering from one that refused outright, for the device this start
    /// targeted only: a stuck open on another device says nothing about it.
    start_stall: Option<MicStallKind>,
    /// Set by the cpal error callback when the stream dies (e.g. its device
    /// disappeared); the next mic health check rebuilds the capture leg.
    stream_failed: Arc<std::sync::atomic::AtomicBool>,
    last_mic_check: Instant,
    /// Throttles pushed AudioLevel events while a session is active.
    level_throttle: AudioLevelThrottle,
    /// Consecutive failed capture rebuilds since the last success (reset to
    /// 0 on success). Drives the mic-loss ladder in `check_mic_health`.
    mic_rebuild_failures: u32,
    /// Whether the current mic-loss episode already surfaced its one-time
    /// warning (meeting mode only); re-armed on the next successful rebuild.
    mic_loss_warned: bool,
    /// When the last rebuild failure was counted toward `mic_rebuild_failures`.
    /// Bursts of CoreAudio DeviceList / DefaultInput notifications must not
    /// increment the counter faster than `MIC_CHECK_INTERVAL`.
    last_counted_failure: Option<Instant>,
    /// Shared with the engine actor. Holds the panic that ends this thread,
    /// for the log line of the actor's AudioGone handler.
    audio_gone_reason: Arc<Mutex<Option<String>>>,
    /// Test-only: answers a start in place of the hardware.
    #[cfg(test)]
    scripted_start: Option<ScriptedStart>,
}

#[cfg(test)]
type ScriptedStart = Box<dyn FnMut(&mut AudioCapture, u64) -> Result<(), String>>;

impl AudioCapture {
    /// Spawn the audio thread. Returns channels for commanding it and receiving audio.
    /// `dropped_counter` is incremented for every chunk lost to a full channel;
    /// the engine actor resets and reads it for health reporting.
    /// `audio_gone_reason` is shared with the engine actor: a panic that ends
    /// this thread leaves its diagnostic there.
    pub fn spawn(
        audio_rms: Arc<AtomicU32>,
        dropped_counter: Arc<AtomicU64>,
        audio_gone_reason: Arc<Mutex<Option<String>>>,
    ) -> Result<(Sender<AudioCommand>, AudioReceiver), String> {
        Self::spawn_with(audio_rms, dropped_counter, audio_gone_reason, |_| {})
    }

    /// `prepare` runs on the audio thread, before its first command.
    fn spawn_with(
        audio_rms: Arc<AtomicU32>,
        dropped_counter: Arc<AtomicU64>,
        audio_gone_reason: Arc<Mutex<Option<String>>>,
        prepare: impl FnOnce(&mut Self) + Send + 'static,
    ) -> Result<(Sender<AudioCommand>, AudioReceiver), String> {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        // Bounded channel: many small chunks per second from cpal; inference (Kyutai/Metal)
        // can lag real-time. If this fills, try_send drops audio while RMS/waveform still
        // updates — use a generous bound so the inference thread can catch up.
        let (audio_tx, audio_rx) =
            crossbeam_channel::bounded::<AudioMessage>(AUDIO_QUEUE_CAPACITY + CONTROL_MESSAGE_ROOM);

        let audio_budget = AudioQueueBudget::new(AUDIO_QUEUE_CAPACITY);
        let audio_receiver = AudioReceiver {
            rx: audio_rx,
            budget: Some(Arc::clone(&audio_budget)),
        };
        std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || {
                crate::thread_qos::set_current_thread_qos(crate::thread_qos::ThreadQos::UserInteractive);
                let mut capture = AudioCapture {
                    stream: None,
                    #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
                    native_owner: super::native_voice::owner::Owner::default(),
                    audio_sender: audio_tx,
                    audio_budget,
                    clamshell_device: None,
                    input_priority: InputPriority::default(),
                    active_session_id: Arc::new(AtomicU64::new(0)),
                    audio_rms,
                    resampler: None,
                    dropped_counter,
                    meeting: None,
                    retired_tap_samples: 0,
                    retired_tap_signal: 0,
                    recorder: None,
                    diagnostic: super::diagnostic::DiagnosticSession::default(),
                    diagnostic_mic_generation: 0,
                    recording_lease: None,
                    active_params: None,
                    mic_device_name: None,
                    mic_device_uid: None,
                    mic_device_object_id: None,
                    last_mic_callback_ms: Arc::new(AtomicU64::new(0)),
                    route_attempt_uid: None,
                    mic_open_timed_out: None,
                    mic_open: MicOpenSlot::new(),
                    start_stall: None,
                    stream_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    last_mic_check: Instant::now(),
                    level_throttle: AudioLevelThrottle::new(),
                    mic_rebuild_failures: 0,
                    mic_loss_warned: false,
                    last_counted_failure: None,
                    audio_gone_reason,
                    #[cfg(test)]
                    scripted_start: None,
                };
                prepare(&mut capture);

                // Block on commands while idle; during sessions, wake
                // periodically to run the meeting mixer and mic health checks.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                loop {
                    let timeout = if capture.meeting.is_some() {
                        Some(MEETING_TICK)
                    } else if capture.active_params.is_some() {
                        Some(DICTATION_TICK)
                    } else {
                        None
                    };
                    let cmd = if let Some(timeout) = timeout {
                        match cmd_rx.recv_timeout(timeout) {
                            Ok(cmd) => cmd,
                            Err(RecvTimeoutError::Timeout) => {
                                // The mixer/resampler/AEC run here on raw audio.
                                // A panic in any of them must not abort the whole
                                // app: catch it, end the session, and let the
                                // engine actor recover via its AudioGone path
                                // (the meeting is already incrementally saved).
                                let ticked =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        capture.meeting_tick()
                                    }));
                                if let Err(payload) = ticked {
                                    tracing::error!(
                                        "Audio mixer panicked; ending session to keep the app alive"
                                    );
                                    if let Ok(mut reason) = capture.audio_gone_reason.lock() {
                                        *reason = Some(capture_panic_message(payload.as_ref()));
                                    }
                                    capture.abort_after_panic();
                                    break;
                                }
                                if capture.last_mic_check.elapsed() >= MIC_CHECK_INTERVAL {
                                    capture.last_mic_check = Instant::now();
                                    capture.check_mic_health(MicCheckTrigger::Tick);
                                }
                                capture.emit_throttled_audio_level();
                                continue;
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match cmd_rx.recv() {
                            Ok(cmd) => cmd,
                            Err(_) => break,
                        }
                    };

                    match cmd {
                        AudioCommand::Start {
                            session_id,
                            target_sample_rate,
                            mic_gain,
                            capture_system_audio,
                            diarize,
                            record_path,
                            meeting_audio_diagnostic,
                            meeting_lease,
                            wanted,
                            #[cfg(target_os = "macos")]
                            tap,
                            #[cfg(target_os = "macos")]
                            tap_cons,
                        } => {
                            capture.recording_lease = meeting_lease;
                            if let Err(e) = capture.start(
                                session_id,
                                target_sample_rate,
                                mic_gain,
                                capture_system_audio,
                                diarize,
                                record_path,
                                meeting_audio_diagnostic,
                                wanted,
                                #[cfg(target_os = "macos")]
                                tap,
                                #[cfg(target_os = "macos")]
                                tap_cons,
                            ) {
                                warn!("Failed to start audio capture: {e}");
                                capture.report_start_failure(capture_system_audio, &e);
                                if capture_system_audio && MeetingBackend::selected().requires_microphone() {
                                    capture.fail_session(session_id, e);
                                    continue;
                                }
                                // Dictation has no second source. With the
                                // device not answering there is nothing to
                                // wait for, and the rebuild ladder would
                                // spend ten more silent seconds before
                                // ending on "the recording so far was
                                // saved" — which is false: nothing was
                                // recorded, and the reason was never shown.
                                if !capture_system_audio && capture.mic_open_stalled() {
                                    capture.fail_session(session_id, e);
                                }
                            }
                        }
                        AudioCommand::Stop => {
                            capture.stop();
                        }
                        AudioCommand::ConfirmStart { session_id } => {
                            capture.diagnostic.confirm_start(session_id);
                        }
                        AudioCommand::Discard { session_id, done } => {
                            capture.discard(session_id);
                            let _ = done.send(());
                        }
                        AudioCommand::SetClamshellDevice(uid) => {
                            if let Some(ref uid) = uid {
                                info!("Clamshell-mode microphone preference UID: {uid}");
                            } else {
                                info!("Clamshell-mode microphone preference cleared");
                            }
                            capture.clamshell_device = uid;
                            capture.refresh_input_route();
                        }
                        AudioCommand::SetInputPolicy { priority } => {
                            capture.input_priority = priority;
                            capture.refresh_input_route();
                        }
                        AudioCommand::RefreshInputRoute => capture.refresh_input_route(),
                    }
                }

                }));
                if let Err(payload) = outcome {
                    // Preserve the originating failure before dropping the last
                    // sender; the actor then publishes it as an audio failure.
                    if let Ok(mut reason) = capture.audio_gone_reason.lock() {
                        *reason = Some(capture_panic_message(payload.as_ref()));
                    }
                    capture.abort_after_panic();
                }
                info!("Audio thread exiting");
            })
            .map_err(|e| format!("Failed to spawn audio thread: {e}"))?;

        Ok((cmd_tx, audio_receiver))
    }

    /// Which device UID `find_device` should target, given the clamshell
    /// preference and priority list.
    fn resolved_input_uid(&self, connected: &[AudioInputDevice]) -> Option<String> {
        let clamshell_active = self.clamshell_device.is_some() && crate::power::is_clamshell();

        resolve_input(
            connected,
            ResolveInputParams {
                clamshell_pref: self.clamshell_device.as_deref(),
                clamshell_active,
                priority: &self.input_priority,
            },
        )
    }

    /// Open the cpal device for the resolved input route. `known_devices` is
    /// the CoreAudio snapshot the caller already holds, so resolution and
    /// UID mapping work from one consistent device list.
    fn find_device(&self, known_devices: &[AudioInputDevice]) -> Result<Device, String> {
        let host = cpal::default_host();

        if let Some(uid) = self.resolved_input_uid(known_devices) {
            // Unfiltered `devices()` + `Device::id()` (`kAudioDevicePropertyDeviceUID`).
            // Do not use `input_devices()`, `name()`, or `description()`: in
            // cpal 0.17 those open an AudioUnit per device (input *and*
            // output for `description`) just to inspect it, which can flip a
            // Bluetooth headset into HFP mono. This runs on every session
            // start and every mic rebuild.
            if let Some(device) = find_cpal_device_by_uid(&host, &uid) {
                return Ok(device);
            }

            warn!("Input device '{uid}' not found, falling back to default");
        }

        host.default_input_device()
            .ok_or_else(|| "No input device available".to_string())
    }

    /// Build and start the microphone stream under `MIC_OPEN_TIMEOUT`.
    ///
    /// Two attempts are refused outright rather than spending the bound: a
    /// device that just ran past it (parked for `MIC_OPEN_RETRY_INTERVAL`),
    /// and one whose previous open has not come back from CoreAudio yet.
    /// Either would cost this thread — and the meeting mixer it drives —
    /// the whole bound for an answer already known. Both are keyed by
    /// device: an open stuck on another input never blocks this one.
    fn open_mic_stream<F>(&mut self, device_name: &str, build: F) -> Result<Stream, MicOpenError>
    where
        F: FnOnce(&AtomicBool) -> Result<Stream, String> + Send + 'static,
    {
        let opened = self.open_mic_stream_unreported(device_name, build);
        match &opened {
            Ok(_) => self.clear_mic_stall(),
            Err(error) => {
                if let Some(kind) = mic_stall_kind(error) {
                    self.note_mic_stall(kind, device_name);
                }
            }
        }
        opened
    }

    fn open_mic_stream_unreported<F>(
        &mut self,
        device_name: &str,
        build: F,
    ) -> Result<Stream, MicOpenError>
    where
        F: FnOnce(&AtomicBool) -> Result<Stream, String> + Send + 'static,
    {
        // Not `reap_pending_mic_open`: this runs mid-start, where a late
        // stream must be released, never adopted into the session being
        // rebuilt.
        self.mic_open.orphans.retain(|p| p.open.is_running());
        if mic_open_is_busy(
            self.mic_open.pending.as_ref(),
            &self.mic_open.orphans,
            device_name,
        ) {
            return Err(MicOpenError::Busy);
        }
        // An open of another device still out: nothing will be adopted from
        // it any more, but it stays on record so its own device stays Busy.
        self.orphan_pending_mic_open("an open of another device is starting");
        if mic_open_is_parked(self.mic_open_timed_out.as_ref(), device_name) {
            return Err(MicOpenError::Parked);
        }

        let (pending, opened) = open_with_timeout(MIC_OPEN_TIMEOUT, build, |stream| {
            // Same release as `release_capture_stream`: pause, then drop,
            // or a Bluetooth headset stays in HFP/mono.
            if let Err(e) = stream.pause() {
                debug!("Pause of an abandoned mic stream: {e}");
            }
        });
        // Kept, not abandoned: the caller decides. A meeting waits for it on
        // its own clock (`poll_pending_mic_open`); everything else abandons
        // it right away.
        self.mic_open.pending = pending.map(|open| PendingMicOpen {
            device_name: device_name.to_string(),
            open,
        });

        match &opened {
            Ok(_) => self.mic_open_timed_out = None,
            Err(MicOpenError::TimedOut(elapsed)) => {
                log_mic_open_timeout(device_name, *elapsed);
                self.mic_open_timed_out = Some((device_name.to_string(), Instant::now()));
            }
            Err(MicOpenError::Failed(_) | MicOpenError::Parked | MicOpenError::Busy) => {}
        }
        opened
    }

    /// Record a stall of this start's target, and tell the UI (SOU-126 AC5).
    fn note_mic_stall(&mut self, kind: MicStallKind, device_name: &str) {
        self.start_stall = Some(kind);
        store_mic_stall_notice(Some(MicStallNotice {
            kind,
            device_name: device_name.to_string(),
        }));
        crate::native::bridge::dispatch(crate::native::bridge::NativeAction::MicStallChanged);
    }

    /// A microphone opened: whatever the UI was told about a stuck one no
    /// longer describes the session.
    fn clear_mic_stall(&mut self) {
        self.start_stall = None;
        store_mic_stall_notice(None);
        crate::native::bridge::dispatch(crate::native::bridge::NativeAction::MicStallChanged);
    }

    /// Name of the input `find_device` resolved to: the catalogue name for
    /// its UID, else the UID itself. The same key the park and the Busy
    /// guard use.
    fn resolved_device_identity(
        device: &Device,
        known_devices: &[AudioInputDevice],
    ) -> (Option<String>, String) {
        // `id()` is a UID property read; `name()`/`description()` would open
        // AudioUnits.
        let uid = cpal_device_uid(device);
        let name = uid
            .as_deref()
            .and_then(|uid| {
                known_devices
                    .iter()
                    .find(|d| d.uid == uid)
                    .map(|d| d.name.clone())
            })
            .or_else(|| uid.clone())
            .unwrap_or_else(|| "Unknown".into());
        (uid, name)
    }

    /// Whether this start targets a device whose previous open is still
    /// inside CoreAudio. Resolves the target only when an open is out at
    /// all, so the common path does not enumerate twice. A target that
    /// cannot be resolved here is left to the normal path to report.
    fn start_target_is_busy(&self) -> Option<String> {
        if self.mic_open.pending.is_none() && self.mic_open.orphans.is_empty() {
            return None;
        }
        let known_devices = list_input_devices_impl();
        let device = self.find_device(&known_devices).ok()?;
        let (_, device_name) = Self::resolved_device_identity(&device, &known_devices);
        mic_open_is_busy(
            self.mic_open.pending.as_ref(),
            &self.mic_open.orphans,
            &device_name,
        )
        .then_some(device_name)
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        &mut self,
        session_id: u64,
        target_sample_rate: u32,
        mic_gain: f32,
        capture_system_audio: bool,
        diarize: bool,
        record_path: Option<PathBuf>,
        meeting_audio_diagnostic: bool,
        wanted: Option<StillWanted>,
        #[cfg(target_os = "macos")] tap: Option<crate::audio::system_tap::TapHandle>,
        #[cfg(target_os = "macos")] tap_cons: Option<ringbuf::HeapCons<f32>>,
    ) -> Result<(), String> {
        let params = StartParams {
            session_id,
            target_sample_rate,
            mic_gain,
            capture_system_audio,
            diarize,
            record_path: record_path.clone(),
            meeting_audio_diagnostic,
            wanted,
        };
        // The session stays open, without a microphone: the stop on its way
        // still ends it.
        if !params.is_wanted() {
            self.active_session_id.store(0, Ordering::Release);
            self.release_capture_stream();
            self.active_params = Some(params);
            return Ok(());
        }
        let is_new_session = self
            .active_params
            .as_ref()
            .is_none_or(|p| p.session_id != session_id);
        if is_new_session {
            self.clear_mic_loss_ladder();
            // A new session is a fresh user intent: give a device parked by
            // a previous session's timeout one more chance, and give up on
            // an open left out by the session before it — its stream belongs
            // to nobody now.
            self.mic_open_timed_out = None;
            self.abandon_pending_mic_open();
        }
        self.start_stall = None;
        // Refused here rather than in `open_mic_stream`: everything between
        // this point and the open touches the device that is not answering
        // — `preferred_config` instantiates and disposes an AUHAL twice —
        // and the meeting path reopens the capture gate before it, which a
        // stream still out on the previous open must not slip through. The
        // refusal is keyed by device (SOU-126), so the target is resolved
        // first; only when an open is out, since resolving means enumerating.
        self.reap_pending_mic_open();
        if let Some(device_name) = self.start_target_is_busy() {
            self.note_mic_stall(MicStallKind::Busy, &device_name);
            return Err(MicOpenError::Busy.to_string());
        }
        // Ensure any previous callback stops emitting immediately. The
        // recorder is NOT torn down here; see `sync_recorder`, so a
        // mid-session mic rebuild (same session_id) keeps recording to the
        // same file. The meeting tap/mixer stay too: dropping them here
        // made a failed mic reopen also lose system audio.
        self.active_session_id.store(0, Ordering::Release);
        self.release_capture_stream();
        if !should_reuse_meeting(
            self.meeting.as_ref().map(|m| m.session_id),
            session_id,
            capture_system_audio,
            self.tap_owned_for_reuse(),
            self.tap_retry_ready(),
        ) {
            self.retire_meeting_counts(session_id);
            self.meeting.take();
        }
        if is_new_session {
            self.retired_tap_samples = 0;
            self.retired_tap_signal = 0;
        }
        self.sync_recorder(
            session_id,
            record_path.as_deref(),
            target_sample_rate,
            diarize,
        );
        self.diagnostic.sync_guarded(
            session_id,
            record_path.as_deref(),
            meeting_audio_diagnostic,
            self.recording_lease.clone(),
        );

        // Stored before any fallible step so a failed (re)build is retried
        // by the next mic health check instead of killing the session.
        self.active_params = Some(params);
        self.stream_failed
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.mic_device_name = None;
        self.mic_device_uid = None;
        self.mic_device_object_id = None;
        self.last_mic_callback_ms
            .store(unix_now_ms(), Ordering::Relaxed);

        #[cfg(test)]
        if let Some(mut script) = self.scripted_start.take() {
            let started = script(self, session_id);
            self.scripted_start = Some(script);
            return started;
        }

        let known_devices = list_input_devices_impl();
        if capture_system_audio {
            match MeetingBackend::selected() {
                MeetingBackend::Software => {}
                #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
                MeetingBackend::Apple => {
                    let explicit = self
                        .clamshell_device
                        .as_deref()
                        .filter(|_| crate::power::is_clamshell());
                    let uid = native_input_uid(
                        &known_devices,
                        explicit,
                        self.resolved_input_uid(&known_devices),
                    )?;
                    return self.start_native_meeting(
                        &uid,
                        session_id,
                        target_sample_rate,
                        mic_gain,
                        diarize,
                        tap,
                        tap_cons,
                    );
                }
            }
        }
        let device = self.find_device(&known_devices)?;

        // Track the UID cpal actually opened, not just what resolve_input
        // picked: find_device may fall back to the OS default.
        let (opened_uid, device_name) = Self::resolved_device_identity(&device, &known_devices);
        self.mic_device_uid = opened_uid.clone();
        self.mic_device_object_id = opened_uid.as_deref().and_then(current_mic_object_id);
        info!("Using input device: {device_name}");
        self.mic_device_name = Some(device_name.clone());

        let config = Self::preferred_config(&device)?;
        let sample_rate = config.sample_rate;
        let channels = config.channels;

        info!("Audio config: {sample_rate}Hz, {channels}ch");

        if capture_system_audio {
            return self.start_meeting(
                &device,
                &config,
                session_id,
                target_sample_rate,
                mic_gain,
                diarize,
                #[cfg(target_os = "macos")]
                tap,
                #[cfg(target_os = "macos")]
                tap_cons,
            );
        }

        // Dictation: never keep a leftover meeting tap from a prior session.
        self.meeting.take();

        // The stream that fed the outgoing resampler is already released, so
        // its buffered chunk can be emitted without racing samples that came
        // after it. Only for a rebuild of the running session: a new one must
        // not inherit the previous session's audio.
        if !is_new_session {
            self.emit_resampler_tail(session_id);
        }

        let resampler = Arc::new(Mutex::new(Resampler::new(
            sample_rate,
            channels,
            target_sample_rate,
            mic_gain,
        )));
        self.resampler = Some(Arc::clone(&resampler));
        let sender = self.audio_sender.clone();
        let audio_budget = Arc::clone(&self.audio_budget);
        let recorder_feed = self.recorder.as_ref().and_then(|r| r.push_handle());
        let diagnostic_feed = self.diagnostic.push_handle();
        self.diagnostic_mic_generation = self.diagnostic_mic_generation.wrapping_add(1);
        let diagnostic_generation = self.diagnostic_mic_generation;
        let active_session_id = Arc::clone(&self.active_session_id);
        let rms_ref = Arc::clone(&self.audio_rms);
        let dropped_counter = Arc::clone(&self.dropped_counter);

        let stream_failed = Arc::clone(&self.stream_failed);
        let last_mic_callback_ms = Arc::clone(&self.last_mic_callback_ms);
        let err_fn = move |err: cpal::StreamError| {
            error!("Audio stream error: {err}");
            stream_failed.store(true, std::sync::atomic::Ordering::Relaxed);
        };
        // Second handle so a panic inside the realtime callback (e.g. the
        // resampler) can flag the stream for rebuild instead of unwinding
        // across the CoreAudio C boundary (which would be UB).
        let stream_failed_cb = Arc::clone(&self.stream_failed);

        // Reset the first-chunk logging flag for each new recording session
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        LOGGED.store(false, std::sync::atomic::Ordering::Relaxed);

        // Stored before the open, not between the build and `play()`: a
        // stream that has not been played delivers no callback, so the gate
        // is just as closed, and both calls now run on another thread.
        self.active_session_id.store(session_id, Ordering::Release);

        let build = move |abandoned: &AtomicBool| {
            let stream = device
                .build_input_stream(
                    &config,
                    move |data: &[f32], _: &cpal::InputCallbackInfo| {
                        if active_session_id.load(Ordering::Acquire) != session_id {
                            return;
                        }
                        last_mic_callback_ms.store(unix_now_ms(), Ordering::Relaxed);

                        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if let Some(feed) = &diagnostic_feed {
                                feed.push_microphone(
                                    data,
                                    channels,
                                    sample_rate,
                                    mic_gain,
                                    diagnostic_generation,
                                );
                            }
                            let resampled = match resampler.lock() {
                                Ok(mut r) => r.process(data),
                                Err(_) => return,
                            };
                            if !resampled.is_empty() {
                                // Compute RMS for waveform visualization
                                let sum_sq: f32 = resampled.iter().map(|s| s * s).sum();
                                let rms = (sum_sq / resampled.len() as f32).sqrt();
                                // Clamp to 0.0-1.0 (typical speech RMS is 0.01-0.15)
                                let normalized = (rms * 8.0).min(1.0);
                                rms_ref.store(normalized.to_bits(), Ordering::Relaxed);

                                // Log first chunk to confirm audio is flowing
                                if crate::debug::transcription_debug_enabled()
                                    && !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed)
                                {
                                    let max_amp =
                                        resampled.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                                    debug!(
                                        "First audio chunk: {} samples, max_amp={max_amp:.4}",
                                        resampled.len(),
                                    );
                                }
                                if let Some(feed) = &recorder_feed {
                                    feed.push(&resampled);
                                }
                                offer_chunk(
                                    &sender,
                                    AudioChunk {
                                        queue_permit: None,
                                        session_id,
                                        samples: resampled,
                                        captured_at: Instant::now(),
                                        speaker: None,
                                    },
                                    &dropped_counter,
                                    &audio_budget,
                                );
                            }
                        }));
                        if caught.is_err() {
                            stream_failed_cb.store(true, Ordering::Relaxed);
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("Failed to build input stream: {e}"))?;
            // The caller has given up: starting IO now would run the
            // device for a stream nobody will receive, and on a wedged
            // device `play()` is exactly where the minutes go.
            if abandoned.load(Ordering::Relaxed) {
                return Err("Mic open abandoned before starting the device".into());
            }
            stream
                .play()
                .map_err(|e| format!("Failed to start stream: {e}"))?;
            Ok(stream)
        };

        let stream = match self.open_mic_stream(&device_name, build) {
            Ok(stream) => stream,
            Err(e) => {
                // No stream to gate, and the open may still return one
                // minutes from now: close the gate so nothing it captures
                // reaches this session. Dictation has no mixer to hand a
                // late stream to, so the open is given up rather than kept.
                self.active_session_id.store(0, Ordering::Release);
                self.abandon_pending_mic_open();
                return Err(e.to_string());
            }
        };
        self.stream = Some(CaptureStream::Cpal(stream));

        info!("Audio capture started on '{device_name}'");
        Ok(())
    }

    /// Reconcile `self.recorder` with what this `start()` call wants:
    /// - Same `session_id` as the existing recorder: keep it — this is a
    ///   mid-session capture rebuild (mic loss, device change), not a new
    ///   recording session, so it must keep writing to the same file.
    /// - Different session (or none yet) and a path was given: finalize any
    ///   stale recorder and start a new one.
    /// - No path (dictation, or retention off): finalize any stale recorder.
    ///
    /// A diarized meeting records stereo (L = me, R = them, see
    /// `push_recording_diarized`); everything else records mono. `diarize`
    /// comes from the session's start parameters and a rebuild replays the
    /// same parameters, so the layout is fixed for the recorder's lifetime,
    /// and a same-session rebuild never needs to (and cannot) switch it.
    ///
    /// A failure to start the recorder is logged and otherwise ignored —
    /// recording is a best-effort opt-in feature, never a reason to fail the
    /// audio session itself.
    fn sync_recorder(
        &mut self,
        session_id: u64,
        record_path: Option<&std::path::Path>,
        sample_rate: u32,
        diarize: bool,
    ) {
        let same_session = self
            .recorder
            .as_ref()
            .is_some_and(|r| r.session_id() == session_id);
        match record_path {
            Some(_) if same_session => {}
            Some(path) => {
                self.finish_primary_recording();
                let channels = if diarize {
                    opus::Channels::Stereo
                } else {
                    opus::Channels::Mono
                };
                match MeetingRecorder::start_guarded(
                    path.to_path_buf(),
                    sample_rate,
                    session_id,
                    channels,
                    self.recording_lease.clone(),
                ) {
                    Ok(recorder) => self.recorder = Some(recorder),
                    Err(e) => warn!("Failed to start meeting audio recorder: {e}"),
                }
            }
            None => self.finish_primary_recording(),
        }
    }

    /// Finalize and drop the active recorder, if any, logging how many
    /// chunks the realtime audio thread had to drop because the writer
    /// thread couldn't keep up.
    fn finish_recording(&mut self) {
        self.diagnostic.finish();
        self.finish_primary_recording();
    }

    fn finish_primary_recording(&mut self) {
        if let Some(recorder) = self.recorder.take() {
            let dropped = recorder.dropped_chunks();
            if dropped > 0 {
                warn!("Meeting recorder dropped {dropped} audio chunks this session");
            }
            if recorder.samples_received() == 0 {
                warn!(
                    "Meeting recorder wrote no audio samples this session \
                     (header-only ogg; the player will hide it)"
                );
            }
            // Drop joins the writer thread, flushing the encoder and closing
            // the file — not on the realtime path, only at session end.
        }
    }

    /// Feed one mono meeting-audio chunk to the active recorder, if any.
    fn push_recording_mono(&self, samples: &[f32]) {
        if let Some(recorder) = &self.recorder {
            recorder.push(samples);
        }
    }

    /// Feed one diarized meeting-audio tick to the active recorder, if any,
    /// as L/R interleaved stereo: left = `me` (mic, post-AEC, what the
    /// engine hears), right = `them` (system audio). The lanes stay
    /// separable on disk; the L+R mix the user hears happens at playback
    /// (`recorder::decode_ogg_opus`). The shorter lane is zero-padded so
    /// the two never drift against each other.
    fn push_recording_diarized(&self, me: &[f32], them: &[f32]) {
        let Some(recorder) = &self.recorder else {
            return;
        };
        if me.is_empty() && them.is_empty() {
            return;
        }
        recorder.push(&interleave_stereo(me, them));
    }

    #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
    #[allow(clippy::too_many_arguments)]
    fn start_native_meeting(
        &mut self,
        uid: &str,
        session_id: u64,
        target_sample_rate: u32,
        mic_gain: f32,
        diarize: bool,
        tap: Option<super::system_tap::TapHandle>,
        tap_cons: Option<ringbuf::HeapCons<f32>>,
    ) -> Result<(), String> {
        use super::native_voice::{Sink, Telemetry};
        let (producer, consumer) = HeapRb::<f32>::new(192_000 * 2).split();
        let telemetry = Arc::new(Telemetry::default());
        let started = self.native_owner.start(
            uid.to_owned(),
            Sink::Mono(producer),
            Arc::clone(&telemetry),
            MIC_OPEN_TIMEOUT,
        )?;
        self.mic_device_uid = Some(started.selection.input.uid.clone());
        self.mic_device_name = Some(started.selection.input.name.clone());
        self.mic_device_object_id = Some(started.selection.input.id);
        let rate = started.rate;
        self.active_session_id.store(session_id, Ordering::Release);
        telemetry.accepting.store(true, Ordering::Release);
        self.stream = Some(CaptureStream::Apple(Box::new(NativeMeeting {
            telemetry,
            log: started.log,
            callbacks: 0,
            dropped: 0,
        })));
        self.install_meeting_mic(
            consumer,
            rate,
            1,
            session_id,
            target_sample_rate,
            mic_gain,
            diarize,
            MeetingBackend::Apple,
            tap,
            tap_cons,
        );
        info!(
            "Meeting backend=Apple VoiceProcessingIO, FDAF=disabled, microphone_rate={rate}, channels=1"
        );
        Ok(())
    }

    /// Meeting mode: the cpal callback only pushes raw samples into a ring
    /// buffer; a system-audio tap fills a second ring; `meeting_tick()` on
    /// this thread resamples, mixes, and forwards to the engine.
    #[allow(clippy::too_many_arguments)]
    fn start_meeting(
        &mut self,
        device: &Device,
        config: &StreamConfig,
        session_id: u64,
        target_sample_rate: u32,
        mic_gain: f32,
        diarize: bool,
        #[cfg(target_os = "macos")] pre_spawned_tap: Option<crate::audio::system_tap::TapHandle>,
        #[cfg(target_os = "macos")] pre_spawned_tap_cons: Option<ringbuf::HeapCons<f32>>,
    ) -> Result<(), String> {
        let sample_rate = config.sample_rate;
        let channels = config.channels;

        // ~2s of headroom per ring; the 20ms tick drains far faster.
        let mic_capacity = (sample_rate as usize * channels as usize) * 2;
        let (mut mic_prod, mic_cons) = HeapRb::<f32>::new(mic_capacity).split();

        // Mic stream first: it's the session's pacing clock and must never
        // be held hostage by tap startup (see system_tap.rs module docs).
        let active_session_id = Arc::clone(&self.active_session_id);
        let stream_failed = Arc::clone(&self.stream_failed);
        let last_mic_callback_ms = Arc::clone(&self.last_mic_callback_ms);
        let err_fn = move |err: cpal::StreamError| {
            error!("Audio stream error: {err}");
            stream_failed.store(true, std::sync::atomic::Ordering::Relaxed);
        };
        // Accept mic samples into the ring buffer from here on, even though
        // `spawn_tap` below can block this thread for up to its 5s timeout
        // when coreaudiod is slow or wedged. The mic callback gates on this
        // id, so storing it only after the tap resolves silently dropped
        // every mic sample captured during that wait, up to several
        // seconds of the meeting's start, despite the mixer/meeting_tick not
        // running yet to drain them. The ring buffer (~2s capacity) still
        // bounds how much of a slow tap's wait it can retain, but that beats
        // discarding all of it outright. Nothing is captured before `play()`
        // either way, so the store is equally safe ahead of the open.
        self.active_session_id.store(session_id, Ordering::Release);

        let device = device.clone();
        let config = config.clone();
        let build = move |abandoned: &AtomicBool| {
            let stream = device
                .build_input_stream(
                    &config,
                    move |data: &[f32], _: &cpal::InputCallbackInfo| {
                        if active_session_id.load(Ordering::Acquire) != session_id {
                            return;
                        }
                        last_mic_callback_ms.store(unix_now_ms(), Ordering::Relaxed);
                        // Ring full means the mixer is wedged; losing mic samples
                        // here is the only safe option in a realtime callback.
                        let _ = mic_prod.push_slice(data);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("Failed to build input stream: {e}"))?;
            // The caller has given up: starting IO now would run the
            // device for a stream nobody will receive, and on a wedged
            // device `play()` is exactly where the minutes go.
            if abandoned.load(Ordering::Relaxed) {
                return Err("Mic open abandoned before starting the device".into());
            }
            stream
                .play()
                .map_err(|e| format!("Failed to start stream: {e}"))?;
            Ok(stream)
        };

        let device_name = self
            .mic_device_name
            .clone()
            .unwrap_or_else(|| "unknown".into());
        let (mic_cons, mic_unavailable) = match self.open_mic_stream(&device_name, build) {
            Ok(stream) => {
                self.stream = Some(CaptureStream::Cpal(stream));
                (mic_cons, None)
            }
            // cpal refused outright: nothing was left running, and the
            // caller retries. Only a device that stops answering is worth
            // degrading the meeting for.
            Err(e @ MicOpenError::Failed(_)) => {
                self.active_session_id.store(0, Ordering::Release);
                return Err(e.to_string());
            }
            Err(e) => {
                // The meeting goes on with the system-audio leg alone rather
                // than waiting on a device that does not answer. Close the
                // gate, and hand the mixer a ring nobody writes to: the open
                // that is still out owns the producer of `mic_cons` and
                // would otherwise push frames minutes out of place, which is
                // exactly what shifts the diarized lanes apart.
                self.active_session_id.store(0, Ordering::Release);
                let (dead_prod, dead_cons) = HeapRb::<f32>::new(1).split();
                drop(dead_prod);
                self.mic_open.hold_adoption(
                    &e,
                    MicAdoption {
                        session_id,
                        device_uid: self.mic_device_uid.clone(),
                        mic_cons,
                        sample_rate,
                        channels,
                        mic_gain,
                    },
                );
                (dead_cons, Some(e.to_string()))
            }
        };

        self.install_meeting_mic(
            mic_cons,
            sample_rate,
            channels,
            session_id,
            target_sample_rate,
            mic_gain,
            diarize,
            MeetingBackend::Software,
            #[cfg(target_os = "macos")]
            pre_spawned_tap,
            #[cfg(target_os = "macos")]
            pre_spawned_tap_cons,
        );
        match mic_unavailable {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn install_meeting_mic(
        &mut self,
        mic_cons: ringbuf::HeapCons<f32>,
        sample_rate: u32,
        channels: u16,
        session_id: u64,
        target_sample_rate: u32,
        mic_gain: f32,
        diarize: bool,
        backend: MeetingBackend,
        #[cfg(target_os = "macos")] pre_spawned_tap: Option<super::system_tap::TapHandle>,
        #[cfg(target_os = "macos")] pre_spawned_tap_cons: Option<ringbuf::HeapCons<f32>>,
    ) {
        if let Some(meeting) = self.meeting.as_mut() {
            meeting
                .mixer
                .replace_mic(mic_cons, sample_rate, channels, mic_gain);
            meeting.session_id = session_id;
            meeting.diarize = diarize;
            meeting.backend = backend;
            meeting.check_output_route();
            info!("Meeting microphone rebuilt; system-audio tap kept");
            return;
        }

        #[cfg(target_os = "macos")]
        let (tap, tap_rate, tap_cons) = if let Some(tap) = pre_spawned_tap {
            let rate = tap.sample_rate;
            emit_system_audio_status(true, None, None);
            (Some(tap), rate, pre_spawned_tap_cons.unwrap())
        } else {
            let (tap_prod, tap_cons) =
                HeapRb::<f32>::new(super::mixer::MIX_RATE as usize * 2).split();
            match super::system_tap::spawn_tap(tap_prod, Duration::from_secs(5)) {
                Ok(tap) => {
                    let rate = tap.sample_rate;
                    emit_system_audio_status(true, None, None);
                    (Some(tap), rate, tap_cons)
                }
                Err(e) => {
                    warn!("System audio capture unavailable, recording mic only: {e}");
                    emit_system_audio_status(false, Some(mid_session_tap_reason(&e)), Some(e));
                    (None, super::mixer::MIX_RATE, tap_cons)
                }
            }
        };

        #[cfg(not(target_os = "macos"))]
        let (tap_rate, tap_cons) = {
            let (tap_prod, tap_cons) =
                HeapRb::<f32>::new(super::mixer::MIX_RATE as usize * 2).split();
            drop(tap_prod);
            (super::mixer::MIX_RATE, tap_cons)
        };

        let mut mixer = MeetingMixer::new(
            mic_cons,
            sample_rate,
            channels,
            mic_gain,
            tap_cons,
            tap_rate,
            target_sample_rate,
        );
        mixer.set_diagnostic(self.diagnostic.push_handle());

        // Echo cancellation only matters when system audio can leak from
        // the speakers back into the mic, and only if we actually have the
        // system-audio reference signal to cancel against.
        #[cfg(target_os = "macos")]
        let aec_active = {
            let can_leak =
                backend.uses_fdaf(tap.is_some() && super::output_route::output_can_leak_into_mic());
            if can_leak {
                info!("Speakers audible, echo cancellation engaged");
                mixer.set_aec(Some(super::aec::Aec::new_with_default_delay_hint(
                    super::mixer::MIX_RATE,
                )));
            }
            can_leak
        };
        #[cfg(not(target_os = "macos"))]
        let aec_active = false;

        self.meeting = Some(MeetingState {
            session_id,
            mixer,
            #[cfg(target_os = "macos")]
            tap,
            aec_active,
            backend,
            diarize,
            ticks: 0,
            last_tap_attempt: Instant::now(),
        });

        info!("Meeting audio capture started (mic + system audio), backend={backend:?}");
    }

    /// Rebuild the capture leg when the stream died, the HAL object behind
    /// the same UID was replaced (USB dock reboot), callbacks stopped, or
    /// the resolved input UID changed (lid closed, headset plugged in).
    /// The session keeps its id, so the engine actor sees one continuous
    /// stream; at most a couple of seconds of audio are lost.
    ///
    /// A microphone that stays unrecoverable with no other audio source to
    /// fall back on (dictation) fails the session, never this thread. A
    /// meeting that lost its mic keeps retrying while the system-audio leg
    /// still captures the other participants.
    fn check_mic_health(&mut self, trigger: MicCheckTrigger) {
        let Some(params) = self.active_params.clone() else {
            return;
        };
        if !params.is_wanted() {
            return;
        }

        #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
        if let Some(CaptureStream::Apple(native)) = self.stream.as_mut()
            && let Err(error) = native.check(&mut self.native_owner, &self.last_mic_callback_ms)
        {
            warn!(
                "Apple microphone needs reconstruction: {error}; readbacks={}",
                native.log
            );
            self.stream_failed.store(true, Ordering::Relaxed);
        }

        // A device that answered late gets its leg back here, before the
        // rebuild decision: the session has a microphone again and there is
        // nothing to rebuild.
        self.poll_pending_mic_open();
        self.mic_open.orphans.retain(|p| p.open.is_running());

        // The session's device is still inside CoreAudio from a timed-out
        // open: rebuilding it would only hit `Busy` and climb the mic-loss
        // ladder to a false "Microphone lost" while system audio keeps
        // working. Wait — unless a route event now resolves to another
        // input, which is not blocked by it (SOU-126). The periodic tick
        // does not enumerate for that, the wedged device being one of those
        // it would have to ask.
        let session_open_out = self.mic_device_name.as_deref().is_some_and(|name| {
            mic_open_is_busy(self.mic_open.pending.as_ref(), &self.mic_open.orphans, name)
        });
        if session_open_out {
            match trigger {
                MicCheckTrigger::Tick => return,
                MicCheckTrigger::RouteEvent => {
                    let resolved = self.resolved_input_uid(&list_input_devices_impl());
                    if resolved.is_none() || resolved == self.mic_device_uid {
                        return;
                    }
                }
            }
        }

        let failed = self
            .stream_failed
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let stale = mic_callbacks_stale(
            self.last_mic_callback_ms.load(Ordering::Relaxed),
            unix_now_ms(),
            MIC_STALE_AFTER,
        );
        let current_id = self
            .mic_device_uid
            .as_deref()
            .and_then(current_mic_object_id);
        let replaced = opened_device_replaced(self.mic_device_object_id, current_id);
        let not_alive = self
            .mic_device_object_id
            .is_some_and(|id| !mic_device_is_alive(id));

        // Two guards keep UID-change rebuilds from looping every interval:
        // - `None` (no device connected) never tears down a healthy stream; a
        //   dead one is caught above.
        // - A target already attempted without converging is parked in
        //   `route_attempt_uid` until an explicit route event retries it.
        let resolved = self.resolved_input_uid(&list_input_devices_impl());
        let resolved_changed = resolved.is_some()
            && resolved != self.mic_device_uid
            && resolved != self.route_attempt_uid;

        if !should_rebuild_mic(failed, stale, replaced, not_alive, resolved_changed) {
            return;
        }

        if resolved_changed {
            self.route_attempt_uid = resolved.clone();
        }

        let reason = if failed {
            "failed"
        } else if stale {
            "callbacks stalled"
        } else if replaced {
            "HAL object replaced (same UID)"
        } else if not_alive {
            "device not alive"
        } else {
            "changed"
        };
        info!("Input device {reason}, rebuilding audio capture");
        match self.start(
            params.session_id,
            params.target_sample_rate,
            params.mic_gain,
            params.capture_system_audio,
            params.diarize,
            params.record_path.clone(),
            params.meeting_audio_diagnostic,
            params.wanted.clone(),
            #[cfg(target_os = "macos")]
            None,
            #[cfg(target_os = "macos")]
            None,
        ) {
            Ok(()) => {
                self.clear_mic_loss_ladder();
                if resolved_changed && resolved != self.mic_device_uid {
                    warn!(
                        "Input route did not converge on the resolved device \
                         (target {:?}, opened {:?}); keeping the opened device \
                         until the route changes",
                        resolved, self.mic_device_uid
                    );
                }
            }
            Err(e) => {
                // start() may have dropped the tap before failing (no owned
                // handle and the retry window was open). The Start command
                // path reports that; this rebuild path used not to, so a
                // mid-meeting mic reopen that took the tap with it left the
                // snapshot saying the leg was still up.
                self.report_start_failure(params.capture_system_audio, &e);
                if params.capture_system_audio && MeetingBackend::selected().requires_microphone() {
                    self.fail_session(params.session_id, format!("Apple microphone could not be rebuilt: {e}. The recording so far was saved."));
                    return;
                }
                let (n, counted_at) = count_rebuild_failure(
                    self.mic_rebuild_failures,
                    self.last_counted_failure,
                    Instant::now(),
                    MIC_CHECK_INTERVAL,
                );
                self.mic_rebuild_failures = n;
                self.last_counted_failure = Some(counted_at);
                warn!(
                    "Capture rebuild failed ({} in a row): {e}",
                    self.mic_rebuild_failures
                );
                match decide_mic_loss(
                    self.mic_rebuild_failures,
                    has_fallback_audio(self.tap_is_live()),
                    self.mic_loss_warned,
                ) {
                    MicLossAction::KeepRetrying => {}
                    MicLossAction::WarnOnce => {
                        self.mic_loss_warned = true;
                        self.emit_pipeline_warning(
                            "Microphone lost; still recording system audio.".to_string(),
                        );
                    }
                    MicLossAction::Abort => {
                        warn!(
                            "Microphone unrecoverable after {} attempts; ending session",
                            self.mic_rebuild_failures
                        );
                        self.fail_session(
                            params.session_id,
                            "The microphone was lost and could not be reconnected; \
                             the recording so far was saved."
                                .to_string(),
                        );
                    }
                }
            }
        }
    }

    /// Re-run input resolution and hot-swap the mic leg when recording.
    /// Called on explicit route events (device pick, policy change, CoreAudio
    /// device-list or default-input change), so a previously non-converged
    /// target is fair game again.
    fn refresh_input_route(&mut self) {
        self.route_attempt_uid = None;
        // The park is not cleared here. A route event is not evidence that
        // the wedged device recovered, and CoreAudio emits one every time
        // the app's own tap retry creates or destroys an aggregate: clearing
        // it handed the same dead device a fresh bound every few seconds.
        // The park is keyed by device name, so resolving to a different
        // input is not delayed by it.
        if self.active_params.is_some() {
            self.last_mic_check = Instant::now();
            self.check_mic_health(MicCheckTrigger::RouteEvent);
        }
    }

    fn clear_mic_loss_ladder(&mut self) {
        if self.mic_loss_warned {
            self.emit_pipeline_warning_cleared(
                "Microphone lost; still recording system audio.".to_string(),
            );
        }
        reset_mic_loss_ladder(
            &mut self.mic_rebuild_failures,
            &mut self.last_counted_failure,
            &mut self.mic_loss_warned,
        );
    }

    /// A process tap that is still owned by this session. The system-audio
    /// *request* is not enough: a rebuild may have already dropped the tap.
    /// Ownership, not IOProc liveness — a zombie handle still counts.
    fn tap_is_live(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.meeting.as_ref().is_some_and(|m| m.tap.is_some())
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Whether `should_reuse_meeting` may keep the current mixer. On macOS
    /// this is a tap handle; elsewhere there is nothing to recover so a
    /// same-session meeting mixer is always reusable.
    fn tap_owned_for_reuse(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.tap_is_live()
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.meeting.is_some()
        }
    }

    /// A session that asked for system audio but failed to start has just
    /// dropped the tap handle with everything else, so the leg is gone with
    /// nothing said about it (SOU-119 AC1). A mic rebuild that fails while
    /// the tap survives is a different story: the meeting keeps its system
    /// audio and the health check retries, so it must not raise a false
    /// mic-only warning mid-meeting.
    fn report_start_failure(&self, capture_system_audio: bool, error: &str) {
        if !capture_system_audio || self.tap_is_live() {
            return;
        }
        emit_system_audio_status(
            false,
            Some(crate::app_events::SystemAudioReason::StartFailed),
            Some(error.to_string()),
        );
    }

    /// Carry the tallies of a mixer about to be dropped into the session
    /// total, so a mid-session mixer rebuild adds up instead of starting
    /// over. Only for a mixer of `session_id`: one left over from an earlier
    /// session belongs to nobody's total (SOU-119).
    fn retire_meeting_counts(&mut self, session_id: u64) {
        let Some(meeting) = self.meeting.as_ref() else {
            return;
        };
        if meeting.session_id != session_id {
            return;
        }
        self.retired_tap_samples += meeting.mixer.tap_ingested();
        self.retired_tap_signal += meeting.mixer.tap_signal();
    }

    /// Missing tap + retry window elapsed. `spawn_tap` blocks up to 5s, so
    /// this must stay false on the 2s health cadence after a failed spawn.
    fn tap_retry_ready(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.meeting.as_ref().is_some_and(|m| {
                m.tap.is_none() && m.last_tap_attempt.elapsed() >= TAP_RETRY_INTERVAL
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Periodic mixer pump while a meeting session is active.
    fn meeting_tick(&mut self) {
        // Do all mixer work inside this borrow, then release it before calling
        // &self/&mut self helpers (sending, RMS) to satisfy the borrow checker.
        let tap_clock = self.stream.is_none();
        let (session_id, diarize, mixed, me, them) = {
            let Some(meeting) = self.meeting.as_mut() else {
                return;
            };
            meeting.ticks += 1;
            if meeting.ticks.is_multiple_of(ROUTE_CHECK_TICKS) {
                meeting.check_output_route();
            }
            // Session totals: this mixer's tallies on top of the ones any
            // mixer retired mid-session left behind (SOU-119).
            publish_system_audio_counts(
                meeting.session_id,
                self.retired_tap_samples + meeting.mixer.tap_ingested(),
                self.retired_tap_signal + meeting.mixer.tap_signal(),
            );
            if meeting.diarize {
                let (me, them) = if tap_clock {
                    meeting.mixer.tick_split_on_tap_clock()
                } else {
                    meeting.mixer.tick_split()
                };
                (meeting.session_id, true, Vec::new(), me, them)
            } else {
                let mixed = if tap_clock {
                    meeting.mixer.tick_on_tap_clock()
                } else {
                    meeting.mixer.tick()
                };
                (meeting.session_id, false, mixed, Vec::new(), Vec::new())
            }
        };

        if diarize {
            self.push_recording_diarized(&me, &them);
            self.store_meeting_rms(&me, &them);
            self.send_meeting_pair(session_id, me, them);
        } else {
            self.push_recording_mono(&mixed);
            self.store_meeting_rms(&mixed, &[]);
            self.send_meeting_chunk(session_id, mixed, None);
        }
    }

    /// Push the current RMS level to the frontend, respecting `level_throttle`.
    /// Called from the active-session timeout branch, so it only ever runs
    /// while a session is running.
    fn emit_throttled_audio_level(&mut self) {
        if !self.level_throttle.should_emit(Instant::now()) {
            return;
        }
        let level = f32::from_bits(self.audio_rms.load(Ordering::Relaxed));
        self.emit_audio_level(level);
    }

    /// Push the level unconditionally (bypassing the throttle) — used for the
    /// final zero-level emit when a session ends, so the waveform decays
    /// instead of freezing on its last value. Drives the native pill
    /// waveform bars directly, no IPC round-trip.
    fn emit_audio_level(&self, level: f32) {
        crate::pill::push_rms(level);
    }

    /// Surface a non-fatal pipeline problem: the session keeps running. Logs
    /// only — the Svelte-era in-app banner this used to also drive had no
    /// Slint equivalent built for it (pre-existing gap, not introduced here).
    fn emit_pipeline_warning(&self, message: String) {
        warn!("Pipeline warning: {message}");
    }

    fn emit_pipeline_warning_cleared(&self, message: String) {
        info!("Pipeline warning cleared: {message}");
    }

    /// Update the shared RMS level (waveform) from one or two legs combined.
    fn store_meeting_rms(&self, a: &[f32], b: &[f32]) {
        let n = a.len() + b.len();
        if n == 0 {
            return;
        }
        let sum_sq: f32 = a.iter().chain(b).map(|s| s * s).sum();
        let rms = (sum_sq / n as f32).sqrt();
        self.audio_rms
            .store((rms * 8.0).min(1.0).to_bits(), Ordering::Relaxed);
    }

    /// Forward one meeting chunk to the engine actor, tagged with its source.
    fn send_meeting_chunk(
        &self,
        session_id: u64,
        samples: Vec<f32>,
        speaker: Option<crate::engine::Speaker>,
    ) {
        if samples.is_empty() {
            return;
        }
        offer_chunk(
            &self.audio_sender,
            AudioChunk {
                queue_permit: None,
                session_id,
                samples,
                captured_at: Instant::now(),
                speaker,
            },
            &self.dropped_counter,
            &self.audio_budget,
        );
    }

    /// Forward one diarized tick to the engine actor: both lanes or neither
    /// (see [`offer_chunk_pair`]). An empty lane is sent as-is when the
    /// other has samples, which the engine's lane bookkeeping expects.
    fn send_meeting_pair(&self, session_id: u64, me: Vec<f32>, them: Vec<f32>) {
        use crate::engine::Speaker;
        match (me.is_empty(), them.is_empty()) {
            (true, true) => {}
            (false, true) => self.send_meeting_chunk(session_id, me, Some(Speaker::Me)),
            (true, false) => self.send_meeting_chunk(session_id, them, Some(Speaker::Them)),
            (false, false) => {
                let captured_at = Instant::now();
                offer_chunk_pair(
                    &self.audio_sender,
                    AudioChunk {
                        queue_permit: None,
                        session_id,
                        samples: me,
                        captured_at,
                        speaker: Some(Speaker::Me),
                    },
                    AudioChunk {
                        queue_permit: None,
                        session_id,
                        samples: them,
                        captured_at,
                        speaker: Some(Speaker::Them),
                    },
                    &self.dropped_counter,
                    &self.audio_budget,
                );
            }
        }
    }

    /// Tear down all session state after a fatal, unrecoverable capture
    /// failure, without running any of the (possibly corrupt) flush paths.
    /// Shared by the panic path, where the thread then exits and the engine
    /// actor recovers from the closed audio channel (AudioGone), and by
    /// `fail_session`, where the thread stays.
    fn teardown_session_state(&mut self) {
        self.active_session_id.store(0, Ordering::Release);
        self.audio_rms.store(0f32.to_bits(), Ordering::Relaxed);
        self.active_params = None;
        self.mic_device_name = None;
        self.mic_device_uid = None;
        self.mic_device_object_id = None;
        self.route_attempt_uid = None;
        self.mic_open_timed_out = None;
        self.abandon_pending_mic_open();
        self.last_mic_callback_ms.store(0, Ordering::Relaxed);
        self.release_capture_stream();
        self.resampler.take();
        #[cfg(target_os = "macos")]
        if let Some(mut meeting) = self.meeting.take() {
            meeting.tap.take();
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.meeting.take();
        }
        // Best-effort close: no final flush from the (possibly corrupt)
        // mixer, just whatever the recorder already buffered. A truncated
        // but structurally valid Ogg file is acceptable here.
        self.finish_recording();
        self.recording_lease = None;
        self.emit_audio_level(0.0);
        self.level_throttle.reset();
        self.clear_mic_loss_ladder();
    }

    fn abort_after_panic(&mut self) {
        self.teardown_session_state();
    }

    /// Stop waiting on an open that is still out. The worker is *not*
    /// forgotten: `is_running` on it is what refuses a second open on a
    /// device that has not answered the first, and that guard has to
    /// outlive the session that gave up — a stop and a restart on the same
    /// wedged device would otherwise each spend a fresh bound and leave a
    /// fresh AUHAL behind.
    fn abandon_pending_mic_open(&mut self) {
        self.orphan_pending_mic_open("the session stopped waiting for it");
    }

    /// Abandon the current open, releasing a stream it delivered since the
    /// last look: the worker will not release that one itself.
    fn orphan_pending_mic_open(&mut self, why: &str) {
        if let Some(stream) = self.mic_open.orphan() {
            release_late_mic_stream(stream, why);
        }
    }

    /// Drop a worker that has come back, installing what it delivered when
    /// the meeting is still waiting on it and releasing it when the world
    /// moved on (route change rebuild, etc.).
    fn reap_pending_mic_open(&mut self) {
        if let Some(late) = self.mic_open.reap() {
            self.adopt_late_mic_open(late);
        }
    }

    /// Put a late microphone stream to work, if one has arrived.
    ///
    /// A meeting keeps running on the system-audio leg while the device is
    /// not answering, so the open is left out rather than abandoned: when
    /// CoreAudio finally returns a stream (a minute later, in the case that
    /// opened SOU-125) the mic leg comes back without the user doing
    /// anything, and without another bound being spent to find out.
    ///
    /// Nothing the stream captured before this point can reach the session:
    /// its callback is gated on `active_session_id`, which stays closed
    /// until the ring is handed to the mixer here. That is what keeps a late
    /// stream from pushing frames minutes out of place and shifting the
    /// diarized lanes apart.
    fn poll_pending_mic_open(&mut self) {
        if let Some(late) = self.mic_open.poll() {
            self.adopt_late_mic_open(late);
        }
    }

    fn adopt_late_mic_open(&mut self, late: LateMicOpen<Stream, MicAdoption>) {
        if self.adopt_mic_stream(late.value, late.adoption, late.elapsed_ms) {
            self.mic_open_timed_out = None;
            self.clear_mic_loss_ladder();
        }
    }

    /// Install a stream the open delivered after the session stopped waiting
    /// for it. Returns whether it was taken up; a stream belonging to a
    /// session that has since ended, or to one that already has a
    /// microphone, is released instead.
    fn adopt_mic_stream(
        &mut self,
        stream: Stream,
        adoption: Option<MicAdoption>,
        elapsed_ms: u64,
    ) -> bool {
        let Some(adoption) = adoption else {
            release_late_mic_stream(stream, "nothing was waiting for it");
            return false;
        };
        let verdict = adoption_verdict(AdoptionContext {
            adoption_session: adoption.session_id,
            active_session: self.active_params.as_ref().map(|p| p.session_id),
            meeting_session: self.meeting.as_ref().map(|m| m.session_id),
            adoption_device: adoption.device_uid.as_deref(),
            current_device: self.mic_device_uid.as_deref(),
            has_stream: self.stream.is_some(),
        });
        if let AdoptionVerdict::Release(why) = verdict {
            release_late_mic_stream(stream, why);
            return false;
        }
        let Some(meeting) = self.meeting.as_mut() else {
            release_late_mic_stream(stream, "the meeting is gone");
            return false;
        };

        meeting.mixer.replace_mic(
            adoption.mic_cons,
            adoption.sample_rate,
            adoption.channels,
            adoption.mic_gain,
        );
        self.stream = Some(CaptureStream::Cpal(stream));
        // The callback has been discarding everything until now; start the
        // staleness clock from the moment it is allowed to deliver.
        self.last_mic_callback_ms
            .store(unix_now_ms(), Ordering::Relaxed);
        self.active_session_id
            .store(adoption.session_id, Ordering::Release);
        self.clear_mic_stall();
        info!(
            elapsed_ms,
            "Microphone opened after the meeting gave up waiting; mic leg restored"
        );
        true
    }

    /// Whether the open of this start's device ran past the bound, or was
    /// refused because that device has not answered a previous one. Read
    /// right after a failed `start` to tell a device that is not answering
    /// from a device that refused outright (which is worth a retry). An open
    /// stuck on another device does not count (SOU-126).
    fn mic_open_stalled(&self) -> bool {
        self.start_stall.is_some()
    }

    /// End only this session, keeping the capture worker available for retry.
    /// The queue keeps room for this message, so a full one does not hold the
    /// worker; the timeout only bounds what should not happen.
    fn fail_session(&mut self, session_id: u64, reason: String) {
        self.teardown_session_state();
        if self
            .audio_sender
            .send_timeout(
                AudioMessage::SessionFailed { session_id, reason },
                Duration::from_secs(1),
            )
            .is_err()
        {
            warn!("Could not deliver the session failure (channel full or closed)");
        }
    }

    /// Emit what the mic resampler still holds before a rebuild replaces it,
    /// mirroring the flush `stop` does at session end. Without this the
    /// partial FFT chunk (~20ms of speech) dies with the old stream, on top
    /// of the gap the teardown already costs.
    ///
    /// Callers must have released the capture stream first, so no callback
    /// can push samples that would end up ordered before this tail.
    fn emit_resampler_tail(&mut self, session_id: u64) {
        let Some(resampler) = self.resampler.take() else {
            return;
        };
        let Ok(mut r) = resampler.lock() else {
            return;
        };
        let tail = r.flush();
        if tail.is_empty() {
            return;
        }
        self.push_recording_mono(&tail);
        if !offer_chunk(
            &self.audio_sender,
            AudioChunk {
                queue_permit: None,
                session_id,
                samples: tail,
                captured_at: Instant::now(),
                speaker: None,
            },
            &self.dropped_counter,
            &self.audio_budget,
        ) {
            debug!("Dropped the resampler tail on mic rebuild (channel full)");
        }
    }

    /// Stop IO and dispose the capture AudioUnit.
    ///
    /// On macOS, a Bluetooth headset cannot run A2DP stereo output and HFP
    /// input at once: opening the mic forces HFP/SCO (mono). Stopping the
    /// unit (`pause`) is not enough — Core Audio keeps the input route until
    /// `AudioUnitUninitialize` + `AudioComponentInstanceDispose`, which run
    /// when cpal's `StreamInner` drops. cpal 0.15 leaked that inner via a
    /// disconnect-listener `Arc` cycle (RustAudio/cpal#771), so the headset
    /// stayed in HFP until process exit. Pause then drop so both happen here.
    fn release_capture_stream(&mut self) -> bool {
        let Some(stream) = self.stream.take() else {
            return false;
        };
        match &stream {
            CaptureStream::Cpal(stream) => {
                if let Err(e) = stream.pause() {
                    debug!("Audio stream pause on release: {e}");
                }
            }
            #[cfg(all(target_os = "macos", feature = "experimental-native-aec"))]
            CaptureStream::Apple(native) => {
                self.native_owner.stop();
                native.telemetry.accepting.store(false, Ordering::Release);
                info!(
                    "Stopping Apple microphone: callbacks={}, dropped={}, errors={}",
                    native.telemetry.callbacks.load(Ordering::Relaxed),
                    native.telemetry.dropped.load(Ordering::Relaxed),
                    native.telemetry.errors.load(Ordering::Relaxed)
                );
            }
        }
        drop(stream);
        true
    }

    fn stop(&mut self) {
        let mut session_id = self.active_session_id.swap(0, Ordering::AcqRel);
        // A session whose stream died mid-rebuild has id 0 in the atomic but
        // still owes the actor its EndOfStream marker.
        if session_id == 0
            && let Some(params) = &self.active_params
        {
            session_id = params.session_id;
        }
        self.audio_rms.store(0f32.to_bits(), Ordering::Relaxed);
        self.active_params = None;
        self.mic_device_name = None;
        self.mic_device_uid = None;
        self.mic_device_object_id = None;
        self.route_attempt_uid = None;
        self.mic_open_timed_out = None;
        self.abandon_pending_mic_open();
        self.last_mic_callback_ms.store(0, Ordering::Relaxed);
        self.emit_audio_level(0.0);
        self.level_throttle.reset();
        self.clear_mic_loss_ladder();

        // Stop IO and dispose the AudioUnit — after this, no callback runs
        // and a Bluetooth headset can leave HFP/mono for A2DP stereo.
        let had_stream = self.release_capture_stream();

        clear_system_audio_status_if_current_session(session_id);
        if let Some(mut meeting) = self.meeting.take() {
            // Tear down the tap first so its ring stops filling; then one
            // final flush drains both rings and all resampler tails.
            #[cfg(target_os = "macos")]
            meeting.tap.take();

            if session_id != 0 {
                if meeting.diarize {
                    let (me, them) = meeting.mixer.flush_split();
                    self.push_recording_diarized(&me, &them);
                    self.send_meeting_pair(session_id, me, them);
                } else {
                    let tail = meeting.mixer.flush();
                    self.push_recording_mono(&tail);
                    self.send_meeting_chunk(session_id, tail, None);
                }
                let discarded = meeting.mixer.tap_discarded();
                if discarded > 0 {
                    warn!("Discarded {discarded} system-audio samples to bound drift");
                }
                self.send_end_of_stream(session_id);
            }
            self.finish_recording();

            self.recording_lease = None;

            if had_stream {
                info!("Meeting audio capture stopped");
            }
            return;
        }

        if session_id != 0 {
            // Flush the resampler's remaining partial chunk so the last
            // spoken samples reach the engine *and* the recorder instead of
            // being discarded. Finish the file after this tail, not before.
            if let Some(resampler) = self.resampler.take()
                && let Ok(mut r) = resampler.lock()
            {
                let tail = r.flush();
                if !tail.is_empty() {
                    self.push_recording_mono(&tail);
                    offer_stop_tail(
                        &self.audio_sender,
                        AudioChunk {
                            queue_permit: None,
                            session_id,
                            samples: tail,
                            captured_at: Instant::now(),
                            speaker: None,
                        },
                        &self.dropped_counter,
                        &self.audio_budget,
                        Instant::now() + Duration::from_secs(1),
                        || {},
                    );
                }
            }

            self.send_end_of_stream(session_id);
        }
        self.finish_recording();

        self.recording_lease = None;

        if had_stream {
            info!("Audio capture stopped");
        }
    }

    /// End a session whose start failed after capture was already running
    /// (SOU-260), and delete the audio file it began: nothing will ever
    /// point at it. The stop still sends its EndOfStream; the actor drops it
    /// as a stale marker.
    fn discard(&mut self, session_id: u64) {
        // The diagnostic owner survives Stop while engine start is pending.
        // An old start reply cannot cancel or stop a newer capture.
        self.diagnostic.discard(session_id);
        if self.active_session_id.load(Ordering::Acquire) != session_id
            && self.active_params.as_ref().map(|params| params.session_id) != Some(session_id)
        {
            return;
        }
        let record_path = self
            .active_params
            .as_ref()
            .and_then(|params| params.record_path.clone());
        self.stop();
        if let Some(path) = record_path {
            match std::fs::remove_file(&path) {
                Ok(()) => info!("Discarded the recording of a session that failed to start"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!("Could not discard the recording of a failed start: {e}"),
            }
        }
    }

    /// EndOfStream is the signal the actor's stop waits on. The actor is
    /// normally draining, so this sends immediately; the timeout only
    /// matters if no one is consuming (e.g. session aborted) — then we give
    /// up rather than wedge the audio thread, and the actor's own EOS-wait
    /// deadline covers the stop path.
    fn send_end_of_stream(&self, session_id: u64) {
        if self
            .audio_sender
            .send_timeout(
                AudioMessage::EndOfStream { session_id },
                Duration::from_secs(1),
            )
            .is_err()
        {
            warn!("Could not deliver end-of-stream marker (channel full or closed)");
        }
    }

    pub(super) fn preferred_config(device: &Device) -> Result<StreamConfig, String> {
        let supported: Vec<_> = device
            .supported_input_configs()
            .map_err(|e| format!("Failed to get supported configs: {e}"))?
            .collect();

        // `default_input_config` reads the device's *current* stream format,
        // which is the one rate that opens without re-rating the hardware for
        // every other process on the machine.
        let current = device.default_input_config().ok().map(|c| c.sample_rate());
        let config = pick_input_config_range(&supported, current)
            .ok_or_else(|| "No supported input config found".to_string())?;

        let rate =
            choose_input_sample_rate(current, config.min_sample_rate(), config.max_sample_rate());
        if current != Some(rate) {
            warn!(
                "Input device current rate unreadable or unsupported ({current:?}); \
                 opening at {rate}Hz, which re-rates the device system-wide"
            );
        }

        Ok(config.with_sample_rate(rate).into())
    }
}

#[cfg(test)]
mod worker_survival_tests {
    use super::{
        AudioCapture, AudioChunk, AudioMessage, AudioReceiver, DICTATION_ABORT_AFTER_FAILURES,
        DICTATION_TICK, MIC_CHECK_INTERVAL, MicStallKind, offer_chunk, status_test_support,
    };
    use crate::engine::default_transcription_profile;
    use crate::engine::mock::MockEngine;
    use crate::pipeline::EngineActorHandle;
    use crate::state::{AppState, AudioCommand};
    use crate::state_machine::{AppStateMachine, FailureSource, StateAction};
    use crossbeam_channel::Sender;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    struct Worker {
        commands: Sender<AudioCommand>,
        audio: AudioReceiver,
        gone_reason: Arc<Mutex<Option<String>>>,
    }

    fn worker(prepare: impl FnOnce(&mut AudioCapture) + Send + 'static) -> Worker {
        let gone_reason = Arc::new(Mutex::new(None));
        let (commands, audio) = AudioCapture::spawn_with(
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&gone_reason),
            prepare,
        )
        .unwrap();
        Worker {
            commands,
            audio,
            gone_reason,
        }
    }

    fn start(session_id: u64) -> AudioCommand {
        AudioCommand::Start {
            session_id,
            target_sample_rate: 24_000,
            mic_gain: 1.0,
            capture_system_audio: false,
            diarize: false,
            record_path: None,
            meeting_audio_diagnostic: false,
            meeting_lease: None,
            wanted: None,
            #[cfg(target_os = "macos")]
            tap: None,
            #[cfg(target_os = "macos")]
            tap_cons: None,
        }
    }

    /// An unplugged microphone, without the real wait between two rebuilds.
    fn unplugged(capture: &mut AudioCapture) -> Result<(), String> {
        capture.stream_failed.store(true, Ordering::Relaxed);
        capture.last_counted_failure = None;
        if let Some(past) = Instant::now().checked_sub(MIC_CHECK_INTERVAL) {
            capture.last_mic_check = past;
        }
        Err("No input device available".into())
    }

    fn stuck(capture: &mut AudioCapture) -> Result<(), String> {
        capture.start_stall = Some(MicStallKind::TimedOut);
        Err("Microphone device did not open".into())
    }

    fn failure_of(audio: &AudioReceiver, session: u64) -> String {
        loop {
            match audio.recv_timeout(WAIT).expect("the failure is reported") {
                AudioMessage::SessionFailed { session_id, reason } => {
                    assert_eq!(session_id, session);
                    return reason;
                }
                AudioMessage::Chunk(_)
                | AudioMessage::DiarizedPair { .. }
                | AudioMessage::EndOfStream { .. } => {}
            }
        }
    }

    fn assert_session_runs(worker: &Worker, session: u64) {
        worker.commands.send(start(session)).unwrap();
        assert_ends_without_a_failure(worker, session);
    }

    #[test]
    fn a_new_session_starts_after_five_failed_microphone_rebuilds() {
        let _guard = status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let attempts = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&attempts);
        let worker = worker(move |capture| {
            capture.scripted_start = Some(Box::new(move |capture, session| match session {
                1 => {
                    counted.fetch_add(1, Ordering::SeqCst);
                    unplugged(capture)
                }
                _ => Ok(()),
            }));
        });

        worker.commands.send(start(1)).unwrap();
        assert!(failure_of(&worker.audio, 1).contains("could not be reconnected"));
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1 + DICTATION_ABORT_AFTER_FAILURES
        );
        assert_session_runs(&worker, 2);
    }

    /// The start of a program's dictation, and a function that makes the program
    /// leave.
    fn start_for_a_program(session_id: u64) -> (AudioCommand, impl Fn() + Send + 'static) {
        let (program, leave) = crate::dictation_client::asked_by_a_program();
        let mut command = start(session_id);
        if let AudioCommand::Start { wanted, .. } = &mut command {
            *wanted = Some(program.still_wanted());
        }
        (command, leave)
    }

    fn assert_ends_without_a_failure(worker: &Worker, session: u64) {
        worker.commands.send(AudioCommand::Stop).unwrap();
        match worker.audio.recv_timeout(WAIT).expect("the session ends") {
            AudioMessage::EndOfStream { session_id } => assert_eq!(session_id, session),
            other @ (AudioMessage::Chunk(_)
            | AudioMessage::DiarizedPair { .. }
            | AudioMessage::SessionFailed { .. }) => panic!("expected a clean stop, got {other:?}"),
        }
    }

    #[test]
    fn the_microphone_stays_closed_for_a_program_that_left_and_opens_for_the_next() {
        let _guard = status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let opened = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::clone(&opened);
        let worker = worker(move |capture| {
            capture.scripted_start = Some(Box::new(move |_, session| {
                opens.lock().unwrap().push(session);
                Ok(())
            }));
        });

        let (command, leave) = start_for_a_program(1);
        leave();
        worker.commands.send(command).unwrap();
        // Past several of the checks that reopen a microphone.
        std::thread::sleep(MIC_CHECK_INTERVAL + 4 * DICTATION_TICK);
        assert_ends_without_a_failure(&worker, 1);

        let (command, _stay) = start_for_a_program(2);
        worker.commands.send(command).unwrap();
        assert_ends_without_a_failure(&worker, 2);
        assert_session_runs(&worker, 3);
        assert_eq!(*opened.lock().unwrap(), [2, 3]);
    }

    #[test]
    fn a_microphone_that_failed_is_not_reopened_once_its_program_left() {
        let _guard = status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let attempts = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&attempts);
        let (command, leave) = start_for_a_program(1);
        let worker = worker(move |capture| {
            capture.scripted_start = Some(Box::new(move |capture, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                leave();
                unplugged(capture)
            }));
        });

        worker.commands.send(command).unwrap();
        std::thread::sleep(4 * DICTATION_TICK);
        assert_ends_without_a_failure(&worker, 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stuck_microphone_at_start_does_not_block_the_next_session() {
        let _guard = status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let worker = worker(|capture| {
            capture.scripted_start = Some(Box::new(|capture, session| match session {
                1 => stuck(capture),
                _ => Ok(()),
            }));
        });

        worker.commands.send(start(1)).unwrap();
        assert_eq!(
            failure_of(&worker.audio, 1),
            "Microphone device did not open"
        );
        assert_session_runs(&worker, 2);
    }

    #[test]
    fn a_full_audio_queue_neither_holds_the_worker_nor_loses_the_failure() {
        let _guard = status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let worker = worker(|capture| {
            while offer_chunk(
                &capture.audio_sender,
                AudioChunk {
                    queue_permit: None,
                    session_id: 1,
                    samples: vec![0.0],
                    captured_at: Instant::now(),
                    speaker: None,
                },
                &capture.dropped_counter,
                &capture.audio_budget,
            ) {}
            capture.scripted_start = Some(Box::new(|capture, _| stuck(capture)));
        });

        worker.commands.send(start(1)).unwrap();
        let (done, answered) = crossbeam_channel::bounded(1);
        worker
            .commands
            .send(AudioCommand::Discard {
                session_id: 1,
                done,
            })
            .unwrap();
        answered
            .recv_timeout(WAIT)
            .expect("nobody reads the queue, the worker still answers");
        assert_eq!(
            failure_of(&worker.audio, 1),
            "Microphone device did not open"
        );
    }

    fn app_for(
        audio: AudioReceiver,
        gone_reason: Arc<Mutex<Option<String>>>,
        commands: Sender<AudioCommand>,
    ) -> (Arc<AppState>, tempfile::TempDir) {
        let actor = Arc::new(
            EngineActorHandle::spawn(
                audio,
                Arc::new(AtomicU64::new(0)),
                gone_reason,
                Box::new(|_| Ok(Box::new(MockEngine::new()))),
            )
            .unwrap(),
        );
        let (db, dir) = crate::test_helpers::fixtures::test_db();
        let state = Arc::new(AppState::new(
            commands,
            Arc::clone(&actor),
            Arc::new(db),
            Arc::new(AtomicU32::new(0)),
        ));
        actor.attach_app(Arc::clone(&state));
        (state, dir)
    }

    fn recording(session_id: u64) -> AppStateMachine {
        AppStateMachine::RecordingMeeting {
            profile: default_transcription_profile(),
            session_id,
            meeting_id: "lost-microphone".into(),
        }
    }

    fn failure_shown(state: &AppState) -> (FailureSource, String) {
        let deadline = Instant::now() + WAIT;
        loop {
            if let AppStateMachine::Error {
                source, message, ..
            } = state.current_machine_state().unwrap()
            {
                return (source, message);
            }
            assert!(Instant::now() < deadline, "the session must fail");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_microphone_lost_while_the_model_loads_saves_the_text_and_allows_a_retry() {
        let _guard = status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (failed, failure) = crossbeam_channel::bounded(1);
        let worker = worker(move |capture| {
            let mut left = DICTATION_ABORT_AFTER_FAILURES;
            capture.scripted_start = Some(Box::new(move |capture, session| match session {
                1 => {
                    if left == 0 {
                        let _ = failed.send(());
                    }
                    left = left.saturating_sub(1);
                    unplugged(capture)
                }
                _ => Ok(()),
            }));
        });
        let commands = worker.commands.clone();
        let (state, _dir) = app_for(worker.audio, worker.gone_reason, worker.commands);
        let actor = Arc::clone(&state.engine_actor);
        let profile = default_transcription_profile();
        let expected = actor
            .load_model(profile.clone(), std::path::PathBuf::from("/tmp"))
            .unwrap();
        actor.unload_model().unwrap();

        *state.machine.lock().unwrap() = recording(1);
        let mut segment = crate::test_helpers::fixtures::sample_segment("kept words", 0.0, 1.0);
        segment.is_final = true;
        *state.meeting_accumulator.lock().unwrap() = Some(crate::state::MeetingAccumulator {
            write_lease: None,
            id: "lost-microphone".into(),
            title: "Weekly".into(),
            existing_segments: Vec::new(),
            new_segments: vec![segment],
            recording_sessions: Vec::new(),
            session_started_at: chrono::Utc::now(),
            transcription_profile: profile.clone(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        });
        state.capture_start.begin(1);
        crate::session::start::start_dictation_loading_blocking(
            &actor,
            &commands,
            &state.db,
            &state.capture_start,
            None,
            1,
            &expected,
            || {
                failure.recv_timeout(WAIT).unwrap();
                actor
                    .load_model(profile.clone(), std::path::PathBuf::from("/tmp"))
                    .map(|_| ())
            },
            Box::new(|_| {}),
        )
        .unwrap();

        let (source, message) = failure_shown(&state);
        assert_eq!(source, FailureSource::AudioCapture);
        assert!(message.contains("could not be reconnected"), "{message}");
        let saved = state.db.load_meeting("lost-microphone").unwrap();
        assert_eq!(saved.segments[0].text, "kept words");

        state.apply_transition(StateAction::Recover).unwrap();
        state.capture_start.begin(2);
        crate::session::start::start_dictation_loading_blocking(
            &actor,
            &commands,
            &state.db,
            &state.capture_start,
            None,
            2,
            &expected,
            || Ok(()),
            Box::new(|_| {}),
        )
        .expect("the same worker captures the next session");
        crate::session::stop::stop_pipeline_blocking(&actor, &commands).unwrap();
        actor.shutdown().unwrap();
    }

    #[test]
    fn a_panicked_worker_asks_for_a_restart_now_and_on_every_retry() {
        let _guard = status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let worker = worker(|capture| {
            capture.scripted_start = Some(Box::new(|_, _| panic!("simulated capture panic")));
        });
        let commands = worker.commands.clone();
        let (state, _dir) = app_for(worker.audio, worker.gone_reason, worker.commands);
        let actor = Arc::clone(&state.engine_actor);
        let profile = default_transcription_profile();
        let expected = actor
            .load_model(profile, std::path::PathBuf::from("/tmp"))
            .unwrap();
        *state.machine.lock().unwrap() = recording(1);
        let start = |session| {
            state.capture_start.begin(session);
            crate::session::start::start_dictation_loading_blocking(
                &actor,
                &commands,
                &state.db,
                &state.capture_start,
                None,
                session,
                &expected,
                || Ok(()),
                Box::new(|_| {}),
            )
        };

        start(1).unwrap();
        assert_eq!(
            failure_shown(&state),
            (FailureSource::AudioCapture, "AUDIO_CAPTURE_GONE".into())
        );
        assert_eq!(start(2), Err("AUDIO_CAPTURE_GONE".into()));
        actor.shutdown().unwrap();
    }
}

#[cfg(test)]
mod backlog_cap_tests {
    use super::{
        AUDIO_BACKLOG_CAP_SECONDS, AUDIO_QUEUE_CAPACITY, AudioChunk, AudioMessage, MEETING_TICK,
        offer_chunk, offer_chunk_pair,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    fn chunk(n: f32) -> AudioChunk {
        AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![n; 480],
            captured_at: Instant::now(),
            speaker: None,
        }
    }

    /// SOU-260: the queue is what holds the audio captured while the
    /// engine starts; it must fit the whole cap of a diarized meeting (two
    /// chunks per mixer tick) before anything is dropped.
    #[test]
    fn the_queue_holds_the_whole_startup_cap_of_a_diarized_meeting() {
        let ticks_per_second = 1000 / MEETING_TICK.as_millis() as usize;
        assert!(AUDIO_QUEUE_CAPACITY >= AUDIO_BACKLOG_CAP_SECONDS as usize * 2 * ticks_per_second);
        let (tx, rx) = crossbeam_channel::bounded(AUDIO_QUEUE_CAPACITY);
        let budget = super::AudioQueueBudget::new(AUDIO_QUEUE_CAPACITY);
        let dropped = AtomicU64::new(0);
        for _ in 0..AUDIO_QUEUE_CAPACITY / 2 {
            assert!(offer_chunk_pair(
                &tx,
                chunk(1.0),
                chunk(-1.0),
                &dropped,
                &budget
            ));
        }
        assert!(!offer_chunk_pair(
            &tx,
            chunk(1.0),
            chunk(-1.0),
            &dropped,
            &budget
        ));
        assert_eq!(rx.len(), AUDIO_QUEUE_CAPACITY / 2);
        assert_eq!(
            budget.reserved.load(Ordering::Acquire),
            AUDIO_QUEUE_CAPACITY
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn mixed_queue_preserves_lane_capacity_and_releases_on_drop() {
        let (tx, rx) = crossbeam_channel::bounded(3);
        let budget = super::AudioQueueBudget::new(3);
        let dropped = AtomicU64::new(0);
        assert!(offer_chunk_pair(
            &tx,
            chunk(1.0),
            chunk(-1.0),
            &dropped,
            &budget
        ));
        assert!(offer_chunk(&tx, chunk(2.0), &dropped, &budget));
        assert!(!offer_chunk(&tx, chunk(3.0), &dropped, &budget));
        let pair = rx.recv().unwrap();
        let retained = pair.clone();
        drop(pair);
        assert!(!offer_chunk_pair(
            &tx,
            chunk(4.0),
            chunk(-4.0),
            &dropped,
            &budget
        ));
        drop(retained);
        assert!(offer_chunk_pair(
            &tx,
            chunk(4.0),
            chunk(-4.0),
            &dropped,
            &budget
        ));
        drop(rx);
        // Crossbeam retains queued values until its last handle is dropped.
        assert_eq!(budget.reserved.load(Ordering::Acquire), 3);
        assert!(!offer_chunk_pair(
            &tx,
            chunk(5.0),
            chunk(-5.0),
            &dropped,
            &budget
        ));
        drop(tx);
        assert_eq!(budget.reserved.load(Ordering::Acquire), 0);
    }

    #[test]
    fn closing_receiver_wakes_a_tail_waiting_for_weighted_capacity() {
        let budget = super::AudioQueueBudget::new(2);
        let (tx, rx) = crossbeam_channel::bounded(2);
        let receiver = super::AudioReceiver {
            rx,
            budget: Some(std::sync::Arc::clone(&budget)),
        };
        let dropped = AtomicU64::new(0);
        assert!(offer_chunk_pair(
            &tx,
            chunk(1.0),
            chunk(-1.0),
            &dropped,
            &budget
        ));
        let (waiting_tx, waiting_rx) = crossbeam_channel::bounded(1);
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let worker_budget = std::sync::Arc::clone(&budget);
        let worker = std::thread::spawn(move || {
            let mut signal = Some(waiting_tx);
            let result = worker_budget.reserve_tail_with_wait(
                Instant::now() + Duration::from_secs(1),
                || {
                    if let Some(tx) = signal.take() {
                        tx.send(()).unwrap();
                    }
                },
            );
            done_tx.send(result.is_none()).unwrap();
        });
        waiting_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        drop(receiver);
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap()
        );
        worker.join().unwrap();
    }

    #[test]
    fn live_nonconsumer_tail_deadline_is_bounded_without_sleep() {
        let budget = super::AudioQueueBudget::new(1);
        let (tx, rx) = crossbeam_channel::bounded(2);
        let dropped = AtomicU64::new(0);
        assert!(offer_chunk(&tx, chunk(1.0), &dropped, &budget));
        // Inject an already expired deadline: no real-time delay or polling.
        assert!(!super::offer_stop_tail(
            &tx,
            chunk(2.0),
            &dropped,
            &budget,
            Instant::now(),
            || panic!("expired wait")
        ));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        tx.send(super::AudioMessage::EndOfStream { session_id: 1 })
            .unwrap();
        assert_eq!(rx.len(), 2); // Cleanup can proceed to EOS with receiver alive.
        drop(rx);
        drop(tx);
        assert_eq!(budget.reserved.load(Ordering::Acquire), 0);
    }

    #[test]
    fn tail_capacity_resumption_delivers_once_before_eos() {
        let budget = super::AudioQueueBudget::new(1);
        let (tx, rx) = crossbeam_channel::bounded(2);
        let dropped = AtomicU64::new(0);
        assert!(offer_chunk(&tx, chunk(1.0), &dropped, &budget));
        let (waiting_tx, waiting_rx) = crossbeam_channel::bounded(1);
        let worker_budget = std::sync::Arc::clone(&budget);
        let worker = std::thread::spawn(move || {
            let mut signal = Some(waiting_tx);
            let dropped = AtomicU64::new(0);
            assert!(super::offer_stop_tail(
                &tx,
                chunk(2.0),
                &dropped,
                &worker_budget,
                Instant::now() + Duration::from_secs(1),
                || {
                    if let Some(tx) = signal.take() {
                        tx.send(()).unwrap();
                    }
                }
            ));
            assert_eq!(dropped.load(Ordering::Relaxed), 0);
            tx.send(super::AudioMessage::EndOfStream { session_id: 1 })
                .unwrap();
        });
        waiting_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(rx.recv().unwrap()); // Release the reservation after waiter entry.
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            super::AudioMessage::Chunk(tail) => assert_eq!(tail.samples, chunk(2.0).samples),
            super::AudioMessage::DiarizedPair { .. }
            | super::AudioMessage::EndOfStream { .. }
            | super::AudioMessage::SessionFailed { .. } => {
                panic!("tail must precede EOS")
            }
        }
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            super::AudioMessage::EndOfStream { .. }
        ));
        worker.join().unwrap();
        assert_eq!(budget.reserved.load(Ordering::Acquire), 0);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn past_the_cap_chunks_are_dropped_and_counted_and_the_queue_keeps_its_order() {
        let (tx, rx) = crossbeam_channel::bounded(3);
        let dropped = AtomicU64::new(0);
        let budget = super::AudioQueueBudget::new(3);

        let offered: Vec<bool> = (0..5)
            .map(|n| offer_chunk(&tx, chunk(n as f32), &dropped, &budget))
            .collect();

        assert_eq!(offered, vec![true, true, true, false, false]);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        // What was kept is the oldest audio, in order: the start of what
        // the user said is never the part given up.
        let kept: Vec<f32> = rx
            .try_iter()
            .map(|m| match m {
                AudioMessage::Chunk(c) => c.samples[0],
                AudioMessage::DiarizedPair { me, .. } => me[0],
                AudioMessage::EndOfStream { .. } | AudioMessage::SessionFailed { .. } => f32::NAN,
            })
            .collect();
        assert_eq!(kept, vec![0.0, 1.0, 2.0]);
        // Once the engine reads again, audio flows again.
        assert!(offer_chunk(&tx, chunk(9.0), &dropped, &budget));
    }

    /// A full queue drops a diarized tick whole: keeping only its Me half
    /// would shift the Them lane against Me for the rest of the meeting.
    #[test]
    fn a_diarized_tick_is_kept_or_dropped_whole() {
        let (tx, rx) = crossbeam_channel::bounded(3);
        let dropped = AtomicU64::new(0);
        let budget = super::AudioQueueBudget::new(3);

        assert!(offer_chunk_pair(
            &tx,
            chunk(1.0),
            chunk(-1.0),
            &dropped,
            &budget
        ));
        // One slot left: the next pair does not fit, neither half goes in.
        assert!(!offer_chunk_pair(
            &tx,
            chunk(2.0),
            chunk(-2.0),
            &dropped,
            &budget
        ));
        assert_eq!(tx.len(), 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);

        let _ = rx.try_recv();
        assert!(offer_chunk_pair(
            &tx,
            chunk(3.0),
            chunk(-3.0),
            &dropped,
            &budget
        ));
        let kept: Vec<f32> = rx
            .try_iter()
            .map(|m| match m {
                AudioMessage::Chunk(c) => c.samples[0],
                AudioMessage::EndOfStream { .. } | AudioMessage::SessionFailed { .. } => f32::NAN,
                AudioMessage::DiarizedPair { me, .. } => me[0],
            })
            .collect();
        assert_eq!(kept, vec![3.0]);
    }
}
