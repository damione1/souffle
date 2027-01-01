//! The command line, by domains: `souffle dictate start`, `souffle transcribe`,
//! `souffle meeting list`. Its help has to be enough to use it.
//!
//! Transcription drives the same engine trait
//! (`crate::engine::TranscriptionEngine`) used by the app, on the calling
//! thread, with no audio capture, window or speech model download. It doubles
//! as a performance regression harness via `--repeat`. `meeting compact` may
//! download the compression model.
//!
//! The binary is the app too: `try_run_headless` is called from `main` before
//! the app boots, and [`Launch`] tells a command from an app that macOS starts.

mod meetings;

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::constants::{SAMPLE_RATE_F64, SILENCE_SUFFIX_SAMPLES};
use crate::dictation_client::command::{self, DictationCommand, OutputFormat};
use crate::dictation_client::{AppName, ErrorCode};
use crate::engine::{
    TranscriptionEngine, TranscriptionProfile, TranscriptionSegment, collapse_whitespace,
    fallback_transcription_profile, resolve_transcription_profile, transcription_engine_catalog,
};
use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CompressionOverride {
    On,
    Off,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SummaryProviderArg {
    Auto,
    AppleIntelligence,
    Ollama,
}

const ROOT_HELP: &str = r#"A dictation, from start to end:
  souffle dictate start   Records while someone speaks, waits until the dictation ends, then
                          prints the text.
  souffle dictate stop    Ends the dictation, from another terminal or program. The shortcut
                          of Soufflé ends it too.
  Soufflé must be open, with "Let other programs start a dictation" turned on in its
  Settings, System, Command line. Before you run `start` in the background, read the rules in
  `souffle dictate start --help`.

More examples:
  souffle transcribe recording.wav
  souffle meeting list --limit 5
  souffle models list --json

Add --help to any command to see what it needs, what it prints and its exit codes:
  souffle dictate start --help"#;

const DICTATE_HELP: &str = r#"The simplest way is to run `souffle dictate start` in the foreground. It waits until the
dictation ends, by the shortcut of Soufflé or by `stop` from another terminal or program, then
prints the text.

`souffle dictate start --help` says what to turn on in Soufflé first, and has the rules to run
it in the background."#;

const START_HELP: &str = r#"Before the first dictation:
  Soufflé must be open: this command never opens it.
  In Soufflé, open Settings, System, Command line, and turn on
  "Let other programs start a dictation". It is off by default.

While it runs:
  This command waits until the dictation ends, however long it lasts. Silence does not end
  it. Any of these does:
    souffle dictate stop      from another process
    souffle dictate cancel    from another process, and the text is lost
    the dictation shortcut of Soufflé, or its overlay
  Ctrl+C when it runs in the foreground, or ending its process (SIGTERM), stops the recording
  too, without a result: the text goes to the history of Soufflé.

Output:
  The text is printed here, not by `stop`: on stdout, followed by a line break and nothing
  else. It is neither pasted nor copied. The reason of a failure goes to stderr.
  With --json, stdout gets one JSON-RPC 2.0 message per line, and the last one holds the
  text or the error:
    {"jsonrpc":"2.0","method":"dictation.state","params":{"state":"recording"}}
    {"jsonrpc":"2.0","method":"dictation.partial","params":{"confirmed":"see you","provisional":"tues"}}
    {"jsonrpc":"2.0","id":1,"result":{"text":"See you Tuesday."}}

Examples:
  souffle dictate start
  souffle dictate start --app "Visual Studio Code"

In the background:
  - Keep the process of `start`: its output and its exit code are the result.
  - Send `stop` once the person has finished speaking. With --json, wait for the "recording"
    state first: an earlier `stop` can end nothing, or cut the dictation short.
  - `stop` ends the dictation of any program. Do not send it once `start` has ended, or after
    its "finalizing" state. When several programs dictate, the person should end the dictation
    with the shortcut or the overlay, since `stop` can reach the next one.
  - If `stop` fails, end the process of `start` (SIGTERM): this ends its own dictation only."#;

const STOP_HELP: &str = r#"It returns without waiting for the text, which `souffle dictate start` prints when it is ready.
It ends the dictation of any program, not only yours, but never one started in Soufflé itself."#;

const CANCEL_HELP: &str = r#"`souffle dictate start` then ends without a text, with the exit code 7.
It only ends a dictation that `souffle dictate start` or another program started."#;

const TRANSCRIBE_HELP: &str = r#"The WAV file must be mono, 16-bit PCM or 32-bit float, at any sample rate. To convert another
file: ffmpeg -i input.m4a -ac 1 output.wav
The speech model must already be downloaded, from Soufflé. Soufflé does not have to be open.
Without --engine, --model and --backend, the model chosen in Soufflé is used. With any of
them, that choice is ignored: the engine is then `cohere` unless given, and the model and the
backend the default ones of the engine.

Output, on stdout:
  The engine and the timings, an empty line, then the text.
  With --json, one object on one line: text, audio_seconds, engine, model, backend,
  profile_source and runs.

Examples:
  souffle transcribe recording.wav --json
  souffle transcribe recording.wav --engine whisper --repeat 5

Exit codes:
  0  The text was printed
  1  Wrong command line, unknown or missing model, or unreadable file
  2  The transcription failed"#;

const MEETING_HELP: &str =
    r#"The id of a meeting comes from `souffle meeting list`. `list` and `show` only read."#;

const LIST_MEETINGS_HELP: &str = r#"Newest first, and all of them without --limit. Soufflé does not have to be open, and nothing is
changed: the database is opened read-only.
DATE is a day (2026-03-09) or a date and time (2026-03-09T14:30, 2026-03-09T14:30:00+01:00), in
UTC without an offset. A day alone means midnight, when it starts: for the meetings of March 9,
use --from 2026-03-09 --to 2026-03-10.

Output, on stdout:
  One line per meeting: id, start in UTC, duration, title. The duration of a meeting that is
  still being recorded is "in progress". Without any meeting, nothing.
  With --json, an array on one line, of objects: id, title, started_at, ended_at, is_ongoing,
  duration_seconds, participants, has_summary, has_compact, has_notes. While a meeting is
  recorded, ended_at is null and is_ongoing is true.

Examples:
  souffle meeting list --limit 5
  souffle meeting list --from 2026-03-01 --to 2026-04-01 --json

Exit codes:
  0  The list was printed, even empty
  1  Wrong command line, or missing or unreadable database"#;

const SHOW_HELP: &str = r#"The id comes from `souffle meeting list`. Soufflé does not have to be open, and nothing is
changed: the database is opened read-only.
The last sentences of a meeting that is still being recorded may be missing: Soufflé saves them
a few at a time.

Output, on stdout:
  The meeting in Markdown: title, dates in UTC, duration, participants, notes, summary,
  decisions, action items, open questions and transcript, without the empty parts.
  With --json, one object on one line: id, title, started_at, ended_at, is_ongoing,
  duration_seconds, transcript, compact_transcript, summary, structured_summary (decisions,
  action_items, open_questions), notes and metadata (participants, calendar_event_id,
  summary_model, summary_generated_at, segment_count). What is missing is null.

Examples:
  souffle meeting show MEETING_ID > meeting.md
  souffle meeting show MEETING_ID --json

Exit codes:
  0  The meeting was printed
  1  Wrong command line, unknown meeting, or missing or unreadable database"#;

const SUMMARIZE_HELP: &str = r#"Apple Intelligence, or Ollama with a model, must be ready to use.
It waits until the summary is written. The options change this run only, not the settings of
Soufflé. The id of a meeting comes from `souffle meeting list`.

Output, on stdout:
  The meeting with its summary, as JSON. With --json, on one line.

Examples:
  souffle meeting summarize MEETING_ID
  souffle meeting summarize MEETING_ID --summary-provider ollama --json

Exit codes:
  0  The summary was saved
  1  Wrong command line, unknown meeting, or the summary failed"#;

const COMPACT_HELP: &str = r#"The meeting must be stopped. A compact transcript that is up to date is printed as it is.
Otherwise it is written first, and the compression model is downloaded if it is missing
(about 713 MB). The id of a meeting comes from `souffle meeting list`.

Output, on stdout:
  The compact transcript. With --json, an object that also holds model, rate, generated_at,
  is_stale, source_sha256 and approx_tokens.

Exit codes:
  0  The compact transcript was printed
  1  Wrong command line, unknown meeting, or the compaction failed"#;

const LIST_MODELS_HELP: &str = r#"Prints one line per engine, model and backend: their ids, then "installed" or "not installed".
With --json, an array of objects: engine, model, backend, installed.
The ids are the values of --engine, --model and --backend of `souffle transcribe`.

Exit codes:
  0  The list was printed
  1  Wrong command line"#;

const LIST_ENGINES_HELP: &str = r#"Prints one line per engine: its id, then its name. With --json, an array of objects: id, label.
The id is the value of --engine of `souffle transcribe`.

Exit codes:
  0  The list was printed
  1  Wrong command line"#;

/// Dictate, transcribe audio files, read and summarize meetings with Soufflé, on this Mac
#[derive(Parser, Debug)]
#[command(
    name = "souffle",
    version = crate::update_check::version_label(),
    propagate_version = true,
    override_usage = "souffle <COMMAND>",
    after_help = ROOT_HELP,
    disable_help_subcommand = true,
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true
)]
struct CliArgs {
    #[command(subcommand)]
    action: Option<Action>,
    #[command(flatten)]
    published: PublishedOptions,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum Action {
    /// Record the microphone through Soufflé and get the text: start, stop, cancel
    #[command(subcommand, after_help = DICTATE_HELP)]
    Dictate(DictateAction),
    /// Transcribe a WAV file and print the text
    #[command(after_help = TRANSCRIBE_HELP)]
    Transcribe(Transcription),
    /// Work on the meetings stored in Soufflé: list, show, summarize, compact
    #[command(subcommand, after_help = MEETING_HELP)]
    Meeting(MeetingAction),
    /// See the speech models and which ones are installed: list
    #[command(subcommand)]
    Models(ModelsAction),
    /// See the speech engines: list
    #[command(subcommand)]
    Engines(EnginesAction),
    /// A developer tool, only reached by its published option.
    #[command(skip)]
    ReplayAec { wav: PathBuf, json: bool },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum DictateAction {
    /// Start recording, wait until the dictation ends, then print its text
    #[command(after_help = format!("{START_HELP}\n\n{}", command::exit_codes("The text was printed.", &ErrorCode::ALL)))]
    Start {
        /// Name of the app the text is for: its per-app rule sets the style of the text [default: the app in front]
        #[arg(long, value_name = "NAME")]
        app: Option<AppName>,
        /// Print the states, the words heard so far and the result, as one JSON message per line
        #[arg(long)]
        json: bool,
    },
    /// End the dictation in progress and keep its text, which `start` prints
    #[command(after_help = format!("{STOP_HELP}\n\n{}", command::exit_codes(ENDED, &ErrorCode::OF_A_REQUEST)))]
    Stop {
        /// Print the answer as one line of JSON, with "active": false when there was nothing to stop
        #[arg(long)]
        json: bool,
    },
    /// End the dictation in progress and drop its text
    #[command(after_help = format!("{CANCEL_HELP}\n\n{}", command::exit_codes(ENDED, &ErrorCode::OF_A_REQUEST)))]
    Cancel {
        /// Print the answer as one line of JSON, with "active": false when there was nothing to cancel
        #[arg(long)]
        json: bool,
    },
}

const ENDED: &str =
    r#"Done. With no such dictation, stderr says so, or "active" is false with --json."#;

#[derive(Args, Debug, PartialEq, Eq)]
struct Transcription {
    /// The file to transcribe
    wav: PathBuf,
    /// Engine id, from `souffle engines list`
    #[arg(long, value_name = "ID")]
    engine: Option<String>,
    /// Model id, from `souffle models list`
    #[arg(long, value_name = "ID")]
    model: Option<String>,
    /// Backend id, from `souffle models list`
    #[arg(long, value_name = "ID")]
    backend: Option<String>,
    /// Transcribe the file N times, to measure the speed. The model is loaded once
    #[arg(long, value_name = "N", default_value_t = 1)]
    repeat: u32,
    /// Print JSON instead of text
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum MeetingAction {
    /// List the meetings, newest first
    #[command(after_help = LIST_MEETINGS_HELP)]
    List(meetings::Listing),
    /// Print a meeting: its notes, summary and transcript
    #[command(after_help = SHOW_HELP)]
    Show(meetings::Showing),
    /// Summarize a meeting, save the summary with it and print the meeting
    #[command(after_help = SUMMARIZE_HELP)]
    Summarize {
        #[command(flatten)]
        meeting: StoredMeeting,
        #[command(flatten)]
        overrides: SummaryOverrides,
    },
    /// Save and print a shorter transcript of a stopped meeting (experimental)
    #[command(after_help = COMPACT_HELP)]
    Compact(StoredMeeting),
}

#[derive(Args, Debug, PartialEq, Eq)]
struct StoredMeeting {
    /// The id of the meeting
    id: String,
    /// Database to read and write [default: SOUFFLE_DB, then the one of Soufflé]
    #[arg(long, value_name = "PATH")]
    database: Option<PathBuf>,
    /// Print the result as JSON on one line
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug, PartialEq, Eq)]
struct SummaryOverrides {
    /// Summary model: apple-intelligence, or the name of an Ollama model
    #[arg(long, value_name = "ID")]
    summary_model: Option<String>,
    /// Provider that picks the model when --summary-model is not given
    #[arg(long, value_enum, value_name = "PROVIDER")]
    summary_provider: Option<SummaryProviderArg>,
    /// Compress a long transcript before it is summarized
    #[arg(long, value_enum, value_name = "SWITCH")]
    summary_compression: Option<CompressionOverride>,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum ModelsAction {
    /// List every model and whether it is installed
    #[command(after_help = LIST_MODELS_HELP)]
    List {
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum EnginesAction {
    /// List every engine
    #[command(after_help = LIST_ENGINES_HELP)]
    List {
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

impl Action {
    fn json(&self) -> bool {
        match self {
            Self::Dictate(
                DictateAction::Start { json, .. }
                | DictateAction::Stop { json }
                | DictateAction::Cancel { json },
            )
            | Self::Transcribe(Transcription { json, .. })
            | Self::Meeting(
                MeetingAction::List(meetings::Listing { json, .. })
                | MeetingAction::Show(meetings::Showing { json, .. })
                | MeetingAction::Summarize {
                    meeting: StoredMeeting { json, .. },
                    ..
                }
                | MeetingAction::Compact(StoredMeeting { json, .. }),
            )
            | Self::Models(ModelsAction::List { json })
            | Self::Engines(EnginesAction::List { json })
            | Self::ReplayAec { json, .. } => *json,
        }
    }
}

/// The options of the versions that had no commands. Programs use them: they
/// keep working, combinations included, and stay out of the help.
#[derive(Args, Debug)]
struct PublishedOptions {
    #[arg(long, hide = true, conflicts_with_all = ["summarize_meeting", "transcribe_file", "aec_replay", "list_models", "list_engines"])]
    compact_meeting: Option<String>,
    #[arg(long, hide = true, conflicts_with_all = ["transcribe_file", "aec_replay", "list_models", "list_engines"])]
    summarize_meeting: Option<String>,
    #[arg(long, hide = true)]
    database: Option<PathBuf>,
    #[arg(long, hide = true, value_enum)]
    summary_compression: Option<CompressionOverride>,
    #[arg(long, hide = true)]
    summary_model: Option<String>,
    #[arg(long, hide = true, value_enum)]
    summary_provider: Option<SummaryProviderArg>,
    #[arg(long, hide = true, value_name = "WAV")]
    transcribe_file: Option<PathBuf>,
    #[arg(long, hide = true, value_name = "WAV", conflicts_with_all = ["transcribe_file", "list_models", "list_engines"])]
    aec_replay: Option<PathBuf>,
    #[arg(long, hide = true)]
    engine: Option<String>,
    #[arg(long, hide = true)]
    model: Option<String>,
    #[arg(long, hide = true)]
    backend: Option<String>,
    #[arg(long, hide = true)]
    json: bool,
    #[arg(long, hide = true, default_value_t = 1)]
    repeat: u32,
    #[arg(long, hide = true)]
    list_models: bool,
    #[arg(long, hide = true)]
    list_engines: bool,
}

impl PublishedOptions {
    fn action(self) -> Option<Action> {
        let json = self.json;
        let database = self.database;
        let meeting = |id| StoredMeeting { id, database, json };
        if let Some(id) = self.compact_meeting {
            Some(Action::Meeting(MeetingAction::Compact(meeting(id))))
        } else if let Some(id) = self.summarize_meeting {
            Some(Action::Meeting(MeetingAction::Summarize {
                meeting: meeting(id),
                overrides: SummaryOverrides {
                    summary_model: self.summary_model,
                    summary_provider: self.summary_provider,
                    summary_compression: self.summary_compression,
                },
            }))
        } else if let Some(wav) = self.aec_replay {
            Some(Action::ReplayAec { wav, json })
        } else if self.list_engines {
            Some(Action::Engines(EnginesAction::List { json }))
        } else if self.list_models {
            Some(Action::Models(ModelsAction::List { json }))
        } else {
            self.transcribe_file.map(|wav| {
                Action::Transcribe(Transcription {
                    wav,
                    engine: self.engine,
                    model: self.model,
                    backend: self.backend,
                    repeat: self.repeat,
                    json,
                })
            })
        }
    }
}

/// How this process was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// Through a link outside of the bundle.
    Command,
    /// By macOS, which uses the path in the bundle, or as a bare `cargo run`
    /// binary.
    App,
}

impl Launch {
    /// `exe` is the path this process was started by: macOS does not resolve it.
    fn by(exe: &Path) -> Self {
        if exe.is_symlink() && crate::permissions::app_bundle_path_from_exe(exe).is_none() {
            Self::Command
        } else {
            Self::App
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
    let launch = std::env::current_exe().map_or(Launch::App, |exe| Launch::by(&exe));
    dispatch(launch, &args)
}

#[derive(Debug, PartialEq, Eq)]
enum Reading {
    OpenApp,
    Run(Action),
    Help(String),
    Refused { message: String, json: bool },
}

fn dispatch(launch: Launch, args: &[String]) -> Option<i32> {
    match read(launch, args) {
        Reading::OpenApp => None,
        Reading::Run(action) => Some(match launch {
            Launch::App => run(action),
            Launch::Command => start_again_by_the_real_path(args),
        }),
        Reading::Help(text) => {
            // The reader may have closed the pipe: `souffle | head -1`.
            let _ = write!(std::io::stdout(), "{text}");
            Some(0)
        }
        Reading::Refused { message, json } => Some(refuse(&message, json)),
    }
}

fn refuse(message: &str, json: bool) -> i32 {
    // Its reader may be gone while the one of stdout still waits for the answer.
    let _ = writeln!(std::io::stderr(), "{message}");
    if json {
        command::report_invalid_arguments(&mut std::io::stdout())
    } else {
        1
    }
}

/// Through a link, macOS does not say which bundle this is: a link to Nightly
/// would talk to the released app, and the bundled libraries are not found. Only
/// returns on a failure.
fn start_again_by_the_real_path(args: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;
    let error = match std::env::current_exe().and_then(|exe| exe.canonicalize()) {
        Ok(binary) => std::process::Command::new(binary)
            .args(args.iter().skip(1))
            .exec(),
        Err(error) => error,
    };
    refuse(
        &format!("error: Soufflé cannot be started: {error}"),
        promises_json_errors(args),
    )
}

/// Runs nothing, so tests can read any command line.
fn read(launch: Launch, args: &[String]) -> Reading {
    if launch == Launch::App && !asks_for_a_command(args) {
        return Reading::OpenApp;
    }
    let error = match CliArgs::try_parse_from(args) {
        Ok(cli) => match cli.action.or_else(|| cli.published.action()) {
            Some(action) => return Reading::Run(action),
            None => CliArgs::command().error(ErrorKind::MissingSubcommand, "no command was given"),
        },
        Err(error) => error,
    };
    if error.kind() == ErrorKind::DisplayVersion {
        return Reading::Help(CliArgs::command().render_version());
    }
    if !error.use_stderr() || error.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        return Reading::Help(error.to_string());
    }
    let error = error.to_string();
    // The rest is a usage without the commands and the options to choose from.
    let reason = ["\n\nUsage: ", "\n\nFor more information"]
        .into_iter()
        .fold(error.as_str(), |kept, rest| {
            kept.split(rest).next().unwrap_or(kept)
        });
    Reading::Refused {
        message: format!("{}\n\n{}", reason.trim_end(), choices_at(args).trim_end()),
        json: promises_json_errors(args),
    }
}

/// macOS adds arguments of its own when it starts the app, such as
/// `-psn_0_123456`: one that is not ours never prevents it from opening.
fn asks_for_a_command(args: &[String]) -> bool {
    let is_ours = |arg: &String| {
        let name = option_name(arg);
        matches!(
            name,
            "-h" | "--help"
                | "-V"
                | "--version"
                | "--compact-meeting"
                | "--summarize-meeting"
                | "--transcribe-file"
                | "--aec-replay"
                | "--list-models"
                | "--list-engines"
                | "--app"
        ) || name.starts_with("--dictate") // Never published: refused, not opened.
    };
    from_the_command(args)
        .first()
        .is_some_and(|word| is_domain(word))
        || args.iter().skip(1).any(is_ours)
}

fn is_domain(word: &str) -> bool {
    CliArgs::command().find_subcommand(word).is_some()
}

fn option_name(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(name, _)| name)
}

/// What `args` ask for, past the options of a command typed before it. They are
/// refused there, and the answer is about that command.
fn from_the_command(args: &[String]) -> &[String] {
    let mut rest = args.get(1..).unwrap_or_default();
    loop {
        rest = match rest {
            [app, name, rest @ ..] if app == "--app" && !is_domain(name) => rest,
            [option, rest @ ..] if matches!(option_name(option), "--app" | "--json") => rest,
            _ => return rest,
        };
    }
}

/// What can be typed after the last command that `args` name before they go
/// wrong.
fn choices_at(args: &[String]) -> String {
    let command = from_the_command(args);
    let mut level = CliArgs::command();
    level.build();
    for word in command {
        let Some(next) = level.find_subcommand(word).cloned() else {
            break;
        };
        level = next;
    }
    let name = level.get_bin_name().unwrap_or("souffle").to_owned();
    let mut more = format!("To know more: {name} --help");
    if command.len() + 1 < args.len() {
        more.insert_str(0, "Options go after the command.\n");
    }
    level.after_help(more).render_help().to_string()
}

/// A dictation command with `--json` ends on a JSON line whatever happens, and
/// here clap has not read the arguments.
fn promises_json_errors(args: &[String]) -> bool {
    from_the_command(args)
        .first()
        .is_some_and(|domain| domain == "dictate")
        && args.iter().any(|arg| option_name(arg) == "--json")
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

impl SummaryOverrides {
    fn apply(&self, settings: &mut crate::settings::AppSettings) {
        if let Some(value) = self.summary_compression {
            settings.summary_compression_enabled = match value {
                CompressionOverride::On => true,
                CompressionOverride::Off => false,
            };
        }
        if let Some(provider) = self.summary_provider {
            settings.summary_provider = match provider {
                SummaryProviderArg::Auto => crate::summary::SummaryProviderChoice::Auto,
                SummaryProviderArg::AppleIntelligence => {
                    crate::summary::SummaryProviderChoice::AppleIntelligence
                }
                SummaryProviderArg::Ollama => crate::summary::SummaryProviderChoice::Ollama,
            };
        }
    }
}

/// The database to use when the command line gives `path`.
fn database_path(path: Option<&Path>) -> PathBuf {
    path.map(Path::to_path_buf)
        .or_else(|| std::env::var_os("SOUFFLE_DB").map(PathBuf::from))
        .unwrap_or_else(|| crate::constants::app_data_dir().join(crate::constants::DB_FILENAME))
}

fn run_meeting_action(action: &MeetingAction) -> i32 {
    let (meeting, overrides) = match action {
        MeetingAction::List(listing) => return meetings::list(listing),
        MeetingAction::Show(showing) => return meetings::show(showing),
        MeetingAction::Summarize { meeting, overrides } => (meeting, Some(overrides)),
        MeetingAction::Compact(meeting) => (meeting, None),
    };
    let result = (|| -> Result<serde_json::Value, String> {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicU32, AtomicU64},
        };
        let path = database_path(meeting.database.as_deref());
        let db = Arc::new(crate::db::Database::open(&path)?);
        let mut settings = crate::settings::AppSettings::load_read_only(&db)?;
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
            let id = &meeting.id;
            let Some(overrides) = overrides else {
                let compact =
                    crate::commands::generate_compact_transcript(state, id.clone(), false)
                        .await
                        .map_err(|error| error.to_string())?;
                return serde_json::to_value(compact).map_err(|e| e.to_string());
            };
            overrides.apply(&mut settings);
            let model = match &overrides.summary_model {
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
            if meeting.json {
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

fn run(action: Action) -> i32 {
    init_cli_logging(action.json());
    match action {
        Action::Dictate(action) => dictate(&action),
        Action::Transcribe(transcription) => transcribe(&transcription),
        Action::Meeting(action) => run_meeting_action(&action),
        Action::Models(ModelsAction::List { json }) => list_models(json),
        Action::Engines(EnginesAction::List { json }) => list_engines(json),
        Action::ReplayAec { wav, .. } => replay_aec(&wav),
    }
}

impl DictateAction {
    fn command(&self) -> (DictationCommand<'_>, OutputFormat) {
        let (command, json) = match self {
            Self::Start { app, json } => (DictationCommand::Dictate(app.as_ref()), json),
            Self::Stop { json } => (DictationCommand::Stop, json),
            Self::Cancel { json } => (DictationCommand::Cancel, json),
        };
        let format = if *json {
            OutputFormat::Json
        } else {
            OutputFormat::Text
        };
        (command, format)
    }
}

fn dictate(action: &DictateAction) -> i32 {
    let (command, format) = action.command();
    command::run(
        command,
        format,
        &crate::native::single_instance::socket_path(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

fn replay_aec(wav: &Path) -> i32 {
    match crate::audio::aec_replay::replay_file(wav) {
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
    }
}

fn transcribe(cli: &Transcription) -> i32 {
    let (profile, source) = match resolve_cli_profile(cli) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    if !crate::models::model_exists(&profile) {
        eprintln!(
            "Error: model '{} • {} • {}' is not downloaded. Download it from the app first, or run `souffle models list` to see what's installed.",
            profile.engine_label, profile.model_label, profile.backend_label
        );
        return 1;
    }

    let wav = match load_wav(&cli.wav) {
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

    print_outcome(cli, &profile, source, &outcome);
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
fn resolve_cli_profile(
    cli: &Transcription,
) -> Result<(TranscriptionProfile, ProfileSource), String> {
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
    cli: &Transcription,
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
    use crate::dictation_client::Phase;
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

    // ── Launch / read / dispatch ────────────────────────────────────

    fn args(line: &[&str]) -> Vec<String> {
        [&["souffle"], line]
            .concat()
            .into_iter()
            .map(String::from)
            .collect()
    }

    const LAUNCHES: [Launch; 2] = [Launch::Command, Launch::App];

    #[track_caller]
    fn action(launch: Launch, line: &[&str]) -> Action {
        match read(launch, &args(line)) {
            Reading::Run(action) => action,
            other @ (Reading::OpenApp | Reading::Help(_) | Reading::Refused { .. }) => {
                panic!("{launch:?} {line:?}: {other:?}")
            }
        }
    }

    #[track_caller]
    fn help(launch: Launch, line: &[&str]) -> String {
        match read(launch, &args(line)) {
            Reading::Help(text) => text,
            other @ (Reading::OpenApp | Reading::Run(_) | Reading::Refused { .. }) => {
                panic!("{launch:?} {line:?}: {other:?}")
            }
        }
    }

    #[track_caller]
    fn refusal(launch: Launch, line: &[&str]) -> (String, bool) {
        match read(launch, &args(line)) {
            Reading::Refused { message, json } => (message, json),
            other @ (Reading::OpenApp | Reading::Run(_) | Reading::Help(_)) => {
                panic!("{launch:?} {line:?}: {other:?}")
            }
        }
    }

    /// SOU-444 AC4, AC7. The paths are those macOS gives, measured with a
    /// bundle of our own: `open` always starts the binary in the bundle, even
    /// through a link to the .app, and a link gives its own path.
    #[test]
    fn only_a_link_outside_of_a_bundle_is_a_command() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        // Launch Services writes the "é" in two characters.
        for bundle in ["Soufflé.app", "Souffle\u{301} Nightly.app"] {
            let bundle = dir.path().join(bundle);
            let binary = bundle.join("Contents/MacOS/souffle");
            std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
            std::fs::write(&binary, "").unwrap();
            assert_eq!(Launch::by(&binary), Launch::App);

            let bin = tempfile::tempdir().unwrap();
            let link = bin.path().join("souffle");
            symlink(&binary, &link).unwrap();
            assert_eq!(Launch::by(&link), Launch::Command);
            let other_name = bin.path().join("souffle-nightly");
            symlink(&link, &other_name).unwrap();
            assert_eq!(Launch::by(&other_name), Launch::Command);

            let linked_app = bin.path().join("Linked.app");
            symlink(&bundle, &linked_app).unwrap();
            let binary = linked_app.join("Contents/MacOS/souffle");
            assert_eq!(Launch::by(&binary), Launch::App);

            // A package manager can fill a bundle with links to its store.
            let stored = bin.path().join("Stored.app/Contents/MacOS/souffle");
            std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
            symlink(&link, &stored).unwrap();
            assert_eq!(Launch::by(&stored), Launch::App);
        }
        let built = dir.path().join("target/debug/souffle-slint");
        std::fs::create_dir_all(built.parent().unwrap()).unwrap();
        std::fs::write(&built, "").unwrap();
        assert_eq!(Launch::by(&built), Launch::App);
        assert_eq!(Launch::by(Path::new("/no/such/file")), Launch::App);
    }

    /// SOU-444 AC7.
    #[test]
    fn arguments_macos_adds_never_prevent_the_app_from_opening() {
        for line in [
            &[][..],
            &["-psn_0_123456"],
            &["-AppleLanguages", "(fr)"],
            &["-NSDocumentRevisionsDebugMode", "YES"],
            &["-ApplePersistenceIgnoreState", "YES"],
            &["unknown"],
            &["--unknown"],
            &["--json"],
            // A domain only counts in its place.
            &["-psn_0_123456", "dictate"],
        ] {
            assert_eq!(read(Launch::App, &args(line)), Reading::OpenApp, "{line:?}");
            assert_eq!(dispatch(Launch::App, &args(line)), None, "{line:?}");
        }
        assert_eq!(read(Launch::App, &[]), Reading::OpenApp);
    }

    /// SOU-444 AC1, AC2. Read and never run: the command would talk to the
    /// Soufflé of whoever runs the tests.
    #[test]
    fn a_dictation_is_started_stopped_and_cancelled_by_its_own_commands() {
        let app = "Herdr".parse().unwrap();
        for launch in LAUNCHES {
            for (line, command) in [
                (&["dictate", "start"][..], DictationCommand::Dictate(None)),
                (
                    &["dictate", "start", "--app", "Herdr"],
                    DictationCommand::Dictate(Some(&app)),
                ),
                (&["dictate", "stop"], DictationCommand::Stop),
                (&["dictate", "cancel"], DictationCommand::Cancel),
            ] {
                for (json, format) in [
                    (&[][..], OutputFormat::Text),
                    (&["--json"], OutputFormat::Json),
                ] {
                    let action = action(launch, &[line, json].concat());
                    assert_eq!(action.json(), format == OutputFormat::Json);
                    assert!(!format!("{action:?}").contains("Herdr"));
                    let Action::Dictate(action) = action else {
                        panic!("{line:?}: {action:?}")
                    };
                    assert_eq!(action.command(), (command, format), "{line:?}");
                }
            }
        }
    }

    /// SOU-444 AC3: what each command takes, and nothing else.
    #[test]
    fn an_option_is_only_taken_by_the_commands_that_use_it() {
        let options: [(&[&str], &[&[&str]]); 14] = [
            (&["--app", "Herdr"], &[&["dictate", "start"]]),
            (&["--engine", "x"], &[&["transcribe", "x.wav"]]),
            (&["--model", "x"], &[&["transcribe", "x.wav"]]),
            (&["--backend", "x"], &[&["transcribe", "x.wav"]]),
            (&["--repeat", "2"], &[&["transcribe", "x.wav"]]),
            (
                &["--summary-model", "x"],
                &[&["meeting", "summarize", "id"]],
            ),
            (
                &["--summary-provider", "ollama"],
                &[&["meeting", "summarize", "id"]],
            ),
            (
                &["--summary-compression", "on"],
                &[&["meeting", "summarize", "id"]],
            ),
            (
                &["--database", "x.db"],
                &[
                    &["meeting", "list"],
                    &["meeting", "show", "id"],
                    &["meeting", "summarize", "id"],
                    &["meeting", "compact", "id"],
                ],
            ),
            (&["--from", "2026-03-01"], &[&["meeting", "list"]]),
            (&["--to", "2026-03-01"], &[&["meeting", "list"]]),
            (&["--limit", "5"], &[&["meeting", "list"]]),
            (&["--json"], &COMMANDS),
            (&["--aec-replay", "x.wav"], &[]),
        ];
        for command in COMMANDS {
            for (option, takers) in options {
                let line = [command, option].concat();
                if takers.contains(&command) {
                    action(Launch::Command, &line);
                } else {
                    refusal(Launch::Command, &line);
                }
                // The published options do not mix with the commands.
                refusal(Launch::Command, &[option, command].concat());
            }
        }
    }

    const COMMANDS: [&[&str]; 10] = [
        &["dictate", "start"],
        &["dictate", "stop"],
        &["dictate", "cancel"],
        &["transcribe", "x.wav"],
        &["meeting", "list"],
        &["meeting", "show", "id"],
        &["meeting", "summarize", "id"],
        &["meeting", "compact", "id"],
        &["models", "list"],
        &["engines", "list"],
    ];

    /// SOU-444 AC4, AC5.
    #[test]
    fn an_incomplete_command_lists_what_can_follow() {
        for (line, next) in [
            (
                &[][..],
                &["dictate", "transcribe", "meeting", "models", "engines"][..],
            ),
            (&["dictate"], &["start", "stop", "cancel"]),
            (&["meeting"], &["list", "show", "summarize", "compact"]),
            (&["models"], &["list"]),
            (&["engines"], &["list"]),
        ] {
            let shown = help(Launch::Command, line);
            for name in next {
                let explained = shown.lines().any(|line| {
                    line.trim_start()
                        .strip_prefix(name)
                        .is_some_and(|rest| rest.starts_with("  ") && rest.trim().len() > 10)
                });
                assert!(explained, "{name} in {shown}");
            }
            assert_eq!(dispatch(Launch::Command, &args(line)), Some(0));
            assert_eq!(help(Launch::Command, &[line, &["--help"]].concat()), shown);
            if !line.is_empty() {
                assert_eq!(help(Launch::App, line), shown);
            }
        }
    }

    #[test]
    fn help_and_version_never_open_the_app() {
        for launch in LAUNCHES {
            for flag in ["--help", "-h"] {
                assert!(help(launch, &[flag]).contains("Usage: souffle <COMMAND>"));
                for command in COMMANDS {
                    let shown = help(launch, &[command, &[flag]].concat());
                    let usage = format!(
                        "Usage: souffle {}",
                        command[..command.len().min(2)].join(" ")
                    );
                    let usage = usage.trim_end_matches(" x.wav");
                    assert!(shown.contains(usage), "{shown}");
                }
            }
            for flag in ["--version", "-V"] {
                let version = format!("souffle {}\n", crate::update_check::current_version());
                assert_eq!(help(launch, &[flag]), version);
                assert_eq!(help(launch, &["dictate", flag]), version);
                for command in COMMANDS {
                    assert_eq!(help(launch, &[command, &[flag]].concat()), version);
                }
            }
        }
    }

    #[test]
    fn the_help_of_the_meetings_says_how_to_find_and_read_one() {
        let shown = |command| help(Launch::Command, &["meeting", command, "--help"]);
        for (command, said) in [
            ("list", "all of them without --limit"),
            ("list", "opened read-only"),
            ("list", "is_ongoing"),
            ("list", "\n  0  The list was printed, even empty"),
            ("show", "opened read-only"),
            (
                "show",
                "last sentences of a meeting that is still being recorded may be missing",
            ),
            ("show", "\n  1  Wrong command line, unknown meeting"),
        ] {
            assert!(shown(command).contains(said), "{said}: {}", shown(command));
        }
        for command in ["show", "summarize", "compact"] {
            let shown = shown(command);
            assert!(shown.contains("`souffle meeting list`"), "{shown}");
            assert!(!shown.contains("list_meetings"), "{shown}");
        }
    }

    /// SOU-444 AC6.
    #[test]
    fn what_a_command_does_not_know_is_refused_with_what_to_type() {
        for (line, wrong, next) in [
            (&["unknown"][..], "'unknown'", "  dictate "),
            (&["--unknown"], "'--unknown'", "  dictate "),
            (&["-psn_0_123456"], "'-p'", "  dictate "),
            (&["--json"], "no command", "  dictate "),
            (&["dictate", "unknown"], "'unknown'", "  start "),
            (
                &["dictate", "start", "--unknown"],
                "'--unknown'",
                "--app <NAME>",
            ),
            (&["dictate", "stop", "--app", "Herdr"], "'--app'", "--json"),
            (&["transcribe"], "<WAV>", "--engine <ID>"),
            (&["meeting", "summarize"], "<ID>", "--summary-model <ID>"),
            (&["meeting", "show"], "<ID>", "--database <PATH>"),
            (
                &["meeting", "list", "--from", "yesterday"],
                "'yesterday'",
                "--from <DATE>",
            ),
            (&["meeting", "list", "--limit", "0"], "'0'", "--limit <N>"),
            (&["models", "lits"], "'list'", "  list "),
        ] {
            let (message, json) = refusal(Launch::Command, line);
            assert!(message.starts_with("error: "), "{message}");
            assert!(message.contains(wrong), "{line:?}: {message}");
            assert!(message.contains(next), "{line:?}: {message}");
            assert_eq!(message.matches("Usage: ").count(), 1, "{message}");
            assert_eq!(message.matches("--help").count(), 2, "{message}");
            assert!(!json);
            assert_eq!(dispatch(Launch::Command, &args(line)), Some(1), "{line:?}");
        }
    }

    /// SOU-433: with `--json`, a dictation command ends on a JSON line whatever
    /// happens.
    #[test]
    fn a_wrong_dictation_command_with_json_is_answered_in_json() {
        let too_long = format!("--app={}", "a".repeat(101));
        for launch in LAUNCHES {
            for line in [
                &["dictate", "--json"][..],
                &["dictate", "unknown", "--json"],
                &["dictate", "--json", "start"],
                &["dictate", "stop", "--json", "--app", "Herdr"],
                &["dictate", "start", "--json", "--app"],
                &["dictate", "start", "--json", "--app="],
                &["dictate", "start", "--json", &too_long],
                &["dictate", "stop", "--json=true"],
                &["--json", "dictate", "stop"],
                &["--json=true", "dictate", "stop"],
                &["--json", "--app=Mail", "dictate", "start"],
                &["--app", "Mail", "dictate", "start", "--json"],
                &["--app", "dictate", "start", "--json"],
            ] {
                assert!(refusal(launch, line).1, "{line:?}");
                assert_eq!(dispatch(launch, &args(line)), Some(1), "{line:?}");
                let text: Vec<_> = line
                    .iter()
                    .copied()
                    .filter(|arg| !arg.starts_with("--json"))
                    .collect();
                if ![
                    &["dictate"][..],
                    &["dictate", "start"],
                    &["dictate", "stop"],
                ]
                .contains(&text.as_slice())
                {
                    assert!(!refusal(launch, &text).1, "{text:?}");
                }
            }
            assert!(!refusal(launch, &["models", "list", "--json", "x"]).1);
            assert!(!refusal(launch, &["transcribe", "dictate", "--json", "x"]).1);
        }
    }

    /// SOU-444 AC6: by the path in the bundle, the app does not open either.
    #[test]
    fn an_option_typed_before_its_command_is_refused_with_what_to_type() {
        for launch in LAUNCHES {
            for (line, usage) in [
                (
                    &["--json", "dictate", "cancel", "--help"][..],
                    "souffle dictate cancel [OPTIONS]",
                ),
                (&["--app", "Mail"], "souffle <COMMAND>"),
                (&["--app", "--list-models"], "souffle <COMMAND>"),
            ] {
                let (message, _) = refusal(launch, line);
                assert!(message.starts_with("error: "), "{message}");
                assert!(message.contains("\nOptions go after the command.\n"));
                // Whoever copies a line of it only gets a help.
                let commands: Vec<_> = message
                    .lines()
                    .filter(|line| line.contains("souffle "))
                    .collect();
                let name = usage.rsplit_once(' ').unwrap().0;
                assert_eq!(
                    commands,
                    [
                        format!("Usage: {usage}"),
                        format!("To know more: {name} --help")
                    ]
                );
            }
        }
    }

    /// SOU-444 AC10: never published, so refused rather than kept.
    #[test]
    fn the_dictation_options_that_were_never_published_are_refused() {
        for launch in LAUNCHES {
            for ending in ["", "-stop", "-cancel", "=x"] {
                let option = format!("--dictate{ending}");
                for line in [&[option.as_str()][..], &["--json", &option]] {
                    let (message, _) = refusal(launch, line);
                    assert!(message.contains("  dictate "), "{message}");
                    assert_eq!(dispatch(launch, &args(line)), Some(1), "{line:?}");
                }
            }
        }
    }

    /// SOU-444 AC9: the help is all that a program or a person has.
    #[test]
    fn the_help_of_a_dictation_is_enough_to_run_one() {
        let start = help(Launch::Command, &["dictate", "start", "--help"]);
        let labels = include_str!("../souffle-slint/lang/en/LC_MESSAGES/souffle-slint.po");
        let label = "Let other programs start a dictation";
        assert!(labels.contains(&format!("msgstr \"{label}\"")));
        assert!(labels.contains("msgstr \"COMMAND LINE\""));
        for said in [
            "waits until the dictation ends",
            "printed here, not by `stop`",
            "souffle dictate stop",
            "Settings, System, Command line",
            label,
            "\n  0  ",
            "\n  6  Soufflé is already recording, or transcribing",
        ] {
            assert!(start.contains(said), "{said}: {start}");
        }
        let rules = start.split_whitespace().collect::<Vec<_>>().join(" ");
        let sent = |state| serde_json::to_string(&state).unwrap();
        for rule in [
            "Keep the process of `start`: its output and its exit code are the result.".into(),
            format!(
                "With --json, wait for the {} state first: an earlier `stop` can end nothing, or cut the dictation short.",
                sent(Phase::Recording)
            ),
            format!(
                "ends the dictation of any program. Do not send it once `start` has ended, or after its {} state.",
                sent(Phase::Finalizing)
            ),
            "When several programs dictate, the person should end the dictation with the shortcut or the overlay".into(),
            "If `stop` fails, end the process of `start` (SIGTERM)".into(),
        ] {
            assert!(rules.contains(&rule), "{rule}: {start}");
        }
        let stop = help(Launch::Command, &["dictate", "stop", "--help"]);
        assert!(stop.contains("ends the dictation of any program"), "{stop}");
        for code in ErrorCode::ALL {
            let line = format!("\n  {}  ", code.exit_status());
            assert!(start.contains(&line), "{code:?}: {start}");
        }
        let root = help(Launch::Command, &[]);
        for said in [
            "souffle dictate start",
            "souffle dictate stop",
            "Settings, System, Command line",
            label,
        ] {
            assert!(root.contains(said), "{said}: {root}");
        }
    }

    /// SOU-444 AC8: they do what the commands do, and the help is silent on them.
    #[test]
    fn the_published_options_still_run_the_same_actions() {
        for (published, command) in [
            (&["--list-engines"][..], &["engines", "list"][..]),
            (&["--list-models", "--json"], &["models", "list", "--json"]),
            (&["--transcribe-file=x.wav"], &["transcribe", "x.wav"]),
            (
                &[
                    "--json",
                    "--transcribe-file",
                    "x.wav",
                    "--engine",
                    "e",
                    "--model",
                    "m",
                    "--backend",
                    "b",
                    "--repeat",
                    "3",
                ],
                &[
                    "transcribe",
                    "x.wav",
                    "--engine",
                    "e",
                    "--model",
                    "m",
                    "--backend",
                    "b",
                    "--repeat",
                    "3",
                    "--json",
                ],
            ),
            (
                &["--compact-meeting", "id", "--database", "x.db", "--json"],
                &["meeting", "compact", "id", "--database", "x.db", "--json"],
            ),
            (
                &[
                    "--summarize-meeting",
                    "id",
                    "--summary-model",
                    "m",
                    "--summary-provider",
                    "auto",
                    "--summary-compression",
                    "off",
                    "--database",
                    "x.db",
                ],
                &[
                    "meeting",
                    "summarize",
                    "id",
                    "--summary-model",
                    "m",
                    "--summary-provider",
                    "auto",
                    "--summary-compression",
                    "off",
                    "--database",
                    "x.db",
                ],
            ),
            // Without effect on the action, they were never refused.
            (
                &["--list-models", "--repeat", "2", "--database", "x.db"],
                &["models", "list"],
            ),
            // Together, one wins.
            (&["--list-models", "--list-engines"], &["engines", "list"]),
            (
                &["--transcribe-file", "x.wav", "--list-models"],
                &["models", "list"],
            ),
            (
                &["--transcribe-file", "x.wav", "--list-engines"],
                &["engines", "list"],
            ),
        ] {
            for launch in LAUNCHES {
                assert_eq!(action(launch, published), action(launch, command));
            }
        }
        for command in [
            &[][..],
            &["dictate"],
            &["dictate", "start"],
            &["transcribe"],
            &["meeting"],
        ] {
            let shown = help(Launch::Command, &[command, &["--help"]].concat());
            for published in [
                "--compact",
                "--summarize",
                "--transcribe-file",
                "--aec",
                "--list",
                "--dictate",
            ] {
                assert!(!shown.contains(published), "{published}: {shown}");
            }
        }
    }

    #[test]
    fn published_actions_that_exclude_each_other_are_still_refused() {
        let meeting = [
            &["--compact-meeting", "id"][..],
            &["--summarize-meeting", "id"],
        ];
        let replay = &["--aec-replay", "x.wav"][..];
        let others = [
            &["--transcribe-file", "y.wav"][..],
            &["--list-models"],
            &["--list-engines"],
        ];
        let mut pairs = vec![
            (meeting[0], meeting[1]),
            (meeting[0], replay),
            (meeting[1], replay),
        ];
        for other in others {
            pairs.extend([meeting[0], meeting[1], replay].map(|action| (action, other)));
        }
        for launch in LAUNCHES {
            for json in [false, true] {
                let option = if json { &["--json"][..] } else { &[] };
                let wav = "x.wav".into();
                assert_eq!(
                    action(launch, &[replay, option].concat()),
                    Action::ReplayAec { wav, json }
                );
            }
            for (one, other) in &pairs {
                refusal(launch, &[*one, *other].concat());
                refusal(launch, &[*other, *one].concat());
            }
        }
    }

    #[test]
    fn aec_replay_flag_dispatches_without_loading_models_or_settings() {
        let line = args(&["--aec-replay=/missing/pre-aec.wav"]);
        assert_eq!(dispatch(Launch::App, &line), Some(1));
    }

    // ── CliArgs parsing ─────────────────────────────────────────────

    // SOU-371 AC4
    #[test]
    fn flags_without_an_engine_use_the_default_one() {
        let Action::Transcribe(transcription) = action(
            Launch::Command,
            &["transcribe", "in.wav", "--backend", "onnx-ort"],
        ) else {
            panic!("a transcription")
        };
        let (profile, source) = resolve_cli_profile(&transcription).unwrap();
        assert_eq!(profile, crate::engine::default_transcription_profile());
        assert_eq!(profile.engine_id, "cohere");
        let help = help(Launch::Command, &["transcribe", "--help"]);
        assert!(help.contains(&format!("`{}` unless given", profile.engine_id)));
        assert_eq!(source.as_str(), "flags");
    }

    #[test]
    fn a_transcription_reads_its_options() {
        let line = [
            "transcribe",
            "in.wav",
            "--engine",
            "whisper",
            "--model",
            "turbo",
            "--backend",
            "whisper-rs",
        ];
        let expected = Transcription {
            wav: "in.wav".into(),
            engine: Some("whisper".into()),
            model: Some("turbo".into()),
            backend: Some("whisper-rs".into()),
            repeat: 1,
            json: false,
        };
        assert_eq!(action(Launch::Command, &line), Action::Transcribe(expected));
        refusal(
            Launch::Command,
            &[
                "meeting",
                "summarize",
                "m",
                "--summary-compression",
                "maybe",
            ],
        );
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
