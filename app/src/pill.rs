//! The floating recording pill — a native NSPanel (SOU-051) shown while any
//! recording (dictation or meeting) is active, giving the user visual feedback
//! even when the main window is hidden.
//!
//! The panel is owned entirely by Swift (`pill_panel.swift`). This module
//! holds the Rust-side state (hold, hidden, position persistence) and drives
//! the Swift layer via the C bridge (`pill_bridge.h`).
//!
//! Key design invariants:
//! - Visibility is driven by `pill::sync` — the single source of truth is the
//!   `AppStateMachine` + the dictation hold + the user's hide preference.
//! - A dictation holds the pill from the shortcut to the paste (SOU-326):
//!   it shows before the machine records (model loading, engine starting)
//!   and stays, without hiding in between, until the text is pasted.
//! - Sizing and positioning are computed inside Swift; Rust never calls
//!   `setFrame:` — it only tells Swift what mode we're in.
//! - The stop button invokes a C callback registered at startup. Dictation
//!   stop is `DictationStopRequested` (stop-only, not a toggle — SOU-044/046);
//!   the main-window controller then runs `stop_transcription` + polish/paste.
//!   Meetings use `MeetingStopRequested`, same path as the tray.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::app_events::{DictationFailure, PillHoldKind};
use crate::db::Database;
use crate::db::dictionary::LearnedAlias;
use crate::i18n::{self, PillStrings};
use crate::native::bridge::{self, NativeAction};
use crate::settings::{AppBranchId, PILL_POSITION_KEY};
use crate::state::AppState;
use crate::state_machine::{AppStateMachine, FailureSource, RecordingKind};

// ---------------------------------------------------------------------------
// FFI (pill_bridge.h / pill_panel.swift)
// ---------------------------------------------------------------------------

/// Recording mode passed to the Swift panel (mirrors `PillMode` in Swift).
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillPanelMode {
    Dictation = 0,
    Meeting = 1,
    Polishing = 2,
    /// The model is loading: a spinner and a sentence, no level bars.
    Loading = 3,
    /// The recording ended, its last words are being transcribed and pasted.
    Finalizing = 4,
    /// One sentence and nothing else: no recording dot, level bars or stop.
    Notice = 5,
    /// A sentence with a button that undoes what it says.
    Learned = 6,
    /// A question with a button that accepts it.
    StyleOffer = 7,
}

type PillStopCallback = unsafe extern "C" fn(recording_mode: i32);

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn pill_typography_register(bytes: *const u8, count: usize, index: i32) -> i32;
    fn pill_panel_create();
    fn pill_panel_set_visible(visible: i32);
    fn pill_panel_set_mode(
        mode: i32,
        title: *const std::ffi::c_char,
        stop_label: *const std::ffi::c_char,
        a11y_label: *const std::ffi::c_char,
    );
    fn pill_panel_set_live_text(text: *const std::ffi::c_char, provisional_utf16: i32);
    fn pill_panel_set_chip(text: *const std::ffi::c_char, a11y_label: *const std::ffi::c_char);
    fn pill_panel_push_rms(level: f32);
    fn pill_panel_restore_origin(x: f64, y: f64);
    fn pill_panel_get_origin(out_x: *mut f64, out_y: *mut f64) -> i32;
    fn pill_panel_set_stop_callback(callback: Option<PillStopCallback>);
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_create() {}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_set_visible(_visible: i32) {}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_set_mode(
    _mode: i32,
    _title: *const std::ffi::c_char,
    _stop_label: *const std::ffi::c_char,
    _a11y_label: *const std::ffi::c_char,
) {
}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_set_live_text(_text: *const std::ffi::c_char, _provisional_utf16: i32) {}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_set_chip(
    _text: *const std::ffi::c_char,
    _a11y_label: *const std::ffi::c_char,
) {
}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_push_rms(_level: f32) {}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_restore_origin(_x: f64, _y: f64) {}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_get_origin(_out_x: *mut f64, _out_y: *mut f64) -> i32 {
    0
}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn pill_panel_set_stop_callback(_callback: Option<PillStopCallback>) {}

// ---------------------------------------------------------------------------
// Module-level state
// ---------------------------------------------------------------------------

/// Everything `sync` decides from, behind one lock that is held across the
/// panel calls it leads to: two threads syncing at once (a transition on a
/// worker, a hold change on another) then reach Swift in the order they
/// were decided. Swift only queues those calls for the main thread, so the
/// lock is never held waiting on it.
static MODEL: Mutex<PillModel> = Mutex::new(PillModel::new());

/// One dictation's claim on the pill (`begin_hold`), from the shortcut to
/// the paste. A later dictation replaces it, so the release of an earlier
/// one, still being polished, cannot hide the pill of the one in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hold {
    id: u64,
    /// `None` once the session the hold waited for records: the machine
    /// shows the pill, and the dictation still owns it for its stop.
    kind: Option<PillHoldKind>,
}

/// How long the user can read and undo what was learned. Only the time the
/// notice is on screen counts, not the time a dictation covers it.
const LEARNED_NOTICE_LASTS: Duration = Duration::from_secs(8);
/// Longer than what only informs: the user has to decide, and is not asked
/// again.
const STYLE_OFFER_LASTS: Duration = Duration::from_secs(12);
/// How long the pill says why a dictation is not listening: the user was
/// about to speak and does not look at it yet.
const FAILURE_LASTS: Duration = Duration::from_secs(5);

/// A style the user may switch on for the app they just dictated in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleOffer {
    pub rule: AppBranchId,
    pub app: String,
    /// The style as the settings name it.
    pub style: String,
}

/// What the pill says on its own, outside a dictation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PillNotice {
    /// An addition to the dictionary.
    Learned(LearnedAlias),
    StyleOffer(StyleOffer),
}

impl PillNotice {
    fn presentation(&self) -> PillPresentation {
        match self {
            Self::Learned(_) => PillPresentation::Learned,
            Self::StyleOffer(_) => PillPresentation::StyleOffer,
        }
    }

    fn lasts(&self) -> Duration {
        match self {
            Self::Learned(_) => LEARNED_NOTICE_LASTS,
            Self::StyleOffer(_) => STYLE_OFFER_LASTS,
        }
    }

    fn fill(&self, text: &str) -> String {
        match self {
            Self::Learned(learned) => i18n::fill(text, &[("term", &learned.term)]),
            Self::StyleOffer(offer) => {
                i18n::fill(text, &[("style", &offer.style), ("app", &offer.app)])
            }
        }
    }
}

/// A notice the user has not seen yet, or is seeing.
#[derive(Debug)]
struct WaitingNotice {
    id: u64,
    notice: PillNotice,
    left: Duration,
}

/// What the pill shows, or would show if the user had not hidden it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PillPresentation {
    Dictation,
    Meeting,
    /// The model loads and capture already runs.
    LoadingListening,
    /// The model loads; capture starts once it has.
    Loading,
    Finalizing,
    Polishing,
    TooShort,
    OriginalKept,
    Failed(DictationFailure),
    /// The first of the waiting notices.
    Learned,
    /// The first of the waiting notices.
    StyleOffer,
}

impl PillPresentation {
    fn mode(self) -> PillPanelMode {
        match self {
            Self::Dictation => PillPanelMode::Dictation,
            Self::Meeting => PillPanelMode::Meeting,
            Self::LoadingListening | Self::Loading => PillPanelMode::Loading,
            Self::Finalizing => PillPanelMode::Finalizing,
            Self::Polishing => PillPanelMode::Polishing,
            Self::TooShort | Self::OriginalKept | Self::Failed(_) => PillPanelMode::Notice,
            Self::Learned => PillPanelMode::Learned,
            Self::StyleOffer => PillPanelMode::StyleOffer,
        }
    }
}

#[derive(Debug)]
struct PillModel {
    hold: Option<Hold>,
    /// The dictation still ending while `hold` says that the next one was too
    /// short. It then has the pill back.
    under_nudge: Option<Hold>,
    last_hold_id: u64,
    /// Last `recording` value observed by `sync`, for its rising edge.
    was_recording: bool,
    /// Whether the previous `sync` left the pill on screen. The panel starts
    /// ordered out, so `false` matches it before the first sync.
    shown: bool,
    /// Said one at a time, whenever no recording or hold needs the pill.
    notices: VecDeque<WaitingNotice>,
    last_notice_id: u64,
    /// Whether the previous `sync` left the first notice on screen.
    notice_shown: bool,
}

impl PillModel {
    const fn new() -> Self {
        Self {
            hold: None,
            under_nudge: None,
            last_hold_id: 0,
            was_recording: false,
            shown: false,
            notices: VecDeque::new(),
            last_notice_id: 0,
            notice_shown: false,
        }
    }

    fn announce(&mut self, notice: PillNotice) -> u64 {
        self.last_notice_id += 1;
        self.notices.push_back(WaitingNotice {
            id: self.last_notice_id,
            left: notice.lasts(),
            notice,
        });
        self.last_notice_id
    }

    /// Counts `elapsed` for the notice on screen. `false` once `id` is over.
    fn age_notice(&mut self, id: u64, elapsed: Duration) -> bool {
        if self.notice_shown
            && let Some(first) = self.notices.front_mut().filter(|first| first.id == id)
        {
            first.left = first.left.saturating_sub(elapsed);
            if first.left.is_zero() {
                self.notices.pop_front();
            }
        }
        self.notices.iter().any(|notice| notice.id == id)
    }

    /// The notice on screen, now that its button was clicked. `clicked` is
    /// what the panel showed then: a click that lands as the queue moves on
    /// must not answer the next notice.
    fn take_notice(&mut self, clicked: PillPanelMode) -> Option<PillNotice> {
        let first = self.notices.front()?;
        if !self.notice_shown || first.notice.presentation().mode() != clicked {
            return None;
        }
        self.notice_shown = false;
        let taken = self.notices.pop_front()?.notice;
        if let PillNotice::Learned(undone) = &taken {
            for waiting in &mut self.notices {
                if let PillNotice::Learned(learned) = &mut waiting.notice {
                    learned.take_over_from(undone);
                }
            }
        }
        Some(taken)
    }

