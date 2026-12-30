//! Headless CLI mode: transcription of a WAV file, meeting compaction and
//! summaries, the AEC diagnostic replay, the engine and model lists, and the
//! dictations asked of the running app.
//!
//! Transcription drives the same engine trait
//! (`crate::engine::TranscriptionEngine`) used by the app, on the calling
//! thread, with no audio capture, window or speech model download. It doubles
//! as a performance regression harness via `--repeat`. `--compact-meeting`
//! may download the compression model.
//!
//! `try_run_headless` is called from `main` before the app boots. It must
//! stay lenient about unrecognized arguments: macOS Finder/launchd can pass
//! flags like `-psn_0_123456` to the binary, and those must fall through to
//! the normal GUI launch rather than aborting the app.

use std::path::{Path, PathBuf};

use crate::constants::{SAMPLE_RATE_F64, SILENCE_SUFFIX_SAMPLES};
use crate::dictation_client::AppName;
use crate::dictation_client::command::{self, DictationCommand, OutputFormat};
use crate::engine::{
    TranscriptionEngine, TranscriptionProfile, TranscriptionSegment, collapse_whitespace,
    fallback_transcription_profile, resolve_transcription_profile, transcription_engine_catalog,
};
use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CompressionOverride {
    On,
    Off,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum SummaryProviderArg {
    Auto,
    AppleIntelligence,
    Ollama,
}

/// The actions a dictation command cannot be combined with.
const OTHER_ACTIONS: [&str; 6] = [
    "compact_meeting",
    "summarize_meeting",
    "transcribe_file",
    "aec_replay",
    "list_models",
    "list_engines",
];

#[derive(Parser, Debug, Clone)]
#[command(
    name = "souffle",
    about = "Soufflé headless CLI: transcription, dictation, meeting compaction and summaries",
    disable_help_subcommand = true
)]
struct CliArgs {
    /// Save a compact transcript for a stopped meeting, by id (downloads the compression model if missing).
    #[arg(long, conflicts_with_all=["summarize_meeting","transcribe_file","aec_replay","list_models","list_engines"])]
    compact_meeting: Option<String>,
    /// Summarize a stored meeting, by id, and save the result.
    #[arg(long, conflicts_with_all=["transcribe_file","aec_replay","list_models","list_engines"])]
    summarize_meeting: Option<String>,
    /// Database for --compact-meeting and --summarize-meeting only (default: SOUFFLE_DB, then the app database).
    #[arg(long)]
    database: Option<PathBuf>,
    /// For this run only, turn compression of long transcripts before summarizing on or off.
    #[arg(long, value_enum)]
    summary_compression: Option<CompressionOverride>,
    /// Summary model id, separate from the transcription --model.
    #[arg(long)]
    summary_model: Option<String>,
    /// For this run only, the provider used to pick the summary model when --summary-model is not given.
    #[arg(long, value_enum)]
    summary_provider: Option<SummaryProviderArg>,
    /// Transcribe a mono WAV file (16-bit PCM or 32-bit float) and exit. The speech model must be downloaded.
    #[arg(long, value_name = "WAV")]
    transcribe_file: Option<PathBuf>,

    /// Replay a lossless pre-AEC stereo diagnostic WAV (left mic, right tap).
    /// The app records one per meeting when it is started with
    /// SOUFFLE_AEC_DIAGNOSTIC=1 and meeting audio retention is on.
    #[arg(long, value_name = "WAV", conflicts_with_all = ["transcribe_file", "list_models", "list_engines"])]
    aec_replay: Option<PathBuf>,

    /// Override the selected transcription engine id.
    #[arg(long)]
    engine: Option<String>,

    /// Override the selected transcription model id.
    #[arg(long)]
    model: Option<String>,

    /// Override the selected transcription runtime backend id.
    #[arg(long)]
    backend: Option<String>,

    /// Emit machine-readable JSON instead of text (--aec-replay always prints JSON).
    /// With --dictate, --dictate-stop and --dictate-cancel, one JSON-RPC message per line.
    #[arg(long)]
    json: bool,

    /// Dictate in the running app and print the final text, instead of pasting
    /// it. Allow it first in Settings, System. Stops with --dictate-stop, the
    /// shortcut or the overlay.
    #[arg(long, conflicts_with_all = OTHER_ACTIONS, conflicts_with_all = ["dictate_stop", "dictate_cancel"])]
    dictate: bool,

    /// With --dictate, the name of the app the text is for. It is rewritten as
    /// the per-app rule for that app says, whichever app is in front.
    // Without the conflicts, clap waives `requires` next to an action that
    // excludes --dictate.
    #[arg(long, value_name = "NAME", requires = "dictate", conflicts_with_all = OTHER_ACTIONS, conflicts_with_all = ["dictate_stop", "dictate_cancel"])]
    app: Option<AppName>,

    /// Stop the dictation started by --dictate, which prints its text.
    #[arg(long, conflicts_with_all = OTHER_ACTIONS, conflicts_with = "dictate_cancel")]
    dictate_stop: bool,

    /// Cancel the dictation started by --dictate and discard its text.
    #[arg(long, conflicts_with_all = OTHER_ACTIONS)]
    dictate_cancel: bool,

    /// Run the transcription N times to measure performance. The model is
    /// loaded once; the engine's internal state is reset between runs.
    #[arg(long, default_value_t = 1)]
    repeat: u32,

    /// List every engine/model/backend combination and its install status, then exit.
    #[arg(long)]
    list_models: bool,

