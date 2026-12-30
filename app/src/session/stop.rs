//! Stopping a recording session: capture first, then the engine drain.

use std::time::Duration;

use crossbeam_channel::Sender;

use crate::constants::STOP_REPLY_TIMEOUT_SECS;
use crate::pipeline::{EngineActorHandle, SessionSummary};
use crate::state::AudioCommand;

/// Blocking core of stopping a recording session, run via `spawn_blocking`.
/// Stops audio capture (which emits an EndOfStream marker once its stream is
/// dropped and the resampler flushed), then asks the actor to stop: the actor
/// finishes when that marker arrives, so the drain is event-ordered, not timed.
pub(crate) fn stop_pipeline_blocking(
    engine_actor: &EngineActorHandle,
    audio_cmd_sender: &Sender<AudioCommand>,
) -> Result<SessionSummary, String> {
    // Audio thread drops the cpal stream, flushes the resampler tail, and
    // sends EndOfStream as the final message of this session.
    audio_cmd_sender
        .send(AudioCommand::Stop)
        .map_err(|e| format!("Audio stop: {e}"))?;

    // The actor drains everything up to EndOfStream and flushes the engine.
    // The timeout is last-resort safety; callers complete state transitions
    // even when this errors.
    // The actor may still be working through audio buffered while the engine
    // started (SOU-260), up to the queue's cap, before it reaches the end.
    let summary = engine_actor.stop_session(Duration::from_secs(
        STOP_REPLY_TIMEOUT_SECS + crate::audio::capture::AUDIO_BACKLOG_CAP_SECONDS,
    ))?;
    if crate::debug::transcription_debug_enabled() {
        tracing::debug!(
            frames = summary.frames_processed,
            skipped = summary.skipped_chunks,
            "Session stopped"
        );
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::stop_pipeline_blocking;
    use crate::audio::{AudioChunk, AudioMessage};
    use crate::engine::default_transcription_profile;
    use crate::engine::mock::MockEngine;
    use crate::pipeline::{EngineActorHandle, SessionConfig};
    use crate::state::AudioCommand;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const SESSION: u64 = 7;

    /// An actor in a dictation session on a mock engine, and the log of the
    /// audio that engine is fed.
    fn actor_in_session() -> (
        EngineActorHandle,
        crossbeam_channel::Sender<AudioMessage>,
        Arc<Mutex<Vec<f32>>>,
    ) {
        let engine = MockEngine::new();
        let fed = engine.fed_audio_handle();
        let engine = Mutex::new(Some(engine));
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| {
                engine
                    .lock()
                    .unwrap()
                    .take()
                    .map(|m| Box::new(m) as Box<dyn crate::engine::TranscriptionEngine>)
                    .ok_or_else(|| "taken".to_string())
            }),
        )
        .unwrap();
        actor
            .load_model(
                default_transcription_profile(),
                std::path::PathBuf::from("/tmp"),
            )
            .unwrap();
        let config = SessionConfig {
            pipeline_config: crate::settings::AppSettings::default().pipeline_config(None),
            dictionary_entries: Vec::new(),
            session_terms: Vec::new(),
            session_corrections: vec![],
            diarize: false,
            dictation: true,
            idle_config: None,
            on_step_end: None,
        };
        actor
            .begin_session(SESSION, config, Box::new(|_| {}))
            .unwrap()
            .wait(Duration::from_secs(5))
            .unwrap();
        (actor, audio_tx, fed)
    }

    fn chunk(samples: Vec<f32>) -> AudioMessage {
        AudioMessage::Chunk(AudioChunk {
            queue_permit: None,
            session_id: SESSION,
            samples,
            captured_at: std::time::Instant::now(),
            speaker: None,
        })
    }

    #[test]
    fn stop_ends_capture_then_drains_the_engine_to_the_end_of_stream() {
        let (actor, audio_tx, fed) = actor_in_session();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        let spoken: Vec<f32> = (1..=4800).map(|sample| sample as f32).collect();
        audio_tx.send(chunk(spoken[..2400].to_vec())).unwrap();

        let result = std::thread::scope(|scope| {
            let stop = scope.spawn(|| stop_pipeline_blocking(&actor, &cmd_tx));
            // The audio thread: what it still holds goes out before the
            // marker that ends the session.
            assert!(matches!(
                cmd_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                AudioCommand::Stop
            ));
            audio_tx.send(chunk(spoken[2400..].to_vec())).unwrap();
            audio_tx
                .send(AudioMessage::EndOfStream {
                    session_id: SESSION,
                })
                .unwrap();
            stop.join().unwrap()
        });

        assert!(!result.unwrap().last_pass_failed);
        assert!(cmd_rx.is_empty(), "one stop, nothing else");
        assert_eq!(
            *fed.lock().unwrap(),
            spoken,
            "audio captured until the stop is transcribed in full"
        );
    }

    #[test]
    fn a_dead_audio_thread_fails_the_stop_before_the_engine_is_asked() {
        let (actor, audio_tx, _fed) = actor_in_session();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        drop(cmd_rx);

        let error = stop_pipeline_blocking(&actor, &cmd_tx).unwrap_err();
        assert!(error.starts_with("Audio stop: "), "{error}");

        audio_tx
            .send(AudioMessage::EndOfStream {
                session_id: SESSION,
            })
            .unwrap();
        actor
            .stop_session(Duration::from_secs(5))
            .expect("the session was still running");
    }
}