    fn begin_hold(&mut self, kind: PillHoldKind) -> u64 {
        self.last_hold_id += 1;
        let previous = self.hold.replace(Hold {
            id: self.last_hold_id,
            kind: Some(kind),
        });
        self.under_nudge = if kind == PillHoldKind::TooShort {
            self.under_nudge.or(previous)
        } else {
            None
        };
        self.last_hold_id
    }

    /// `false` when `id` no longer owns the pill: a later dictation does.
    fn update_hold(&mut self, id: u64, kind: PillHoldKind) -> bool {
        let held = [&mut self.hold, &mut self.under_nudge];
        match held.into_iter().flatten().find(|hold| hold.id == id) {
            Some(hold) => {
                hold.kind = Some(kind);
                true
            }
            None => false,
        }
    }

    fn end_hold(&mut self, id: u64) -> bool {
        if self.hold.is_some_and(|hold| hold.id == id) {
            self.hold = self.under_nudge.take();
            true
        } else if self.under_nudge.is_some_and(|hold| hold.id == id) {
            self.under_nudge = None;
            true
        } else {
            false
        }
    }

    /// One `sync`: what the pill presents now and what to send to Swift.
    fn step(&mut self, machine: &AppStateMachine, hidden: bool) -> (SyncPlan, PillPresentation) {
        let recording = recording_kind(machine);
        let now_recording = recording.is_some();
        if now_recording && !self.was_recording {
            if recording == Some(Recording::Meeting) {
                // A meeting never holds: whatever is left is stale.
                self.hold = None;
                self.under_nudge = None;
            } else {
                // The session the hold waited for exists: what it said no
                // longer applies, even if that session ends without the
                // dictation releasing it (an abort, the system going to
                // sleep). A hold already past that point (the user stopped
                // while the model was loading) keeps its message.
                for hold in [&mut self.hold, &mut self.under_nudge]
                    .into_iter()
                    .flatten()
                    .filter(|hold| hold.kind.is_some_and(gives_way_to_recording))
                {
                    hold.kind = None;
                }
            }
        }
        self.was_recording = now_recording;

        let dictating = presentation(recording, self.hold.and_then(|hold| hold.kind));
        let notice = self.notices.front().filter(|_| dictating.is_none());
        self.notice_shown = notice.is_some();
        let presentation = dictating.or(notice.map(|waiting| waiting.notice.presentation()));
        // The user hides the pill of recordings; what changes the dictionary
        // on its own is always said, and a style is only ever proposed here.
        let show = presentation.is_some() && (!hidden || self.notice_shown);
        let plan = plan_sync(self.shown, show);
        self.shown = show;
        (plan, presentation.unwrap_or(PillPresentation::Dictation))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recording {
    Dictation,
    Meeting,
}

/// `Stopping` is not recording here: a meeting's pill goes when its stop is
/// asked, and a dictation being stopped is held by its `Finalizing` hold.
fn recording_kind(machine: &AppStateMachine) -> Option<Recording> {
    match machine {
        AppStateMachine::RecordingDictation { .. } => Some(Recording::Dictation),
        AppStateMachine::RecordingMeeting { .. } => Some(Recording::Meeting),
        AppStateMachine::Idle
        | AppStateMachine::Downloading { .. }
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Loading { .. }
        | AppStateMachine::Ready { .. }
        | AppStateMachine::Stopping { .. }
        | AppStateMachine::TranscribingFile { .. }
        | AppStateMachine::Unloading { .. }
        | AppStateMachine::Error { .. } => None,
    }
}

/// Holds that say why the machine does not record.
fn gives_way_to_recording(kind: PillHoldKind) -> bool {
    match kind {
        PillHoldKind::Starting
        | PillHoldKind::LoadingModelListening
        | PillHoldKind::LoadingModel
        | PillHoldKind::Failed(_) => true,
        PillHoldKind::Finalizing
        | PillHoldKind::Polishing
        | PillHoldKind::TooShort
        | PillHoldKind::OriginalKept => false,
    }
}

/// `None`: nothing to show. A hold set once the user stopped wins over a
/// dictation the machine still records (it is set just before the stop).
fn presentation(
    recording: Option<Recording>,
    hold: Option<PillHoldKind>,
) -> Option<PillPresentation> {
    match (recording, hold) {
        (Some(Recording::Meeting), _) => Some(PillPresentation::Meeting),
        (_, Some(PillHoldKind::Finalizing)) => Some(PillPresentation::Finalizing),
        (_, Some(PillHoldKind::Polishing)) => Some(PillPresentation::Polishing),
        (_, Some(PillHoldKind::TooShort)) => Some(PillPresentation::TooShort),
        (_, Some(PillHoldKind::OriginalKept)) => Some(PillPresentation::OriginalKept),
        (Some(Recording::Dictation), _) => Some(PillPresentation::Dictation),
        (None, Some(PillHoldKind::Starting)) => Some(PillPresentation::Dictation),
        (None, Some(PillHoldKind::LoadingModelListening)) => {
            Some(PillPresentation::LoadingListening)
        }
        (None, Some(PillHoldKind::LoadingModel)) => Some(PillPresentation::Loading),
        (None, Some(PillHoldKind::Failed(failure))) => Some(PillPresentation::Failed(failure)),
        (None, None) => None,
    }
}

static PILL_HIDDEN: AtomicBool = AtomicBool::new(false);
/// Whether the pill shows the dictated words or only their count (SOU-039).
static LIVE_ECHO: AtomicBool = AtomicBool::new(true);
static CURRENT_RMS_BITS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0.0f32.to_bits());

/// Restored / last-known origin, kept in Rust so `restore_from_db` is
/// testable without AppKit.
static CUSTOM_ORIGIN: Mutex<Option<(f64, f64)>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// Live-text constants (public — used by commands::transcription)
// ---------------------------------------------------------------------------

/// Minimum spacing between two live-text updates sent to the panel, confirmed
/// and provisional alike: at most about 8 a second, enough to follow speech.
pub const LIVE_TEXT_MIN_INTERVAL: Duration = Duration::from_millis(120);

static LIVE_TEXT: Mutex<LiveTextThrottle> = Mutex::new(LiveTextThrottle::new());

/// What the pill should show once a segment has been taken in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTextUpdate {
    pub text: String,
    /// The word ending `text` that the engine still holds, if it is drawn.
    pub provisional: String,
    /// The confirmed words alone: what the pill falls back to at the end of
    /// the session when it is not already showing exactly that.
    pub confirmed: String,
}

/// Spaces out the updates sent to the panel. The segments of one engine step
/// are staged one after the other and only the last one is a candidate, so a
/// word closing and the next one opening in the same step count once and
/// the pill gets the newer of the two. An update that came too soon is not
/// sent later by itself: its confirmed words wait for the next update or for
/// [`flush_live_text`], which is how the last words of a dictation reach
/// the pill.
#[derive(Debug)]
pub(crate) struct LiveTextThrottle {
    last_emit: Option<Instant>,
    pending: Option<String>,
    staged: Option<LiveTextUpdate>,
}

impl LiveTextThrottle {
    pub(crate) const fn new() -> Self {
        Self {
            last_emit: None,
            pending: None,
            staged: None,
        }
    }

    pub(crate) fn stage(&mut self, update: LiveTextUpdate) {
        self.staged = Some(update);
    }

    /// The end of an engine step: the update to send now, if any.
    pub(crate) fn commit(&mut self, now: Instant) -> Option<LiveTextUpdate> {
        let update = self.staged.take()?;
        if should_emit_live_text(self.last_emit, now, LIVE_TEXT_MIN_INTERVAL) {
            self.last_emit = Some(now);
            self.pending = (update.text != update.confirmed).then(|| update.confirmed.clone());
            Some(update)
        } else {
            self.pending = Some(update.confirmed);
            None
        }
    }

    pub(crate) fn flush(&mut self) -> Option<String> {
        let pending = self.pending.take();
        self.staged
            .take()
            .map(|update| update.confirmed)
            .or(pending)
    }
}

/// Tail length (characters) sent to the pill.
pub const LIVE_TEXT_MAX_CHARS: usize = 360;

// ---------------------------------------------------------------------------
// Initialisation
// ---------------------------------------------------------------------------

/// Create the native panel and install the stop callback.
/// Must be called during startup (main thread).
pub fn create_panel(state: &Arc<AppState>) {
    register_fonts().expect("Inter HUD font registration failed");
    // SAFETY: Swift hops to the main thread internally.
    unsafe { pill_panel_create() };
    install_stop_callback(Arc::clone(state));
}

/// Embed/register in this process only; Swift retains these exact CGFonts.
/// Must run before any panel can draw or measure text. Also used by the
/// isolated native typography fixture, which never opens the user's DB.
pub fn register_fonts() -> Result<(), String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    for (index, asset) in souffle_typography::FONTS.iter().enumerate() {
        // SAFETY: immutable embedded bytes remain valid for the process;
        // Swift copies them into a CGDataProvider before this returns.
        let status = unsafe {
            pill_typography_register(asset.bytes.as_ptr(), asset.bytes.len(), index as i32)
        };
        if status != 0 {
            return Err(format!(
                "{}: process registration failed ({status})",
                asset.file
            ));
        }
    }
    Ok(())
}