    /// List available engines and exit.
    #[arg(long)]
    list_engines: bool,
}

impl CliArgs {
    fn is_headless(&self) -> bool {
        self.compact_meeting.is_some()
            || self.summarize_meeting.is_some()
            || self.transcribe_file.is_some()
            || self.aec_replay.is_some()
            || self.list_models
            || self.list_engines
            || self.dictation().is_some()
    }

    fn dictation(&self) -> Option<DictationCommand<'_>> {
        if self.dictate {
            Some(DictationCommand::Dictate(self.app.as_ref()))
        } else if self.dictate_stop {
            Some(DictationCommand::Stop)
        } else if self.dictate_cancel {
            Some(DictationCommand::Cancel)
        } else {
            None
        }
    }
}

/// Entry point called from `main` before the app boots. Returns `Some(exit_code)`
/// when headless work ran (the caller should `std::process::exit` with it), or
/// `None` when the app should launch normally.
pub fn try_run_headless() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = crate::permissions::try_run_preflight_helper(&args) {
        return Some(code);
    }
    if let Some(code) = crate::apple_intelligence::try_run_helper(&args) {
        return Some(code);
    }
    dispatch(args)
}

/// Split out from `try_run_headless` so tests can drive it with a fixed
/// argument vector instead of the real `std::env::args()`.
fn dispatch(args: Vec<String>) -> Option<i32> {
    if !has_headless_flag(&args) {
        return None;
    }

    let cli = match CliArgs::try_parse_from(&args) {
        Ok(cli) if cli.is_headless() => cli,
        Ok(_) => return None,
        Err(e) => {
            let _ = e.print();
            if e.exit_code() == 0 {
                return Some(0);
            }
            if promises_json_errors(&args) {
                return Some(command::report_invalid_arguments(&mut std::io::stdout()));
            }
            return Some(1);
        }
    };

    Some(run(cli))
}

/// Cheap pre-check over raw args, run before handing anything to clap. Only
/// our own headless flags can trigger CLI parsing; every other argument shape
/// (including whatever Finder/launchd hands the bundled binary) falls through
/// to `None` untouched.
fn has_headless_flag(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--compact-meeting"
            || a.starts_with("--compact-meeting=")
            || a == "--summarize-meeting"
            || a.starts_with("--summarize-meeting=")
            || a == "--transcribe-file"
            || a.starts_with("--transcribe-file=")
            || a == "--list-models"
            || a == "--list-engines"
            || a == "--aec-replay"
            || a.starts_with("--aec-replay=")
            // No action, but refused without one rather than left to open the app.
            || a == "--app"
            || a.starts_with("--app=")
            || DICTATION_FLAGS.contains(&a.as_str())
    })
}

const DICTATION_FLAGS: [&str; 3] = ["--dictate", "--dictate-stop", "--dictate-cancel"];

/// A dictation command with `--json` ends on a JSON line whatever happens, and
/// here clap has not read the arguments.
fn promises_json_errors(args: &[String]) -> bool {
    args.iter().any(|a| a == "--json") && args.iter().any(|a| DICTATION_FLAGS.contains(&a.as_str()))
}

/// Where the resolved transcription profile came from — surfaced in output so
/// `--repeat` benchmark runs are reproducible and auditable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileSource {
    Flags,
    PersistedSettings,
    Default,
}

impl ProfileSource {
    fn as_str(self) -> &'static str {
        match self {
            ProfileSource::Flags => "flags",
            ProfileSource::PersistedSettings => "persisted_settings",
            ProfileSource::Default => "default",
        }
    }
}

