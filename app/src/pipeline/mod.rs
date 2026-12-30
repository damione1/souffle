//! Transcription pipeline: the engine actor and its session types.

mod actor;
mod health;
mod idle;

pub use actor::{
    EngineActorHandle, EngineCommand, EngineFactory, EngineInfo, FileEvent, FileFailure, FileJob,
    PendingSessionStart, SessionConfig, SessionSummary,
};
pub use idle::{LiveMeetingIdle, MeetingIdleConfig, live_meeting_idle};

use crate::engine::TranscriptionSegment;

/// Callback type for streaming segments to the frontend
pub type SegmentCallback = Box<dyn Fn(TranscriptionSegment) + Send + 'static>;

/// Called once the segments of one engine step have all been delivered to
/// the [`SegmentCallback`]: a word closing and the next one opening arrive
/// back to back, and a consumer may want to act on the pair only once.
pub type StepEndCallback = Box<dyn Fn() + Send + 'static>;