fn install_stop_callback(state: Arc<AppState>) {
    STOP_STATE.set(std::sync::Mutex::new(Some(state))).ok();

    unsafe extern "C" fn on_stop(recording_mode: i32) {
        let state = {
            let Some(guard) = STOP_STATE.get() else {
                return;
            };
            let Ok(guard) = guard.lock() else {
                return;
            };
            let Some(state) = guard.as_ref() else {
                return;
            };
            Arc::clone(state)
        };

        for notice in [PillPanelMode::Learned, PillPanelMode::StyleOffer] {
            if recording_mode == notice as i32 {
                answer_notice(state, notice);
                return;
            }
        }

        let Ok(machine) = state.current_machine_state() else {
            return;
        };
        // Trust the machine, not Swift's latched mode. A stale dictation
        // mode during a meeting made HUD Stop a no-op (logs: session 8
        // died without ever seeing stop_meeting_recording).
        match hud_stop_target(&machine) {
            Some(HudStopTarget::Meeting) => {
                tracing::info!("HUD stop routed to meeting");
                bridge::dispatch(NativeAction::StopMeeting);
            }
            Some(HudStopTarget::Dictation) => {
                tracing::info!("HUD stop routed to dictation");
                bridge::dispatch(NativeAction::StopDictation);
            }
            None => {
                tracing::info!("HUD stop ignored (not recording)");
            }
        }
    }

    // SAFETY: `on_stop` is a plain C function pointer; Swift may call it
    // from the main thread. `Arc<AppState>` is Send + Sync.
    unsafe { pill_panel_set_stop_callback(Some(on_stop)) };
}