fn run_meeting_action(cli: &CliArgs) -> i32 {
    let result = (|| -> Result<serde_json::Value, String> {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicU32, AtomicU64},
        };
        let path = cli
            .database
            .clone()
            .or_else(|| std::env::var_os("SOUFFLE_DB").map(PathBuf::from))
            .unwrap_or_else(|| {
                crate::constants::app_data_dir().join(crate::constants::DB_FILENAME)
            });
        let db = Arc::new(crate::db::Database::open(&path)?);
        let mut settings = crate::settings::AppSettings::load_read_only(&db)?;
        if let Some(value) = cli.summary_compression {
            settings.summary_compression_enabled = match value {
                CompressionOverride::On => true,
                CompressionOverride::Off => false,
            };
        }
        if let Some(provider) = cli.summary_provider {
            settings.summary_provider = match provider {
                SummaryProviderArg::Auto => crate::summary::SummaryProviderChoice::Auto,
                SummaryProviderArg::AppleIntelligence => {
                    crate::summary::SummaryProviderChoice::AppleIntelligence
                }
                SummaryProviderArg::Ollama => crate::summary::SummaryProviderChoice::Ollama,
            };
        }
        let (_audio, rx) = crossbeam_channel::unbounded();
        let actor = crate::pipeline::EngineActorHandle::spawn(
            rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("Headless meeting actions do not transcribe".into())),
        )?;
        let (tx, _commands) = crossbeam_channel::unbounded();
        let state = Arc::new(crate::state::AppState::new(
            tx,
            Arc::new(actor),
            db.clone(),
            Arc::new(AtomicU32::new(0)),
        ));
        crate::async_runtime::block_on(async {
            if let Some(id) = &cli.compact_meeting {
                let compact =
                    crate::commands::generate_compact_transcript(state, id.clone(), false)
                        .await
                        .map_err(|error| error.to_string())?;
                return serde_json::to_value(compact).map_err(|e| e.to_string());
            }
            let id = cli.summarize_meeting.as_ref().ok_or("No meeting action")?;
            let model = match &cli.summary_model {
                Some(model) => model.clone(),
                None => {
                    let providers = crate::summary::check_providers(&settings.ollama_url).await;
                    crate::summary::choose_summary_model(&settings, &providers.models)
                        .map_err(|e| e.message().to_owned())?
                }
            };
            crate::commands::summarize_meeting_with_settings(
                state,
                id.clone(),
                model,
                None,
                crate::progress::ProgressChannel::new(|_| {}),
                settings,
            )
            .await
            .map_err(|error| error.to_string())?;
            serde_json::to_value(db.load_meeting(id)?).map_err(|e| e.to_string())
        })
    })();
    match result {
        Ok(value) => {
            if cli.json {
                println!("{}", value);
            } else if let Some(text) = value.get("text").and_then(|v| v.as_str()) {
                println!("{text}");
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                );
            }
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn run(cli: CliArgs) -> i32 {
    init_cli_logging(cli.json);
    if let Some(command) = cli.dictation() {
        let format = if cli.json {
            OutputFormat::Json
        } else {
            OutputFormat::Text
        };
        return command::run(
            command,
            format,
            &crate::native::single_instance::socket_path(),
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        );
    }
    if cli.compact_meeting.is_some() || cli.summarize_meeting.is_some() {
        return run_meeting_action(&cli);
    }
    if let Some(path) = &cli.aec_replay {
        return match crate::audio::aec_replay::replay_file(path) {
            Ok(metrics) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&metrics).expect("finite replay metrics")
                );
                0
            }
            Err(e) => {
                eprintln!("AEC replay: {e}");
                1
            }
        };
    }

    if cli.list_engines {
        return list_engines(cli.json);
    }
    if cli.list_models {
        return list_models(cli.json);
    }

    let Some(wav_path) = cli.transcribe_file.clone() else {
        eprintln!(
            "No action requested. Use --transcribe-file, --summarize-meeting, --compact-meeting, --aec-replay, --dictate, --dictate-stop, --dictate-cancel, --list-models or --list-engines."
        );
        return 1;
    };

    let (profile, source) = match resolve_cli_profile(&cli) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    if !crate::models::model_exists(&profile) {
        eprintln!(
            "Error: model '{} • {} • {}' is not downloaded. Download it from the app first, or run `souffle --list-models` to see what's installed.",
            profile.engine_label, profile.model_label, profile.backend_label
        );
        return 1;
    }

    let wav = match load_wav(&wav_path) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    let mut engine = match crate::engine::create_engine(&profile) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("Error: failed to create engine: {e}");
            return 1;
        }
    };

    let location = match crate::models::model_location(&profile) {
        Ok(location) => location,
        Err(error) => {
            eprintln!("Error: {error}");
            return 1;
        }
    };
    let load = match location {
        crate::engine::ModelLocation::Files(path) => engine.load_model(&path),
        crate::engine::ModelLocation::SystemSpeech { locale } => engine.load_system_assets(&locale),
    };
    if let Err(e) = load {
        eprintln!("Error: failed to load model: {e}");
        return 1;
    }

    let target_rate = engine.audio_requirements().sample_rate_hz;
    let pcm = resample_to_engine_rate(wav.samples, wav.sample_rate, target_rate);

    let outcome = match run_transcription(engine.as_mut(), &pcm, cli.repeat) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("Error: transcription failed: {e}");
            return 2;
        }
    };

    print_outcome(&cli, &profile, source, &outcome);
    0
}

fn init_cli_logging(quiet: bool) {
    use tracing_subscriber::EnvFilter;

    let default_level = if quiet { "warn" } else { "info" };
    let filter = EnvFilter::try_from_env("SOUFFLE_LOG")
        .unwrap_or_else(|_| EnvFilter::new(format!("souffle={default_level},warn")));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Resolve the profile to run: explicit flags win outright; otherwise fall
/// back to the user's persisted selection in `souffle.db`; if that can't be
/// read, use the fallback profile and say so on stderr.
fn resolve_cli_profile(cli: &CliArgs) -> Result<(TranscriptionProfile, ProfileSource), String> {
    if cli.engine.is_some() || cli.model.is_some() || cli.backend.is_some() {
        let profile = resolve_transcription_profile(
            cli.engine.as_deref(),
            cli.model.as_deref(),
            cli.backend.as_deref(),
        )?;
        return Ok((profile, ProfileSource::Flags));
    }

    match load_persisted_profile() {
        Ok(profile) => Ok((profile, ProfileSource::PersistedSettings)),
        Err(e) => {
            eprintln!(
                "Warning: could not read persisted transcription settings ({e}); using the fallback profile instead."
            );
            Ok((fallback_transcription_profile(), ProfileSource::Default))
        }
    }
}

fn load_persisted_profile() -> Result<TranscriptionProfile, String> {
    let db_path = crate::constants::app_data_dir().join(crate::constants::DB_FILENAME);
    let db = crate::db::Database::open(&db_path)?;
    let settings = crate::settings::AppSettings::load(&db)?;
    resolve_transcription_profile(
        Some(&settings.transcription_engine_id),
        Some(&settings.transcription_model_id),
        Some(&settings.transcription_backend_id),
    )
}

#[derive(Debug)]
struct WavAudio {
    samples: Vec<f32>,
    sample_rate: u32,
}

/// Load a mono WAV file as f32 samples in `[-1.0, 1.0]`. Supports 16-bit PCM
/// and 32-bit float only — the two formats every capture/export path in this
/// app produces.
fn load_wav(path: &Path) -> Result<WavAudio, String> {
    let mut reader = hound::WavReader::open(path)
        .map_err(|e| format!("Failed to open WAV '{}': {e}", path.display()))?;
    let spec = reader.spec();

    if spec.channels != 1 {
        return Err(format!(
            "WAV file '{}' has {} channels; only mono WAV files are supported. Convert with e.g. `ffmpeg -i input.wav -ac 1 output.wav`.",
            path.display(),
            spec.channels
        ));
    }

    let samples: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read WAV samples from '{}': {e}", path.display()))?,
        (hound::SampleFormat::Int, 16) => reader
            .samples::<i16>()
            .map(|s| s.map(|v| v as f32 / i16::MAX as f32))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read WAV samples from '{}': {e}", path.display()))?,
        (format, bits) => {
            return Err(format!(
                "Unsupported WAV format ({format:?}, {bits}-bit) in '{}'; only 16-bit PCM and 32-bit float WAV are supported.",
                path.display()
            ));
        }
    };

    Ok(WavAudio {
        samples,
        sample_rate: spec.sample_rate,
    })
}

/// Resample to the engine's required rate using the same rubato-backed
/// resampler the live capture pipeline uses. A no-op when the rates already
/// match. No gain is applied: unlike live mic input, file audio isn't
/// systematically quiet.
fn resample_to_engine_rate(samples: Vec<f32>, source_rate: u32, target_rate: u32) -> Vec<f32> {
    if source_rate == target_rate || samples.is_empty() {
        return samples;
    }
    let mut resampler = crate::audio::Resampler::new(source_rate, 1, target_rate, 1.0);
    let mut out = resampler.process(&samples);
    out.extend(resampler.flush());
    out
}

/// 1.5s of silence (the app's flush suffix, `SILENCE_SUFFIX_SAMPLES` at
/// `SAMPLE_RATE`) expressed in the given engine's own sample rate.
fn silence_suffix_samples(engine_sample_rate_hz: u32) -> usize {
    let seconds = SILENCE_SUFFIX_SAMPLES as f64 / SAMPLE_RATE_F64;
    (seconds * engine_sample_rate_hz as f64).round() as usize
}

pub struct RunStat {
    pub wall_ms: f64,
    pub rtf: f64,
}

pub struct RunOutcome {
    pub text: String,
    pub audio_seconds: f64,
    pub runs: Vec<RunStat>,
}

/// Drive `engine` directly (no actor thread): feed `pcm` in the engine's
/// native chunk size, flush, and repeat `repeat` times reusing the loaded
/// model (only `reset_state` runs between repeats, mirroring how `--repeat`
/// is meant to measure steady-state inference cost, not load cost).
fn run_transcription(
    engine: &mut dyn TranscriptionEngine,
    pcm: &[f32],
    repeat: u32,
) -> Result<RunOutcome, String> {
    let requirements = engine.audio_requirements();
    let sample_rate = requirements.sample_rate_hz as f64;
    let audio_seconds = pcm.len() as f64 / sample_rate;
    let chunk_size = requirements.chunk_size_samples.max(1) as usize;

    let mut padded = pcm.to_vec();
    padded.resize(
        padded.len() + silence_suffix_samples(requirements.sample_rate_hz),
        0.0,
    );

    let repeat = repeat.max(1);
    let mut runs = Vec::with_capacity(repeat as usize);
    let mut last_text = String::new();

    for i in 0..repeat {
        if i > 0 {
            engine
                .reset_state()
                .map_err(|e| format!("reset_state failed: {e}"))?;
        }

        let start = std::time::Instant::now();
        let mut segments = Vec::new();
        for chunk in padded.chunks(chunk_size) {
            let frame = if chunk.len() < chunk_size {
                let mut buf = chunk.to_vec();
                buf.resize(chunk_size, 0.0);
                buf
            } else {
                chunk.to_vec()
            };
            let mut produced = engine
                .transcribe(&frame, None)
                .map_err(|e| format!("transcribe failed: {e}"))?;
            segments.append(&mut produced);
        }
        let mut flushed = engine.flush().map_err(|e| format!("flush failed: {e}"))?;
        segments.append(&mut flushed);

        let elapsed = start.elapsed().as_secs_f64();
        let rtf = if elapsed > 0.0 {
            audio_seconds / elapsed
        } else {
            0.0
        };
        runs.push(RunStat {
            wall_ms: elapsed * 1000.0,
            rtf,
        });

        last_text = join_segments(engine, &segments);
    }

    Ok(RunOutcome {
        text: last_text,
        audio_seconds,
        runs,
    })
}

/// Final segments only: a preview repeats words that a final delivers later.
/// Engine-specific token normalization only (no filler/dictionary
/// filter chain — that's pipeline post-processing, not part of the engine's
/// own output contract).
fn join_segments(engine: &dyn TranscriptionEngine, segments: &[TranscriptionSegment]) -> String {
    let parts: Vec<String> = segments
        .iter()
        .filter(|s| s.is_final)
        .map(|s| engine.normalize_text(&s.text))
        .filter(|s| !s.trim().is_empty())
        .collect();
    collapse_whitespace(&parts.join(" "))
}

struct RunSummary {
    best_wall_ms: f64,
    median_wall_ms: f64,
    best_rtf: f64,
    median_rtf: f64,
}