/// The button of the notice on screen. Swift calls on the main thread, which
/// must not wait for the database.
fn answer_notice(state: Arc<AppState>, clicked: PillPanelMode) {
    crate::async_runtime::spawn_blocking(move || {
        let Some(notice) = model().take_notice(clicked) else {
            return;
        };
        match state.current_machine_state() {
            Ok(machine) => sync(&state, &machine),
            Err(e) => warn!("The pill keeps an answered notice: {e}"),
        }
        match notice {
            PillNotice::Learned(learned) => {
                if let Err(e) = crate::commands::undo_learned_alias(state, &learned) {
                    warn!("Failed to undo a learned correction: {e}");
                }
            }
            // The window owns the settings: it saves the rule in order with
            // its own edits and refreshes an open Settings page.
            PillNotice::StyleOffer(offer) => {
                bridge::dispatch(NativeAction::EnableAppRule(offer.rule));
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudStopTarget {
    Meeting,
    Dictation,
}

fn hud_stop_target(machine: &AppStateMachine) -> Option<HudStopTarget> {
    match machine {
        AppStateMachine::RecordingMeeting { .. }
        | AppStateMachine::Stopping {
            was_recording: RecordingKind::Meeting { .. },
            ..
        } => Some(HudStopTarget::Meeting),
        AppStateMachine::RecordingDictation { .. }
        | AppStateMachine::Stopping {
            was_recording: RecordingKind::Dictation,
            ..
        } => Some(HudStopTarget::Dictation),
        AppStateMachine::Idle
        | AppStateMachine::Downloading { .. }
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Loading { .. }
        | AppStateMachine::Ready { .. }
        | AppStateMachine::TranscribingFile { .. }
        | AppStateMachine::Unloading { .. }
        | AppStateMachine::Error { .. } => None,
    }
}

static STOP_STATE: std::sync::OnceLock<std::sync::Mutex<Option<Arc<AppState>>>> =
    std::sync::OnceLock::new();

// ---------------------------------------------------------------------------
// Visibility helpers
// ---------------------------------------------------------------------------

pub fn set_hidden(hidden: bool) {
    PILL_HIDDEN.store(hidden, Ordering::SeqCst);
}

pub fn is_hidden() -> bool {
    PILL_HIDDEN.load(Ordering::SeqCst)
}

fn store_custom_origin(origin: Option<(f64, f64)>) {
    if let Ok(mut guard) = CUSTOM_ORIGIN.lock() {
        *guard = origin;
    }
}

fn custom_origin() -> Option<(f64, f64)> {
    CUSTOM_ORIGIN.lock().ok().and_then(|guard| *guard)
}

fn failure_text(failure: DictationFailure, strings: &PillStrings) -> &'static str {
    match failure {
        DictationFailure::ModelMissing => strings.model_missing,
        DictationFailure::ModelNotReady => strings.model_not_ready,
        DictationFailure::ModelFailed => strings.model_failed,
        DictationFailure::FileTranscribing => strings.file_transcribing,
        DictationFailure::MicrophoneDenied => strings.microphone_denied,
        DictationFailure::MicrophoneUnavailable => strings.microphone_unavailable,
        DictationFailure::Unknown => strings.dictation_failed,
    }
}

fn title(presentation: PillPresentation, strings: &PillStrings) -> &'static str {
    match presentation {
        PillPresentation::Dictation => strings.dictating,
        PillPresentation::Meeting => "",
        PillPresentation::LoadingListening => strings.loading_listening,
        PillPresentation::Loading => strings.loading,
        PillPresentation::Finalizing => strings.finalizing,
        PillPresentation::Polishing => strings.reformulating,
        PillPresentation::TooShort => strings.too_short,
        PillPresentation::OriginalKept => strings.original_kept,
        PillPresentation::Failed(failure) => failure_text(failure, strings),
        PillPresentation::Learned => strings.learned,
        PillPresentation::StyleOffer => strings.style_offer,
    }
}

fn a11y_label(presentation: PillPresentation, strings: &PillStrings) -> &'static str {
    match presentation {
        PillPresentation::Dictation => strings.dictating_a11y,
        PillPresentation::Meeting => strings.meeting_a11y,
        PillPresentation::LoadingListening => strings.loading_listening,
        PillPresentation::Loading => strings.loading_a11y,
        PillPresentation::Finalizing => strings.finalizing_a11y,
        PillPresentation::Polishing => strings.reformulating_a11y,
        PillPresentation::TooShort => strings.too_short_a11y,
        PillPresentation::OriginalKept => strings.original_kept_a11y,
        PillPresentation::Failed(failure) => failure_text(failure, strings),
        PillPresentation::Learned => strings.learned,
        PillPresentation::StyleOffer => strings.style_offer,
    }
}

fn to_cstring(s: &str) -> Option<std::ffi::CString> {
    std::ffi::CString::new(s).ok()
}

/// `notice` fills the sentence of the presentations that say one.
fn apply_presentation(
    presentation: PillPresentation,
    notice: Option<&PillNotice>,
    strings: &PillStrings,
) {
    let filled = |text: &str| match notice {
        Some(notice) => to_cstring(&notice.fill(text)),
        None => to_cstring(text),
    };
    let Some(title) = filled(title(presentation, strings)) else {
        return;
    };
    let button = match presentation {
        PillPresentation::Learned => strings.undo,
        PillPresentation::StyleOffer => strings.use_style,
        PillPresentation::Dictation
        | PillPresentation::Meeting
        | PillPresentation::LoadingListening
        | PillPresentation::Loading
        | PillPresentation::Finalizing
        | PillPresentation::Polishing
        | PillPresentation::TooShort
        | PillPresentation::OriginalKept
        | PillPresentation::Failed(_) => strings.stop_recording,
    };
    let Some(button) = to_cstring(button) else {
        return;
    };
    let Some(a11y) = filled(a11y_label(presentation, strings)) else {
        return;
    };
    unsafe {
        pill_panel_set_mode(
            presentation.mode() as i32,
            title.as_ptr(),
            button.as_ptr(),
            a11y.as_ptr(),
        );
    }
    let chip = shortcut_chip(presentation, unix_now());
    let Some(text) = to_cstring(&chip) else {
        return;
    };
    let Some(chip_a11y) = to_cstring(&chip_a11y_label(&chip, strings)) else {
        return;
    };
    unsafe { pill_panel_set_chip(text.as_ptr(), chip_a11y.as_ptr()) };
}

// ---------------------------------------------------------------------------
// Shortcut chip
// ---------------------------------------------------------------------------

/// How long the pill reminds the user of the push-to-talk key after it was
/// set or changed.
const SHORTCUT_CHIP_LIFETIME_SECS: i64 = 7 * 24 * 60 * 60;

#[derive(Debug)]
struct ShortcutChip {
    label: String,
    changed_at: Option<i64>,
}

static SHORTCUT_CHIP: Mutex<ShortcutChip> = Mutex::new(ShortcutChip {
    label: String::new(),
    changed_at: None,
});

fn shortcut_chip_state() -> std::sync::MutexGuard<'static, ShortcutChip> {
    SHORTCUT_CHIP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The push-to-talk key as the user reads it, empty when none is bound.
pub fn set_shortcut_chip_label(label: String) {
    shortcut_chip_state().label = label;
}

/// When the push-to-talk key was last set (Unix seconds), `None` when that
/// was never recorded.
pub fn set_shortcut_changed_at(changed_at: Option<i64>) {
    shortcut_chip_state().changed_at = changed_at;
}

fn shortcut_chip_visible(changed_at: Option<i64>, now: i64) -> bool {
    changed_at
        .is_some_and(|changed_at| now.saturating_sub(changed_at) < SHORTCUT_CHIP_LIFETIME_SECS)
}

/// The chip shown next to the dictation title, empty for no chip.
fn shortcut_chip(presentation: PillPresentation, now: i64) -> String {
    let chip = shortcut_chip_state();
    if presentation == PillPresentation::Dictation
        && !chip.label.is_empty()
        && shortcut_chip_visible(chip.changed_at, now)
    {
        chip.label.clone()
    } else {
        String::new()
    }
}

fn chip_a11y_label(chip: &str, strings: &PillStrings) -> String {
    if chip.is_empty() {
        String::new()
    } else {
        i18n::fill(strings.shortcut_a11y, &[("key", &chip)])
    }
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

// ---------------------------------------------------------------------------
// Public hold API
// ---------------------------------------------------------------------------

fn model() -> std::sync::MutexGuard<'static, PillModel> {
    MODEL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Claim the pill for a dictation that is starting. Returns the id its
/// later [`update_hold`] and [`end_hold`] calls must pass. Callers follow
/// each of the three with [`sync`].
pub fn begin_hold(kind: PillHoldKind) -> u64 {
    model().begin_hold(kind)
}

pub fn update_hold(id: u64, kind: PillHoldKind) {
    model().update_hold(id, kind);
}

/// Safe to call for a hold that is already gone.
pub fn end_hold(id: u64) {
    model().end_hold(id);
}

/// Claims the pill to say why a dictation is not listening, until it was on
/// screen long enough to be read or a later dictation claims it. Follow with
/// [`sync`].
pub fn hold_failure(state: &Arc<AppState>, failure: DictationFailure) {
    let id = begin_hold(PillHoldKind::Failed(failure));
    let state = Arc::clone(state);
    crate::async_runtime::spawn(async move {
        tokio::time::sleep(FAILURE_LASTS).await;
        end_hold(id);
        match state.current_machine_state() {
            Ok(machine) => sync(&state, &machine),
            Err(e) => warn!("The pill keeps a failed dictation: {e}"),
        }
    });
}

/// Why the dictation `machine` records ends without the user, when its
/// `source` fails. One being stopped or cancelled no longer listens.
pub fn lost_dictation(
    machine: &AppStateMachine,
    source: FailureSource,
) -> Option<DictationFailure> {
    match (recording_kind(machine)?, source) {
        (Recording::Dictation, FailureSource::AudioCapture) => {
            Some(DictationFailure::MicrophoneUnavailable)
        }
        (Recording::Dictation, FailureSource::Model) => Some(DictationFailure::ModelFailed),
        (Recording::Meeting, _) => None,
    }
}

/// Queues what the pill has to say. Follow with [`sync`], then call
/// [`age_notice`] with the returned id until it answers `false`.
pub fn announce(notice: PillNotice) -> u64 {
    model().announce(notice)
}

pub fn age_notice(id: u64, elapsed: Duration) -> bool {
    model().age_notice(id, elapsed)
}

// ---------------------------------------------------------------------------
// Main sync entry point
// ---------------------------------------------------------------------------

/// Show/hide the pill and update mode. Called on every state transition.
pub fn sync(state: &AppState, machine: &AppStateMachine) {
    let mut model = model();
    let (plan, presentation) = model.step(machine, is_hidden());

    if plan.apply_mode {
        let notice = model.notices.front().map(|waiting| &waiting.notice);
        apply_presentation(presentation, notice, &i18n::current().strings().pill);
    }

    if plan.reset_on_hide {
        persist_position(state);
        if let Some(empty) = to_cstring("") {
            unsafe { pill_panel_set_live_text(empty.as_ptr(), 0) };
        }
    }

    if let Some(visible) = plan.set_visible {
        unsafe { pill_panel_set_visible(i32::from(visible)) };
    }
}

/// What one `sync` sends to the Swift panel (SOU-280). A hidden HUD gets
/// no mode push (that re-armed its animations), and an idle transition
/// while it stays hidden makes no FFI call at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyncPlan {
    /// Push title/labels/mode: only while the pill is shown.
    apply_mode: bool,
    /// Save the position the user dragged it to and clear the live text:
    /// only when the pill goes from shown to hidden.
    reset_on_hide: bool,
    /// Order the panel in or out: only when visibility changes.
    set_visible: Option<bool>,
}

fn plan_sync(was_shown: bool, show: bool) -> SyncPlan {
    SyncPlan {
        apply_mode: show,
        reset_on_hide: was_shown && !show,
        set_visible: (was_shown != show).then_some(show),
    }
}

// ---------------------------------------------------------------------------
// Live text / RMS API
// ---------------------------------------------------------------------------

/// Push a new live-text tail to the Swift panel. Thread-safe; Swift hops
/// to the main thread internally.
pub fn push_live_text(text: &str) {
    push_live_text_with_provisional(text, "");
}

/// Like [`push_live_text`], where `text` ends with `provisional`: a word the
/// engine is still holding, drawn dimmed instead of left out, so the user
/// sees it was heard before it is confirmed.
pub fn push_live_text_with_provisional(text: &str, provisional: &str) {
    let Some(cstr) = to_cstring(text) else {
        return;
    };
    unsafe { pill_panel_set_live_text(cstr.as_ptr(), provisional_utf16_len(text, provisional)) };
}

/// How many UTF-16 units at the end of `text` are `provisional` (what
/// `NSString` counts). Zero when `text` does not end with it, e.g. after
/// the tail was cut inside the provisional word.
fn provisional_utf16_len(text: &str, provisional: &str) -> i32 {
    let provisional = provisional.trim();
    if provisional.is_empty() {
        return 0;
    }
    let trimmed = text.trim_end();
    if !trimmed.ends_with(provisional) {
        return 0;
    }
    let trailing = text.len() - trimmed.len();
    let units =
        provisional.encode_utf16().count() + text[text.len() - trailing..].encode_utf16().count();
    i32::try_from(units).unwrap_or(i32::MAX)
}

/// The pill's text after one more segment. Nothing is sent before
/// [`commit_live_text`].
pub fn stage_live_text(update: LiveTextUpdate) {
    if let Ok(mut throttle) = LIVE_TEXT.lock() {
        throttle.stage(update);
    }
}

/// The engine step is over: send the last staged update, unless the previous
/// one was sent less than [`LIVE_TEXT_MIN_INTERVAL`] ago.
pub fn commit_live_text() {
    let due = LIVE_TEXT
        .lock()
        .ok()
        .and_then(|mut throttle| throttle.commit(Instant::now()));
    if let Some(update) = due {
        push_live_text_with_provisional(&update.text, &update.provisional);
    }
}

/// The session is over. While the pill is still up (a dictation holds it
/// until its paste), send the confirmed words the throttle held back, so the
/// last words show. Otherwise clear the panel: segments of the final pass
/// reached it after it hid, and it would show them the next time it appears.
pub fn flush_live_text() {
    let pending = LIVE_TEXT
        .lock()
        .ok()
        .and_then(|mut throttle| throttle.flush());
    if !model().shown {
        push_live_text("");
    } else if let Some(text) = pending {
        push_live_text(&text);
    }
}

/// A new dictation starts: nothing of the previous one is left to show.
pub fn reset_live_text() {
    if let Ok(mut throttle) = LIVE_TEXT.lock() {
        *throttle = LiveTextThrottle::new();
    }
    push_live_text("");
}

/// Push a new RMS level (0.0–1.0) for the waveform animation.
pub fn push_rms(level: f32) {
    CURRENT_RMS_BITS.store(level.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    unsafe { pill_panel_push_rms(level) };
}

pub fn set_live_echo(echo: bool) {
    LIVE_ECHO.store(echo, Ordering::Relaxed);
}

/// Whether the pill may show the dictated words. Off, only their count
/// crosses the bridge.
pub fn live_echo() -> bool {
    LIVE_ECHO.load(Ordering::Relaxed)
}

/// The dictation as the pill shows it: its last words, or only their count
/// when `echo` is off.
pub fn hud_live_text(text: &str, echo: bool) -> String {
    live_text_for(text, echo, &i18n::current().strings().pill)
}

fn live_text_for(text: &str, echo: bool, strings: &PillStrings) -> String {
    if echo {
        live_text_tail(text, LIVE_TEXT_MAX_CHARS)
    } else {
        strings.words.text(text.split_whitespace().count())
    }
}

/// Latest normalized capture level for the in-process Slint window.
pub fn current_rms() -> f32 {
    f32::from_bits(CURRENT_RMS_BITS.load(Ordering::Relaxed))
}

/// Whether enough time has passed since the last live-text emission.
pub fn should_emit_live_text(
    last_emit: Option<Instant>,
    now: Instant,
    min_interval: Duration,
) -> bool {
    match last_emit {
        None => true,
        Some(last) => now.duration_since(last) >= min_interval,
    }
}

/// Last `max_chars` characters of `text` (UTF-8-safe).
pub fn live_text_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    text.chars().skip(total - max_chars).collect()
}

// ---------------------------------------------------------------------------
// Position persistence
// ---------------------------------------------------------------------------

pub(crate) fn restore_from_db(db: &Database, hidden: bool, echo: bool) {
    set_hidden(hidden);
    set_live_echo(echo);
    match crate::settings::push_to_talk_changed_at(db) {
        Ok(changed_at) => set_shortcut_changed_at(changed_at),
        Err(e) => warn!("Failed to load the push-to-talk change date: {e}"),
    }
    match db.get_setting(PILL_POSITION_KEY) {
        Ok(Some(raw)) => {
            if let Ok((x, y)) = serde_json::from_str::<(f64, f64)>(&raw) {
                store_custom_origin(Some((x, y)));
                unsafe { pill_panel_restore_origin(x, y) };
            }
        }
        Ok(None) => {}
        Err(e) => warn!("Failed to load pill position: {e}"),
    }
}

/// Whether the panel moved since the origin last stored (SOU-285): hiding
/// the HUD without dragging it must not rewrite the same row (and fsync the
/// WAL) on every transition.
fn origin_changed(stored: Option<(f64, f64)>, current: (f64, f64)) -> bool {
    stored != Some(current)
}

fn persist_position(state: &AppState) {
    let mut x: f64 = 0.0;
    let mut y: f64 = 0.0;
    let has_origin = unsafe { pill_panel_get_origin(&mut x, &mut y) } != 0;
    if !has_origin {
        return;
    }
    if !origin_changed(custom_origin(), (x, y)) {
        return;
    }
    store_custom_origin(Some((x, y)));

    match serde_json::to_string(&(x, y)) {
        Ok(raw) => {
            if let Err(e) = state.db.set_setting(PILL_POSITION_KEY, &raw) {
                warn!("Failed to persist pill position: {e}");
            }
        }
        Err(e) => warn!("Failed to serialize pill position: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::UiLocale;

    /// The hidden flag and the stored origin are process-global and tests
    /// run in parallel: the test that sets them takes this guard.
    fn globals_test_guard() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn profile() -> crate::engine::TranscriptionProfile {
        crate::engine::TranscriptionProfile::default()
    }

    fn downloaded() -> AppStateMachine {
        AppStateMachine::Downloaded { profile: profile() }
    }

    fn loading() -> AppStateMachine {
        AppStateMachine::Loading { profile: profile() }
    }

    fn ready() -> AppStateMachine {
        AppStateMachine::Ready { profile: profile() }
    }

    fn dictating() -> AppStateMachine {
        AppStateMachine::RecordingDictation {
            profile: profile(),
            session_id: 1,
        }
    }

    fn stopping() -> AppStateMachine {
        AppStateMachine::Stopping {
            profile: profile(),
            was_recording: RecordingKind::Dictation,
        }
    }

    fn in_meeting() -> AppStateMachine {
        AppStateMachine::RecordingMeeting {
            profile: profile(),
            session_id: 2,
            meeting_id: "m1".into(),
        }
    }

    /// A pill model plus what the panel was told, as the user would see it:
    /// `Some(presentation)` while it is on screen, `None` while it is not.
    struct Hud {
        model: PillModel,
        on_screen: bool,
        presenting: PillPresentation,
        seen: Vec<Option<PillPresentation>>,
    }

    impl Hud {
        fn new() -> Self {
            Self {
                model: PillModel::new(),
                on_screen: false,
                presenting: PillPresentation::Dictation,
                seen: Vec::new(),
            }
        }

        fn sync(&mut self, machine: &AppStateMachine) {
            let (plan, presentation) = self.model.step(machine, false);
            if plan.apply_mode {
                self.presenting = presentation;
            }
            if let Some(visible) = plan.set_visible {
                self.on_screen = visible;
            }
            let now = self.on_screen.then_some(self.presenting);
            if self.seen.last() != Some(&now) {
                self.seen.push(now);
            }
        }

        fn begin(&mut self, kind: PillHoldKind, machine: &AppStateMachine) -> u64 {
            let id = self.model.begin_hold(kind);
            self.sync(machine);
            id
        }

        fn update(&mut self, id: u64, kind: PillHoldKind, machine: &AppStateMachine) {
            self.model.update_hold(id, kind);
            self.sync(machine);
        }

        fn end(&mut self, id: u64, machine: &AppStateMachine) {
            self.model.end_hold(id);
            self.sync(machine);
        }

        /// The pill never left the screen between its first appearance and
        /// its last: it was not hidden and shown again.
        fn assert_shown_once(&self) {
            let appearances = self
                .seen
                .iter()
                .zip(std::iter::once(&None).chain(self.seen.iter()))
                .filter(|(now, before)| now.is_some() && before.is_none())
                .count();
            assert_eq!(appearances, 1, "pill sequence: {:?}", self.seen);
        }
    }

    use PillPresentation as P;

    #[test]
    fn a_dictation_on_a_loaded_model_shows_one_pill_from_the_shortcut_to_the_paste() {
        let mut hud = Hud::new();
        hud.sync(&ready());
        assert_eq!(hud.seen, vec![None]);

        let hold = hud.begin(PillHoldKind::Starting, &ready());
        hud.sync(&dictating());
        hud.update(hold, PillHoldKind::Finalizing, &dictating());
        hud.sync(&stopping());
        hud.sync(&ready());
        hud.end(hold, &ready());

        assert_eq!(
            hud.seen,
            vec![None, Some(P::Dictation), Some(P::Finalizing), None]
        );
        hud.assert_shown_once();
    }

    #[test]
    fn a_dictation_on_an_unloaded_model_shows_the_loading_pill_at_once() {
        let mut hud = Hud::new();
        hud.sync(&downloaded());

        let hold = hud.begin(PillHoldKind::LoadingModelListening, &downloaded());
        assert_eq!(
            hud.seen.last(),
            Some(&Some(P::LoadingListening)),
            "shown on the shortcut, before the load even starts"
        );
        hud.sync(&loading());
        hud.sync(&ready());
        hud.sync(&dictating());
        hud.update(hold, PillHoldKind::Finalizing, &dictating());
        hud.sync(&stopping());
        hud.sync(&ready());
        hud.update(hold, PillHoldKind::Polishing, &ready());
        hud.end(hold, &ready());

        assert_eq!(
            hud.seen,
            vec![
                None,
                Some(P::LoadingListening),
                Some(P::Dictation),
                Some(P::Finalizing),
                Some(P::Polishing),
                None
            ]
        );
        hud.assert_shown_once();
    }

    #[test]
    fn a_stop_during_the_load_keeps_the_pill_up_until_the_paste() {
        let mut hud = Hud::new();
        hud.sync(&downloaded());

        let hold = hud.begin(PillHoldKind::LoadingModelListening, &downloaded());
        hud.sync(&loading());
        // Push-to-talk released while the model loads.
        hud.update(hold, PillHoldKind::Finalizing, &loading());
        hud.sync(&ready());
        // The session starts only to transcribe what was captured: the
        // rising edge must not take the hold away.
        hud.sync(&dictating());
        hud.sync(&stopping());
        hud.sync(&ready());
        hud.end(hold, &ready());

        assert_eq!(
            hud.seen,
            vec![None, Some(P::LoadingListening), Some(P::Finalizing), None]
        );
        hud.assert_shown_once();
    }

    #[test]
    fn a_model_whose_requirements_are_unknown_does_not_invite_to_speak() {
        let mut hud = Hud::new();
        hud.begin(PillHoldKind::LoadingModel, &downloaded());
        assert_eq!(hud.seen, vec![Some(P::Loading)]);
        assert_eq!(
            title(P::Loading, &UiLocale::Fr.strings().pill),
            "Chargement du modèle…"
        );
        assert_eq!(P::Loading.mode(), P::LoadingListening.mode());
    }

    #[test]
    fn a_failed_start_and_a_cancel_hide_the_pill() {
        let mut hud = Hud::new();
        let hold = hud.begin(PillHoldKind::LoadingModel, &downloaded());
        hud.sync(&loading());
        hud.end(hold, &downloaded());
        assert_eq!(hud.seen, vec![Some(P::Loading), None]);

        // Escape during the dictation: no hold is taken, the machine alone
        // decides, as before.
        let mut hud = Hud::new();
        let hold = hud.begin(PillHoldKind::Starting, &ready());
        hud.sync(&dictating());
        hud.sync(&stopping());
        hud.end(hold, &stopping());
        hud.sync(&ready());
        assert_eq!(hud.seen, vec![Some(P::Dictation), None]);
    }

    #[test]
    fn a_dictation_that_ends_without_its_stop_leaves_no_pill_behind() {
        // The session aborts (microphone lost) or the system goes to sleep:
        // the dictation never reaches its stop, so nothing releases the
        // hold. What it said before the recording must not come back.
        let mut hud = Hud::new();
        hud.begin(PillHoldKind::LoadingModelListening, &downloaded());
        hud.sync(&loading());
        hud.sync(&ready());
        hud.sync(&dictating());
        hud.sync(&AppStateMachine::Error {
            source: crate::state_machine::FailureSource::AudioCapture,
            message: "microphone lost".into(),
            recovery: crate::state_machine::ErrorRecovery::RetryFromReady { profile: profile() },
        });
        hud.sync(&ready());
        assert_eq!(
            hud.seen,
            vec![Some(P::LoadingListening), Some(P::Dictation), None]
        );
    }

    #[test]
    fn the_release_of_an_earlier_dictation_cannot_hide_the_next_one() {
        let mut hud = Hud::new();
        let first = hud.begin(PillHoldKind::Starting, &ready());
        hud.sync(&dictating());
        hud.update(first, PillHoldKind::Finalizing, &dictating());
        hud.sync(&stopping());
        hud.sync(&ready());
        hud.update(first, PillHoldKind::Polishing, &ready());

        // The next dictation starts while the first is still being polished.
        let second = hud.begin(PillHoldKind::LoadingModelListening, &ready());
        hud.end(first, &ready());
        assert_eq!(
            hud.seen.last(),
            Some(&Some(P::LoadingListening)),
            "the first dictation's paste must not hide the second's pill"
        );
        hud.update(first, PillHoldKind::Polishing, &ready());
        assert_eq!(hud.seen.last(), Some(&Some(P::LoadingListening)));
        hud.end(second, &ready());
        assert_eq!(hud.seen.last(), Some(&None));
    }

    /// SOU-389 AC2, SOU-326: a hold released before its dictation could start
    /// is said over the one still ending, which then has the pill back.
    #[test]
    fn a_nudge_gives_the_pill_back_to_the_dictation_that_still_ends() {
        let mut hud = Hud::new();
        let ending = hud.begin(PillHoldKind::Starting, &ready());
        hud.sync(&dictating());
        hud.update(ending, PillHoldKind::Finalizing, &dictating());
        hud.sync(&stopping());

        let first = hud.begin(PillHoldKind::TooShort, &stopping());
        let second = hud.begin(PillHoldKind::TooShort, &stopping());
        hud.update(ending, PillHoldKind::Polishing, &ready());
        hud.end(first, &ready());
        assert_eq!(hud.presenting, P::TooShort);
        hud.end(second, &ready());
        assert_eq!(hud.seen.last(), Some(&Some(P::Polishing)));
        hud.update(ending, PillHoldKind::OriginalKept, &ready());
        assert_eq!(hud.presenting, P::OriginalKept);
        hud.end(ending, &ready());
        assert!(!hud.on_screen);
        hud.assert_shown_once();
    }

    /// What a nudge covers does not come back once it is over, nor once
    /// something else has the pill.
    #[test]
    fn a_nudge_does_not_bring_back_a_dictation_that_has_ended() {
        let hidden_after = |meanwhile: fn(&mut Hud, u64)| {
            let mut hud = Hud::new();
            let covered = hud.begin(PillHoldKind::Starting, &ready());
            let nudge = hud.begin(PillHoldKind::TooShort, &ready());
            meanwhile(&mut hud, covered);
            hud.end(nudge, &ready());
            assert!(!hud.on_screen);
        };
        hidden_after(|hud, covered| hud.end(covered, &ready()));
        hidden_after(|hud, _| hud.sync(&dictating()));
        hidden_after(|hud, _| hud.sync(&in_meeting()));
        hidden_after(|hud, _| {
            let later = hud.begin(PillHoldKind::Starting, &ready());
            hud.end(later, &ready());
        });
    }

    #[test]
    fn a_meeting_drops_a_leftover_hold_and_hides_when_its_stop_is_asked() {
        let mut hud = Hud::new();
        hud.begin(PillHoldKind::Polishing, &ready());
        hud.sync(&in_meeting());
        hud.sync(&AppStateMachine::Stopping {
            profile: profile(),
            was_recording: RecordingKind::Meeting {
                meeting_id: "m1".into(),
            },
        });
        assert_eq!(
            hud.seen,
            vec![Some(P::Polishing), Some(P::Meeting), None],
            "a hold whose release was lost cannot outlive the next meeting"
        );
    }

    #[test]
    fn the_hide_option_wins_even_while_recording_or_held() {
        let mut model = PillModel::new();
        model.begin_hold(PillHoldKind::Finalizing);
        let (plan, _) = model.step(&dictating(), true);
        assert_eq!(plan, plan_sync(false, false));
    }

    fn confirmed(text: &str) -> LiveTextUpdate {
        LiveTextUpdate {
            text: text.into(),
            provisional: String::new(),
            confirmed: text.into(),
        }
    }

    fn preview(confirmed: &str, word: &str) -> LiveTextUpdate {
        LiveTextUpdate {
            text: format!("{confirmed} {word}").trim().to_string(),
            provisional: word.into(),
            confirmed: confirmed.into(),
        }
    }

    /// One engine step that only closes a word.
    fn offer(throttle: &mut LiveTextThrottle, text: &str, now: Instant) -> Option<String> {
        throttle.stage(confirmed(text));
        throttle.commit(now).map(|update| update.text)
    }

    #[test]
    fn the_last_confirmed_words_are_kept_for_the_flush() {
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        assert_eq!(offer(&mut throttle, "one", t0), Some("one".into()));
        assert_eq!(
            offer(&mut throttle, "one two", t0 + Duration::from_millis(10)),
            None
        );
        assert_eq!(
            offer(
                &mut throttle,
                "one two three",
                t0 + Duration::from_millis(20)
            ),
            None,
            "the final pass delivers its segments within a few milliseconds"
        );
        assert_eq!(throttle.flush(), Some("one two three".into()));
        assert_eq!(throttle.flush(), None, "nothing is sent twice");

        assert_eq!(
            offer(&mut throttle, "later", t0 + LIVE_TEXT_MIN_INTERVAL),
            Some("later".into())
        );
        assert_eq!(throttle.flush(), None, "what was sent is not pending");
    }

    #[test]
    fn the_first_update_of_a_session_is_sent_at_once() {
        let mut throttle = LiveTextThrottle::new();
        throttle.stage(preview("", "hello"));
        assert_eq!(throttle.commit(Instant::now()), Some(preview("", "hello")));
    }

    #[test]
    fn five_provisional_words_within_50_ms_send_once() {
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        let sent = (0..5u32)
            .filter(|i| {
                throttle.stage(preview("so far", "word"));
                throttle
                    .commit(t0 + Duration::from_millis(10) * *i)
                    .is_some()
            })
            .count();
        assert_eq!(sent, 1);
    }

    #[test]
    fn provisional_and_confirmed_updates_share_one_interval() {
        // SOU-084: 2 s of engine steps every 20 ms, alternating a word that
        // closes and a word that opens.
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        let sent: Vec<Duration> = (0..100u32)
            .map(|i| (i, Duration::from_millis(20) * i))
            .filter(|(i, offset)| {
                throttle.stage(if i % 2 == 0 {
                    preview("so far", "word")
                } else {
                    confirmed("so far word")
                });
                throttle.commit(t0 + *offset).is_some()
            })
            .map(|(_, offset)| offset)
            .collect();
        assert_eq!(sent.first(), Some(&Duration::ZERO));
        assert!(
            sent.windows(2)
                .all(|pair| pair[1] - pair[0] >= LIVE_TEXT_MIN_INTERVAL),
            "{sent:?}"
        );
        assert_eq!(sent.len(), 17, "one update per 120 ms");
    }

    #[test]
    fn a_step_sends_only_its_last_update() {
        // The engine closes a word and opens the next one in the same step:
        // the preview holds both, and the pair uses the interval once.
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        throttle.stage(confirmed("hello"));
        throttle.stage(preview("hello", "world"));
        assert_eq!(throttle.commit(t0), Some(preview("hello", "world")));
        assert_eq!(throttle.commit(t0), None, "a step is sent once");

        throttle.stage(confirmed("hello world"));
        throttle.stage(preview("hello world", "again"));
        assert_eq!(
            throttle.commit(t0 + LIVE_TEXT_MIN_INTERVAL),
            Some(preview("hello world", "again"))
        );
    }

    #[test]
    fn a_step_with_nothing_to_show_does_not_use_the_interval() {
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        assert_eq!(throttle.commit(t0), None);
        throttle.stage(preview("", "hello"));
        assert!(throttle.commit(t0 + Duration::from_millis(10)).is_some());
    }

    #[test]
    fn the_flush_falls_back_to_the_confirmed_words() {
        let mut throttle = LiveTextThrottle::new();
        let t0 = Instant::now();
        throttle.stage(preview("one", "two"));
        assert!(throttle.commit(t0).is_some());
        assert_eq!(
            throttle.flush(),
            Some("one".into()),
            "a word shown as provisional and never confirmed does not stay"
        );

        throttle.stage(confirmed("one two"));
        throttle.stage(preview("one two", "three"));
        assert_eq!(throttle.commit(t0 + Duration::from_millis(10)), None);
        assert_eq!(
            throttle.flush(),
            Some("one two".into()),
            "a step that was not sent still leaves its confirmed words"
        );

        throttle.stage(confirmed("one two three"));
        assert_eq!(
            throttle.flush(),
            Some("one two three".into()),
            "a step whose end never came is not lost"
        );
        assert_eq!(throttle.flush(), None);
    }

    #[test]
    fn an_idle_transition_with_the_pill_hidden_sends_nothing_to_swift() {
        // SOU-280: Unload/UnloadComplete while the HUD is down used to push
        // a mode (re-arming the 30 Hz waveform timer on the hidden panel),
        // clear the live text and order the panel out again.
        assert_eq!(
            plan_sync(false, false),
            SyncPlan {
                apply_mode: false,
                reset_on_hide: false,
                set_visible: None,
            }
        );
    }

    #[test]
    fn showing_the_pill_pushes_the_mode_then_orders_it_in() {
        assert_eq!(
            plan_sync(false, true),
            SyncPlan {
                apply_mode: true,
                reset_on_hide: false,
                set_visible: Some(true),
            }
        );
        // Recording → polish hold: mode changes, panel already on screen.
        assert_eq!(
            plan_sync(true, true),
            SyncPlan {
                apply_mode: true,
                reset_on_hide: false,
                set_visible: None,
            }
        );
    }

    #[test]
    fn hiding_the_pill_saves_its_position_once() {
        assert_eq!(
            plan_sync(true, false),
            SyncPlan {
                apply_mode: false,
                reset_on_hide: true,
                set_visible: Some(false),
            },
            "a drag during the dictation must still be persisted on hide"
        );
    }

    #[test]
    fn should_emit_live_text_first_call_and_after_interval() {
        let interval = Duration::from_millis(100);
        let t0 = Instant::now();

        assert!(
            should_emit_live_text(None, t0, interval),
            "first sample always emits"
        );
        assert!(
            !should_emit_live_text(Some(t0), t0 + Duration::from_millis(50), interval),
            "under the interval must be throttled"
        );
        assert!(
            should_emit_live_text(Some(t0), t0 + interval, interval),
            "exactly at the interval must emit"
        );
        assert!(
            should_emit_live_text(Some(t0), t0 + Duration::from_millis(150), interval),
            "past the interval must emit"
        );
    }

    #[test]
    fn the_provisional_word_is_measured_in_utf16_at_the_end_of_the_text() {
        use super::provisional_utf16_len;
        assert_eq!(provisional_utf16_len("hello world", "world"), 5);
        // NSString counts UTF-16 units: "é" is one, an emoji two.
        assert_eq!(provisional_utf16_len("bonjour été", " été"), 3);
        assert_eq!(provisional_utf16_len("ok 👍", "👍"), 2);
        assert_eq!(provisional_utf16_len("hello", ""), 0);
        // The tail cut inside the word: nothing to dim rather than too much.
        assert_eq!(provisional_utf16_len("rld", "world"), 0);
    }

    #[test]
    fn live_text_tail_keeps_short_text_untouched() {
        assert_eq!(live_text_tail("hello world", 240), "hello world");
        assert_eq!(live_text_tail("", 240), "");
    }

    #[test]
    fn live_text_tail_truncates_to_the_last_n_chars() {
        let text = "0123456789";
        assert_eq!(live_text_tail(text, 4), "6789");
        assert_eq!(live_text_tail(text, 10), text);
        assert_eq!(live_text_tail(text, 0), "");
    }

    #[test]
    fn live_text_tail_is_utf8_safe() {
        let text = "caf\u{e9} au lait \u{2615}"; // "café au lait ☕"
        let tail = live_text_tail(text, 5);
        assert_eq!(tail.chars().count(), 5);
        assert!(String::from_utf8(tail.into_bytes()).is_ok());
    }

    #[test]
    fn restore_from_db_loads_a_saved_origin_and_hide_flag() {
        let _guard = globals_test_guard();
        store_custom_origin(None);
        set_hidden(false);
        let (db, _dir) = crate::test_helpers::fixtures::test_db();
        db.set_setting(crate::settings::PILL_POSITION_KEY, "[100.5,200.25]")
            .unwrap();
        restore_from_db(&db, true, true);
        assert!(is_hidden());
        assert_eq!(custom_origin(), Some((100.5, 200.25)));
        set_hidden(false);
        store_custom_origin(None);
    }

    /// SOU-285 AC4: an unmoved HUD is not written back on every hide.
    #[test]
    fn origin_changed_only_when_the_panel_moved() {
        assert!(origin_changed(None, (10.0, 20.0)), "first origin is new");
        assert!(!origin_changed(Some((10.0, 20.0)), (10.0, 20.0)));
        assert!(origin_changed(Some((10.0, 20.0)), (10.0, 21.0)));
    }

    #[test]
    fn hud_stop_follows_the_machine_not_swift_mode() {
        let profile = crate::engine::TranscriptionProfile::default();
        assert_eq!(
            hud_stop_target(&AppStateMachine::RecordingMeeting {
                profile: profile.clone(),
                session_id: 1,
                meeting_id: "m1".into(),
            }),
            Some(HudStopTarget::Meeting)
        );
        assert_eq!(
            hud_stop_target(&AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Meeting {
                    meeting_id: "m1".into(),
                },
            }),
            Some(HudStopTarget::Meeting)
        );
        assert_eq!(
            hud_stop_target(&AppStateMachine::RecordingDictation {
                profile: profile.clone(),
                session_id: 1,
            }),
            Some(HudStopTarget::Dictation)
        );
        assert_eq!(
            hud_stop_target(&AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Dictation,
            }),
            Some(HudStopTarget::Dictation)
        );
        assert_eq!(
            hud_stop_target(&AppStateMachine::Ready { profile }),
            None,
            "a zombie HUD click after stop must not start a session"
        );
    }

    #[test]
    fn pill_copy_is_localized() {
        let en = &UiLocale::En.strings().pill;
        let fr = &UiLocale::Fr.strings().pill;
        assert_eq!(title(P::Dictation, en), "Dictating");
        assert_eq!(title(P::Dictation, fr), "Dictée");
        assert_eq!(title(P::Polishing, en), "Reformulating…");
        assert_eq!(title(P::Polishing, fr), "Reformulation…");
        assert_eq!(title(P::Meeting, en), "");
        assert_eq!(
            title(P::LoadingListening, fr),
            "Chargement du modèle, vous pouvez commencer à parler"
        );
        assert_eq!(
            title(P::LoadingListening, en),
            "Loading the model, you can start speaking"
        );
        assert_eq!(title(P::Finalizing, fr), "Finalisation…");
        assert_eq!(title(P::Finalizing, en), "Finalizing…");
        assert_eq!(a11y_label(P::Dictation, fr), "Dictée en cours");
        assert_eq!(en.stop_recording, "Stop recording");
        assert_eq!(fr.stop_recording, "Arrêter l'enregistrement");
        assert_eq!(title(P::TooShort, en), "Too short, speak a little longer");
        assert_eq!(
            title(P::TooShort, fr),
            "Trop court, parlez un peu plus longtemps"
        );
        assert_eq!(
            a11y_label(P::TooShort, fr),
            "Dictée trop courte, rien n'a été collé"
        );
        assert_eq!(
            chip_a11y_label("⌥ Right", en),
            "Dictation shortcut: ⌥ Right"
        );
        assert_eq!(
            chip_a11y_label("⌥ Right", fr),
            "Raccourci de dictée : ⌥ Right"
        );
        assert_eq!(chip_a11y_label("", fr), "");
    }

    /// SOU-039 AC1: the nudge replaces whatever the take showed, then goes
    /// with the hold, like the other dictation holds.
    #[test]
    fn a_too_short_take_shows_its_nudge_without_recording_controls_then_hides() {
        let mut hud = Hud::new();
        let id = hud.begin(PillHoldKind::Starting, &ready());
        hud.sync(&dictating());
        hud.update(id, PillHoldKind::Finalizing, &dictating());
        hud.sync(&stopping());
        hud.update(id, PillHoldKind::TooShort, &ready());
        assert_eq!(hud.presenting, P::TooShort);
        assert_eq!(P::TooShort.mode(), PillPanelMode::Notice);
        hud.end(id, &ready());
        assert!(!hud.on_screen);
        hud.assert_shown_once();
    }

    /// SOU-333 AC2: once the paste is done, a rewrite that did not land is
    /// said on the pill, in the user's language, before it goes.
    #[test]
    fn a_rewrite_that_did_not_land_is_said_after_the_paste_then_the_pill_hides() {
        let mut hud = Hud::new();
        let id = hud.begin(PillHoldKind::Starting, &ready());
        hud.sync(&dictating());
        hud.update(id, PillHoldKind::Finalizing, &dictating());
        hud.sync(&stopping());
        hud.update(id, PillHoldKind::Polishing, &ready());
        hud.update(id, PillHoldKind::OriginalKept, &ready());
        assert_eq!(hud.presenting, P::OriginalKept);
        assert_eq!(P::OriginalKept.mode(), PillPanelMode::Notice);
        assert_eq!(
            title(P::OriginalKept, &UiLocale::Fr.strings().pill),
            "Non reformulé, texte d'origine conservé"
        );
        assert_eq!(
            title(P::OriginalKept, &UiLocale::En.strings().pill),
            "Not reformulated, original text kept"
        );
        hud.end(id, &ready());
        assert!(!hud.on_screen);
        hud.assert_shown_once();
    }

    const FAILURES: [DictationFailure; 7] = [
        DictationFailure::ModelMissing,
        DictationFailure::ModelNotReady,
        DictationFailure::ModelFailed,
        DictationFailure::FileTranscribing,
        DictationFailure::MicrophoneDenied,
        DictationFailure::MicrophoneUnavailable,
        DictationFailure::Unknown,
    ];

    fn failed() -> AppStateMachine {
        AppStateMachine::Error {
            source: FailureSource::AudioCapture,
            message: "microphone lost".into(),
            recovery: crate::state_machine::ErrorRecovery::RetryFromReady { profile: profile() },
        }
    }

    /// SOU-355 AC1, AC2: the sentence shows in the notice mode, which has no
    /// button and never takes the focus, then the pill hides.
    #[test]
    fn a_dictation_that_did_not_start_says_why_then_the_pill_hides() {
        for failure in FAILURES {
            let mut hud = Hud::new();
            let start = hud.begin(PillHoldKind::LoadingModel, &downloaded());
            let said = hud.begin(PillHoldKind::Failed(failure), &downloaded());
            hud.end(start, &downloaded());
            assert_eq!(hud.seen.last(), Some(&Some(P::Failed(failure))));
            assert_eq!(P::Failed(failure).mode(), PillPanelMode::Notice);
            hud.end(said, &downloaded());
            assert!(!hud.on_screen);
            hud.assert_shown_once();
        }
    }

    /// SOU-355 AC1: one line of the pill, in every language.
    #[test]
    fn the_reasons_are_short_translated_and_distinct() {
        for locale in UiLocale::ALL {
            let strings = &locale.strings().pill;
            let texts = FAILURES.map(|failure| title(P::Failed(failure), strings));
            for (index, text) in texts.iter().enumerate() {
                assert!(text.chars().count() <= 55, "{locale:?}: {text}");
                assert!(!texts[..index].contains(text), "{locale:?}: {text}");
            }
            if locale != UiLocale::En {
                let english = &UiLocale::En.strings().pill;
                for (failure, text) in FAILURES.into_iter().zip(texts) {
                    assert_ne!(text, title(P::Failed(failure), english), "{locale:?}");
                }
            }
        }
        assert_eq!(
            title(
                P::Failed(DictationFailure::ModelMissing),
                &UiLocale::Fr.strings().pill
            ),
            "Aucun modèle, téléchargez-en un dans Paramètres"
        );
    }

    /// SOU-367: a grant given since the refusal leaves nothing to do in System
    /// Settings, so the pill leads to the app, whose alert opens the check.
    #[test]
    fn a_refused_microphone_leads_to_the_app_in_every_language() {
        for locale in UiLocale::ALL {
            let text = title(
                P::Failed(DictationFailure::MicrophoneDenied),
                &locale.strings().pill,
            );
            assert!(text.ends_with(" Soufflé"), "{locale:?}: {text}");
            assert!(text.chars().count() <= 46, "{locale:?}: {text}");
        }
    }

    /// SOU-355 AC3: neither the end of the message nor the message itself
    /// comes back over the next dictation, or after it.
    #[test]
    fn the_next_dictation_replaces_the_reason_of_the_failed_one() {
        let mut hud = Hud::new();
        let reason = PillHoldKind::Failed(DictationFailure::ModelNotReady);
        let said = hud.begin(reason, &ready());
        let next = hud.begin(PillHoldKind::Starting, &ready());
        assert_eq!(hud.presenting, P::Dictation);
        hud.sync(&dictating());
        hud.end(said, &dictating());
        assert_eq!(hud.seen.last(), Some(&Some(P::Dictation)));
        hud.sync(&stopping());
        hud.end(next, &ready());
        assert!(!hud.on_screen);

        let mut hud = Hud::new();
        hud.begin(reason, &ready());
        hud.sync(&dictating());
        assert_eq!(hud.presenting, P::Dictation);
        hud.sync(&ready());
        assert!(!hud.on_screen, "the reason must not come back");
    }

    /// SOU-355 AC5.
    #[test]
    fn a_hidden_pill_does_not_say_why_a_dictation_failed() {
        let mut model = PillModel::new();
        model.begin_hold(PillHoldKind::Failed(DictationFailure::ModelMissing));
        let (plan, _) = model.step(&downloaded(), true);
        assert_eq!(plan, plan_sync(false, false));
    }

    /// SOU-355 AC1: a microphone that never opens only fails the session
    /// once the machine records. The reason follows the dictation without
    /// the pill hiding in between.
    #[test]
    fn a_dictation_that_loses_its_microphone_says_so_without_a_gap() {
        let mut hud = Hud::new();
        let start = hud.begin(PillHoldKind::Starting, &ready());
        hud.sync(&dictating());
        let failure = lost_dictation(&dictating(), FailureSource::AudioCapture).unwrap();
        let said = hud.model.begin_hold(PillHoldKind::Failed(failure));
        hud.sync(&failed());
        assert_eq!(
            hud.presenting,
            P::Failed(DictationFailure::MicrophoneUnavailable)
        );
        // The shortcut is released: the stop of the dead session.
        hud.update(start, PillHoldKind::Finalizing, &failed());
        hud.end(start, &failed());
        assert!(hud.on_screen);
        hud.end(said, &failed());
        assert!(!hud.on_screen);
        hud.assert_shown_once();
    }

    /// SOU-355 AC6: Escape puts the machine in `Stopping` first.
    #[test]
    fn only_a_dictation_that_still_listens_is_lost() {
        assert_eq!(
            lost_dictation(&dictating(), FailureSource::Model),
            Some(DictationFailure::ModelFailed)
        );
        for source in [FailureSource::Model, FailureSource::AudioCapture] {
            for machine in [stopping(), ready(), in_meeting(), failed()] {
                assert_eq!(lost_dictation(&machine, source), None, "{machine:?}");
            }
        }
    }

    fn learned(term: &str) -> PillNotice {
        PillNotice::Learned(LearnedAlias {
            term: term.into(),
            misspelling: "misheard".into(),
            entry_id: 1,
            addition: crate::db::dictionary::Addition::Entry,
        })
    }

    #[test]
    fn what_was_learned_waits_for_the_dictation_and_is_said_long_enough_to_be_undone() {
        let mut hud = Hud::new();
        let hold = hud.begin(PillHoldKind::Starting, &ready());
        let first = hud.model.announce(learned("Kubernetes"));
        let second = hud.model.announce(learned("Ollama"));
        let undo = PillPanelMode::Learned;
        hud.sync(&dictating());
        assert_eq!(hud.presenting, P::Dictation);
        assert!(hud.model.age_notice(first, LEARNED_NOTICE_LASTS), "unseen");
        assert_eq!(hud.model.take_notice(undo), None, "nothing to undo yet");

        hud.end(hold, &ready());
        assert_eq!(hud.presenting, P::Learned);
        assert!(hud.model.age_notice(second, LEARNED_NOTICE_LASTS), "queued");
        assert!(hud.model.age_notice(first, LEARNED_NOTICE_LASTS / 2));
        assert!(!hud.model.age_notice(first, LEARNED_NOTICE_LASTS / 2));

        hud.sync(&ready());
        assert_eq!(hud.model.take_notice(undo), Some(learned("Ollama")));
        assert!(!hud.model.age_notice(second, Duration::ZERO));
        hud.sync(&ready());
        assert!(!hud.on_screen);
    }

    #[test]
    fn undoing_all_that_was_learned_for_a_term_leaves_nothing_of_it() {
        let (db, _dir) = crate::test_helpers::fixtures::test_db();
        let mut hud = Hud::new();
        for dictation in ["first", "second"] {
            for misheard in ["Kubernetis", "Kubernates"] {
                let learned = db.observe_correction(misheard, "Kubernetes", dictation);
                if let Some(learned) = learned.unwrap() {
                    hud.model.announce(PillNotice::Learned(learned));
                }
            }
        }
        for _ in 0..2 {
            hud.sync(&ready());
            match hud.model.take_notice(PillPanelMode::Learned) {
                Some(PillNotice::Learned(learned)) => db.undo_learned_alias(&learned).unwrap(),
                other => panic!("a learned word was expected: {other:?}"),
            }
        }
        assert_eq!(db.list_dictionary_entries().unwrap().len(), 0);
    }

    #[test]
    fn what_was_learned_is_said_even_with_the_pill_hidden() {
        let mut model = PillModel::new();
        model.announce(learned("Kubernetes"));
        let hidden = true;
        assert_eq!(model.step(&dictating(), hidden).0.set_visible, None);
        let (plan, presentation) = model.step(&ready(), hidden);
        assert_eq!(plan.set_visible, Some(true));
        assert_eq!(presentation, P::Learned);
        assert_eq!(
            i18n::fill(
                title(P::Learned, &UiLocale::Fr.strings().pill),
                &[("term", &"Kubernetes")]
            ),
            "« Kubernetes » ajouté au dictionnaire"
        );
        assert_eq!(UiLocale::Fr.strings().pill.undo, "Annuler");
    }

    fn chat_in_slack() -> PillNotice {
        PillNotice::StyleOffer(StyleOffer {
            rule: AppBranchId("seed-slack".into()),
            app: "Slack".into(),
            style: "Chat".into(),
        })
    }

    #[test]
    fn a_proposed_style_waits_for_the_paste_and_leaves_when_ignored() {
        let mut hud = Hud::new();
        let hold = hud.begin(PillHoldKind::Finalizing, &stopping());
        let id = hud.model.announce(chat_in_slack());
        hud.sync(&ready());
        assert_eq!(hud.presenting, P::Finalizing);
        assert!(hud.model.age_notice(id, STYLE_OFFER_LASTS), "unseen");

        hud.end(hold, &ready());
        assert_eq!(hud.presenting, P::StyleOffer);
        hud.sync(&dictating());
        assert_eq!(
            hud.presenting,
            P::Dictation,
            "the next dictation goes first"
        );
        hud.sync(&ready());
        assert_eq!(hud.presenting, P::StyleOffer);

        assert!(!hud.model.age_notice(id, STYLE_OFFER_LASTS));
        hud.sync(&ready());
        assert!(!hud.on_screen);
        assert_eq!(hud.model.take_notice(PillPanelMode::StyleOffer), None);
    }

    #[test]
    fn only_the_button_of_the_proposal_accepts_it() {
        let mut hud = Hud::new();
        hud.model.announce(chat_in_slack());
        hud.sync(&ready());
        assert_eq!(
            hud.model.take_notice(PillPanelMode::Learned),
            None,
            "a late click on Undo is not a yes"
        );
        assert_eq!(
            hud.model.take_notice(PillPanelMode::StyleOffer),
            Some(chat_in_slack())
        );
        let strings = &UiLocale::Fr.strings().pill;
        assert_eq!(
            chat_in_slack().fill(title(P::StyleOffer, strings)),
            "Retoucher avec « Chat » dans Slack ?"
        );
    }

    /// SOU-039 AC7: the chip lives 7 days from the key's last change, and
    /// never shows for a key whose change was not recorded.
    #[test]
    fn the_shortcut_chip_lives_seven_days() {
        let set = 1_000_000;
        let week = 7 * 24 * 60 * 60;
        assert!(shortcut_chip_visible(Some(set), set));
        assert!(shortcut_chip_visible(Some(set), set + week - 1));
        assert!(!shortcut_chip_visible(Some(set), set + week));
        assert!(!shortcut_chip_visible(Some(set), set + 30 * week));
        assert!(!shortcut_chip_visible(None, set));
    }

    #[test]
    fn the_shortcut_chip_only_sits_next_to_the_dictation_title() {
        let _guard = globals_test_guard();
        let now = 2_000_000;
        set_shortcut_chip_label("⌥ Right".into());
        set_shortcut_changed_at(Some(now - 60));
        assert_eq!(shortcut_chip(P::Dictation, now), "⌥ Right");
        for other in [
            P::Meeting,
            P::Loading,
            P::Finalizing,
            P::Polishing,
            P::TooShort,
            P::OriginalKept,
            P::Failed(DictationFailure::Unknown),
            P::Learned,
            P::StyleOffer,
        ] {
            assert_eq!(shortcut_chip(other, now), "", "{other:?}");
        }
        set_shortcut_chip_label(String::new());
        assert_eq!(shortcut_chip(P::Dictation, now), "", "no key bound");
        set_shortcut_changed_at(None);
    }

    /// SOU-039 AC4/AC5: with the echo off, only a word count reaches the
    /// panel, never a fragment of what was said.
    #[test]
    fn the_echo_off_sends_a_word_count_and_no_dictated_text() {
        let en = &UiLocale::En.strings().pill;
        let fr = &UiLocale::Fr.strings().pill;
        let said = "hunter2 is my secret password";
        assert_eq!(live_text_for(said, true, en), said);
        for (strings, expected) in [(en, "5 words"), (fr, "5 mots")] {
            let shown = live_text_for(said, false, strings);
            assert_eq!(shown, expected);
            for word in said.split_whitespace() {
                assert!(!shown.contains(word), "{word} leaked into {shown}");
            }
        }
        assert_eq!(live_text_for("  ", false, en), "0 words");
        assert_eq!(live_text_for("oui", false, en), "1 word");
        assert_eq!(live_text_for("oui", false, fr), "1 mot");
        assert_eq!(live_text_for("", false, fr), "0 mot");
    }
}