fn summarize_runs(runs: &[RunStat]) -> RunSummary {
    let mut wall: Vec<f64> = runs.iter().map(|r| r.wall_ms).collect();
    wall.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut rtf: Vec<f64> = runs.iter().map(|r| r.rtf).collect();
    rtf.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    RunSummary {
        best_wall_ms: wall.first().copied().unwrap_or(0.0),
        median_wall_ms: median(&wall),
        best_rtf: rtf.last().copied().unwrap_or(0.0),
        median_rtf: median(&rtf),
    }
}

fn median(sorted: &[f64]) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    } else {
        sorted[mid]
    }
}

fn print_outcome(
    cli: &CliArgs,
    profile: &TranscriptionProfile,
    source: ProfileSource,
    outcome: &RunOutcome,
) {
    if cli.json {
        let json = serde_json::json!({
            "text": outcome.text,
            "audio_seconds": outcome.audio_seconds,
            "engine": profile.engine_id,
            "model": profile.model_id,
            "backend": profile.backend_id,
            "profile_source": source.as_str(),
            "runs": outcome.runs.iter().map(|r| serde_json::json!({
                "wall_ms": r.wall_ms,
                "rtf": r.rtf,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string(&json).unwrap_or_default());
        return;
    }

    println!(
        "Engine: {} / {} / {} (profile: {})",
        profile.engine_label,
        profile.model_label,
        profile.backend_label,
        source.as_str()
    );
    println!("Audio duration: {:.2}s", outcome.audio_seconds);
    for (i, r) in outcome.runs.iter().enumerate() {
        println!(
            "Run {}: {:.1} ms wall, {:.2}x realtime",
            i + 1,
            r.wall_ms,
            r.rtf
        );
    }
    if outcome.runs.len() > 1 {
        let summary = summarize_runs(&outcome.runs);
        println!(
            "Best: {:.1} ms ({:.2}x realtime)  Median: {:.1} ms ({:.2}x realtime)",
            summary.best_wall_ms, summary.best_rtf, summary.median_wall_ms, summary.median_rtf
        );
    }
    println!();
    println!("{}", outcome.text);
}

fn list_engines(json: bool) -> i32 {
    let catalog = transcription_engine_catalog();
    if json {
        let items: Vec<_> = catalog
            .iter()
            .map(|e| serde_json::json!({ "id": e.id, "label": e.label }))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
    } else {
        for e in &catalog {
            println!("{:<10} {}", e.id, e.label);
        }
    }
    0
}

fn list_models(json: bool) -> i32 {
    let catalog = transcription_engine_catalog();
    let mut rows: Vec<(TranscriptionProfile, bool)> = Vec::new();
    for engine in &catalog {
        for model in &engine.models {
            for backend in &model.backends {
                let profile = TranscriptionProfile {
                    engine_id: engine.id.clone(),
                    engine_label: engine.label.clone(),
                    model_id: model.id.clone(),
                    model_label: model.label.clone(),
                    backend_id: backend.id.clone(),
                    backend_label: backend.label.clone(),
                };
                let installed = crate::models::model_exists(&profile);
                rows.push((profile, installed));
            }
        }
    }

    if json {
        let items: Vec<_> = rows
            .iter()
            .map(|(p, installed)| {
                serde_json::json!({
                    "engine": p.engine_id,
                    "model": p.model_id,
                    "backend": p.backend_id,
                    "installed": installed,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
    } else {
        for (p, installed) in &rows {
            println!(
                "{:<10} {:<22} {:<14} {}",
                p.engine_id,
                p.model_id,
                p.backend_id,
                if *installed {
                    "installed"
                } else {
                    "not installed"
                }
            );
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::mock::MockEngine;

    fn segment(text: &str) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.to_string(),
            start_time: 0.0,
            end_time: 0.0,
            is_final: true,
            language: None,
            confidence: None,
            speaker: None,
        }
    }

    fn write_wav(
        dir: &std::path::Path,
        name: &str,
        sample_rate: u32,
        sample_format: hound::SampleFormat,
        bits_per_sample: u16,
        channels: u16,
        samples_f32: &[f32],
    ) -> PathBuf {
        let path = dir.join(name);
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample,
            sample_format,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        match sample_format {
            hound::SampleFormat::Float => {
                for &s in samples_f32 {
                    writer.write_sample(s).unwrap();
                }
            }
            hound::SampleFormat::Int => {
                for &s in samples_f32 {
                    writer.write_sample((s * i16::MAX as f32) as i16).unwrap();
                }
            }
        }
        writer.finalize().unwrap();
        path
    }

    // ── has_headless_flag / dispatch ────────────────────────────────

    #[test]
    fn aec_replay_flag_dispatches_without_loading_models_or_settings() {
        let args = vec!["souffle".into(), "--aec-replay=/missing/pre-aec.wav".into()];
        assert!(has_headless_flag(&args));
        assert_eq!(dispatch(args), Some(1));
        assert!(
            CliArgs::try_parse_from([
                "souffle",
                "--aec-replay",
                "x.wav",
                "--transcribe-file",
                "y.wav"
            ])
            .is_err()
        );
    }

    /// SOU-433 AC5: a flag missed here opens the app. Parsed and never run: the
    /// command would talk to the Soufflé of whoever runs the tests.
    #[test]
    fn each_dictation_flag_is_a_command_of_its_own() {
        for (flag, command) in [
            ("--dictate", DictationCommand::Dictate(None)),
            ("--dictate-stop", DictationCommand::Stop),
            ("--dictate-cancel", DictationCommand::Cancel),
        ] {
            for args in [vec!["souffle", flag], vec!["souffle", flag, "--json"]] {
                let raw: Vec<String> = args.iter().map(ToString::to_string).collect();
                assert!(has_headless_flag(&raw), "{flag}");
                let cli = CliArgs::try_parse_from(&args).unwrap();
                assert!(cli.is_headless(), "{flag}");
                assert_eq!(cli.dictation(), Some(command), "{flag}");
                assert_eq!(cli.json, args.len() == 3);
                assert_eq!(promises_json_errors(&raw), cli.json);
            }
            for other in [
                &["--list-engines"][..],
                &["--list-models"],
                &["--transcribe-file", "x.wav"],
                &["--aec-replay", "x.wav"],
                &["--summarize-meeting", "id"],
                &["--compact-meeting", "id"],
                &["--dictate"],
                &["--dictate-stop"],
                &["--dictate-cancel"],
            ] {
                if other == [flag] {
                    continue;
                }
                let args = [&["souffle", flag], other].concat();
                assert!(CliArgs::try_parse_from(args).is_err(), "{flag} {other:?}");
            }
        }
    }

    /// SOU-438.
    #[test]
    fn only_a_dictation_that_starts_takes_the_name_of_an_app() {
        let named = |others: &[&str]| {
            CliArgs::try_parse_from([&["souffle", "--app", "Herdr"], others].concat())
        };
        let cli = named(&["--dictate", "--json"]).unwrap();
        let app = "Herdr".parse().unwrap();
        assert_eq!(cli.dictation(), Some(DictationCommand::Dictate(Some(&app))));
        assert!(!format!("{cli:?}").contains("Herdr"));
        for others in [
            &[][..],
            &["--dictate-stop"],
            &["--dictate-cancel"],
            &["--list-engines"],
            &["--list-models"],
            &["--transcribe-file", "x.wav"],
            &["--aec-replay", "x.wav"],
            &["--summarize-meeting", "id"],
            &["--compact-meeting", "id"],
        ] {
            assert!(named(others).is_err(), "{others:?}");
        }
        for alone in [&["--app", "Herdr"][..], &["--app=Herdr"]] {
            let args = [&["souffle"], alone].concat();
            let args = args.into_iter().map(String::from).collect();
            assert_eq!(dispatch(args), Some(1), "{alone:?}");
        }
    }

    /// Refused by the parser, before anything reaches a socket.
    #[test]
    fn invalid_dictation_arguments_fail() {
        let too_long = format!("--app={}", "a".repeat(101));
        for invalid in ["--dictate-stop", "--app", "--app=", too_long.as_str()] {
            for json in [&["--json"][..], &[]] {
                let args = ["souffle", "--dictate", invalid].into_iter();
                let args = args.chain(json.iter().copied()).map(String::from).collect();
                assert_eq!(dispatch(args), Some(1), "{invalid}");
            }
        }
    }

    #[test]
    fn has_headless_flag_detects_transcribe_file() {
        let args = vec![
            "souffle".to_string(),
            "--transcribe-file".to_string(),
            "x.wav".to_string(),
        ];
        assert!(has_headless_flag(&args));
    }

    #[test]
    fn has_headless_flag_detects_equals_form() {
        let args = vec!["souffle".to_string(), "--transcribe-file=x.wav".to_string()];
        assert!(has_headless_flag(&args));
    }

    #[test]
    fn has_headless_flag_detects_list_models() {
        let args = vec!["souffle".to_string(), "--list-models".to_string()];
        assert!(has_headless_flag(&args));
    }

    #[test]
    fn has_headless_flag_detects_list_engines() {
        let args = vec!["souffle".to_string(), "--list-engines".to_string()];
        assert!(has_headless_flag(&args));
    }

    #[test]
    fn has_headless_flag_false_for_normal_launch() {
        let args = vec!["souffle".to_string()];
        assert!(!has_headless_flag(&args));
    }

    #[test]
    fn has_headless_flag_false_for_finder_psn_arg() {
        // macOS Finder/launchd can pass a process-serial-number arg; this must
        // never be mistaken for a headless request.
        let args = vec!["souffle".to_string(), "-psn_0_123456".to_string()];
        assert!(!has_headless_flag(&args));
    }

    #[test]
    fn dispatch_returns_none_without_headless_flag() {
        let args = vec!["souffle".to_string(), "-psn_0_123456".to_string()];
        assert_eq!(dispatch(args), None);
    }

    #[test]
    fn dispatch_returns_none_for_bare_launch() {
        let args = vec!["souffle".to_string()];
        assert_eq!(dispatch(args), None);
    }

    // ── CliArgs parsing ─────────────────────────────────────────────

    // SOU-371 AC4
    #[test]
    fn flags_without_an_engine_use_the_default_one() {
        let cli = CliArgs::try_parse_from([
            "souffle",
            "--transcribe-file",
            "in.wav",
            "--backend",
            "onnx-ort",
        ])
        .unwrap();
        let (profile, source) = resolve_cli_profile(&cli).unwrap();
        assert_eq!(profile, crate::engine::default_transcription_profile());
        assert_eq!(profile.engine_id, "cohere");
        assert_eq!(source.as_str(), "flags");
    }

    #[test]
    fn parses_transcribe_file_with_overrides() {
        let args = [
            "souffle",
            "--transcribe-file",
            "in.wav",
            "--engine",
            "whisper",
            "--model",
            "turbo",
            "--backend",
            "whisper-rs",
            "--json",
            "--repeat",
            "3",
        ];
        let cli = CliArgs::try_parse_from(args).unwrap();
        assert_eq!(cli.transcribe_file, Some(PathBuf::from("in.wav")));
        assert_eq!(cli.engine.as_deref(), Some("whisper"));
        assert_eq!(cli.model.as_deref(), Some("turbo"));
        assert_eq!(cli.backend.as_deref(), Some("whisper-rs"));
        assert!(cli.json);
        assert_eq!(cli.repeat, 3);
        assert!(cli.is_headless());
    }

    #[test]
    fn repeat_defaults_to_one() {
        let cli = CliArgs::try_parse_from(["souffle", "--transcribe-file", "in.wav"]).unwrap();
        assert_eq!(cli.repeat, 1);
    }

    #[test]
    fn list_models_flag_is_headless() {
        let cli = CliArgs::try_parse_from(["souffle", "--list-models"]).unwrap();
        assert!(cli.is_headless());
    }

    #[test]
    fn plain_parse_without_flags_is_not_headless() {
        let cli = CliArgs::try_parse_from(["souffle"]).unwrap();
        assert!(!cli.is_headless());
    }

    #[test]
    fn compression_cli_actions_parse_overrides_without_stealing_finder_launch() {
        let args = [
            "souffle",
            "--compact-meeting",
            "fixture",
            "--database",
            "/tmp/fixture.db",
            "--json",
        ];
        let cli = CliArgs::try_parse_from(args).unwrap();
        assert!(cli.is_headless());
        assert_eq!(cli.compact_meeting.as_deref(), Some("fixture"));
        assert!(has_headless_flag(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        ));
        assert!(
            CliArgs::try_parse_from([
                "souffle",
                "--summarize-meeting",
                "m",
                "--summary-compression",
                "maybe"
            ])
            .is_err()
        );
        assert!(!has_headless_flag(&["souffle".into(), "-psn_0_1".into()]));
    }
    // ── WAV loading ─────────────────────────────────────────────────

    #[test]
    fn load_wav_reads_i16_mono() {
        let dir = tempfile::tempdir().unwrap();
        let samples = vec![0.0f32, 0.5, -0.5, 0.25];
        let path = write_wav(
            dir.path(),
            "i16.wav",
            16_000,
            hound::SampleFormat::Int,
            16,
            1,
            &samples,
        );
        let wav = load_wav(&path).unwrap();
        assert_eq!(wav.sample_rate, 16_000);
        assert_eq!(wav.samples.len(), 4);
        assert!((wav.samples[1] - 0.5).abs() < 0.01);
    }

    #[test]
    fn load_wav_reads_f32_mono() {
        let dir = tempfile::tempdir().unwrap();
        let samples = vec![0.1f32, -0.2, 0.3];
        let path = write_wav(
            dir.path(),
            "f32.wav",
            24_000,
            hound::SampleFormat::Float,
            32,
            1,
            &samples,
        );
        let wav = load_wav(&path).unwrap();
        assert_eq!(wav.sample_rate, 24_000);
        assert_eq!(wav.samples.len(), 3);
        assert!((wav.samples[0] - 0.1).abs() < 1e-6);
    }

    #[test]
    fn load_wav_rejects_multichannel() {
        let dir = tempfile::tempdir().unwrap();
        let samples = vec![0.0f32; 8];
        let path = write_wav(
            dir.path(),
            "stereo.wav",
            16_000,
            hound::SampleFormat::Int,
            16,
            2,
            &samples,
        );
        let err = load_wav(&path).unwrap_err();
        assert!(err.contains("channels"));
    }

    #[test]
    fn load_wav_missing_file_errors() {
        let err = load_wav(Path::new("/nonexistent/path/does-not-exist.wav")).unwrap_err();
        assert!(err.contains("Failed to open WAV"));
    }

    // ── Resampling ──────────────────────────────────────────────────

    #[test]
    fn resample_noop_when_rates_match() {
        let samples = vec![0.1f32, 0.2, 0.3];
        let out = resample_to_engine_rate(samples.clone(), 16_000, 16_000);
        assert_eq!(out, samples);
    }

    #[test]
    fn resample_produces_output_for_different_rate() {
        let samples = vec![0.1f32; 4000];
        let out = resample_to_engine_rate(samples, 16_000, 24_000);
        assert!(!out.is_empty());
    }

    // ── silence suffix / stats ──────────────────────────────────────

    #[test]
    fn silence_suffix_scales_with_engine_rate() {
        assert_eq!(silence_suffix_samples(24_000), SILENCE_SUFFIX_SAMPLES);
        assert_eq!(silence_suffix_samples(16_000), 24_000);
    }

    #[test]
    fn median_odd_count() {
        assert_eq!(median(&[1.0, 2.0, 3.0]), 2.0);
    }

    #[test]
    fn median_even_count() {
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), 2.5);
    }

    #[test]
    fn median_empty() {
        assert_eq!(median(&[]), 0.0);
    }

    #[test]
    fn summarize_runs_best_and_median() {
        let runs = vec![
            RunStat {
                wall_ms: 100.0,
                rtf: 2.0,
            },
            RunStat {
                wall_ms: 50.0,
                rtf: 4.0,
            },
            RunStat {
                wall_ms: 75.0,
                rtf: 3.0,
            },
        ];
        let summary = summarize_runs(&runs);
        assert_eq!(summary.best_wall_ms, 50.0);
        assert_eq!(summary.median_wall_ms, 75.0);
        assert_eq!(summary.best_rtf, 4.0);
        assert_eq!(summary.median_rtf, 3.0);
    }

    // ── Orchestration against MockEngine ─────────────────────────────

    #[test]
    fn run_transcription_joins_segments_and_times_the_run() {
        let mut engine = MockEngine::new()
            .with_transcribe_response(Ok(vec![segment("hello")]), 1)
            .with_flush_response(Ok(vec![segment("world")]));
        let pcm = vec![0.1f32; crate::constants::MIMI_FRAME_SIZE * 2];

        let outcome = run_transcription(&mut engine, &pcm, 1).unwrap();

        assert_eq!(outcome.text, "hello world");
        assert_eq!(outcome.runs.len(), 1);
        assert!(outcome.runs[0].wall_ms >= 0.0);
        assert!(outcome.audio_seconds > 0.0);
    }

    fn preview(text: &str) -> TranscriptionSegment {
        TranscriptionSegment {
            is_final: false,
            ..segment(text)
        }
    }

    /// One `(transcribe calls, flush)` script for a run of the mock engine.
    type Pass = (Vec<Vec<TranscriptionSegment>>, Vec<TranscriptionSegment>);

    /// The last text of a run per pass. `run_transcription` always appends the
    /// silence suffix, so each pass gets one call per frame of it.
    fn transcribe_passes(passes: Vec<Pass>) -> String {
        let calls = silence_suffix_samples(crate::constants::SAMPLE_RATE)
            .div_ceil(crate::constants::MIMI_FRAME_SIZE);
        let repeat = passes.len() as u32;
        let mut engine = MockEngine::new();
        for (mut transcribed, flushed) in passes {
            assert!(transcribed.len() <= calls);
            transcribed.resize(calls, vec![]);
            engine
                .transcribe_responses
                .extend(transcribed.into_iter().map(Ok));
            engine.flush_responses.push_back(Ok(flushed));
        }
        run_transcription(&mut engine, &[], repeat).unwrap().text
    }

    // SOU-386 AC1, AC2: one preview per word, closed when the next word opens
    // and by the flush for the last one.
    #[test]
    fn kyutai_word_previews_stay_out_of_the_text() {
        let text = transcribe_passes(vec![(
            vec![
                vec![preview("bonjour")],
                vec![segment("bonjour"), preview("tout")],
                vec![segment("tout"), preview("le")],
            ],
            vec![segment("le"), preview("monde"), segment("monde")],
        )]);
        assert_eq!(text, "bonjour tout le monde");
    }

    // SOU-386 AC1, AC2: Whisper and Parakeet preview the growing window, then
    // withdraw the preview and decode the window again.
    #[test]
    fn batch_window_previews_stay_out_of_the_text() {
        let text = transcribe_passes(vec![(
            vec![
                vec![preview("the first")],
                vec![preview("the first window")],
                vec![preview(""), segment("The first window.")],
                vec![preview("and the")],
            ],
            vec![preview(""), segment("And the tail.")],
        )]);
        assert_eq!(text, "The first window. And the tail.");
    }

    // SOU-386 AC1, AC2: Apple Speech revises a phrase until its final result.
    #[test]
    fn apple_speech_revisions_stay_out_of_the_text() {
        let text = transcribe_passes(vec![(
            vec![
                vec![preview("see"), preview("see you")],
                vec![segment("See you tomorrow."), preview("at")],
            ],
            vec![preview("at nine"), segment("At nine."), preview("")],
        )]);
        assert_eq!(text, "See you tomorrow. At nine.");
    }

    // SOU-386 AC3
    #[test]
    fn repeated_passes_do_not_share_text() {
        let text = transcribe_passes(vec![
            (
                vec![vec![preview("one")], vec![segment("one")]],
                vec![segment("first tail")],
            ),
            (
                vec![vec![preview("two")], vec![segment("two")]],
                vec![segment("second tail")],
            ),
        ]);
        assert_eq!(text, "two second tail");
    }

    #[test]
    fn run_transcription_repeats_and_resets_state_between_runs() {
        let mut engine = MockEngine::new()
            .with_transcribe_response(Ok(vec![]), 1)
            .with_flush_response(Ok(vec![]));
        let pcm = vec![0.0f32; 100];

        let outcome = run_transcription(&mut engine, &pcm, 3).unwrap();

        assert_eq!(outcome.runs.len(), 3);
    }

    #[test]
    fn run_transcription_zero_repeat_runs_once() {
        let mut engine = MockEngine::new().with_flush_response(Ok(vec![]));
        let pcm = vec![0.0f32; 100];

        let outcome = run_transcription(&mut engine, &pcm, 0).unwrap();

        assert_eq!(outcome.runs.len(), 1);
    }

    #[test]
    fn run_transcription_propagates_transcribe_error() {
        let mut engine = MockEngine::new().with_transcribe_response(
            Err(crate::engine::EngineError::InferenceError("boom".into())),
            1,
        );
        let pcm = vec![0.0f32; crate::constants::MIMI_FRAME_SIZE];

        let result = run_transcription(&mut engine, &pcm, 1);

        assert!(result.is_err());
    }

    #[test]
    fn run_transcription_empty_audio_still_flushes() {
        let mut engine = MockEngine::new().with_flush_response(Ok(vec![segment("flushed")]));
        let outcome = run_transcription(&mut engine, &[], 1).unwrap();
        assert_eq!(outcome.text, "flushed");
        assert_eq!(outcome.audio_seconds, 0.0);
    }
}
