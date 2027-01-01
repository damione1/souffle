# Architecture

Soufflé is a macOS app for Apple Silicon written in Rust, with a native [Slint](https://slint.dev/) interface and a small amount of Swift for the floating recording overlay, Apple Speech and Apple Intelligence. Everything runs in one process except the read-only MCP sidecar, the [Apple Intelligence helpers](#apple-intelligence-helpers) and the process that [holds a media pause](#pausing-what-plays).

This document describes the parts that are expensive to rediscover: who owns what, which thread does what, and the rules that keep the app from freezing or losing a transcript. It names files and symbols, never line numbers. For how to build and check a change, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Workspace

The Cargo workspace lives in `app/`.

| Crate | Path | Role |
|---|---|---|
| `souffle` (lib `souffle_lib`) | `app/src` | The backend: audio capture, engines, pipeline, state machine, database, commands, native macOS surfaces. Also the command line (`cli.rs`). |
| `souffle-slint` | `app/souffle-slint` | The app binary: Slint UI (`ui/*.slint`), its Rust controllers (`src/`), translations (`lang/`). |
| `souffle-schema` | `app/souffle-schema` | What the app and the MCP sidecar must agree on: SQL identifiers, `SCHEMA_VERSION`, shared row shapes, the paragraph grouper, socket and database file names. |
| `souffle-mcp` | `app/souffle-mcp` | The MCP server shipped in the bundle. Reads the database read-only over stdio. Its queries (`db.rs`) also serve `souffle meeting list` and `show`. |
| `souffle-typography` | `app/souffle-typography` | Bundled fonts and the typography contract the Slint build script validates. |
| `tts-fixtures`, `aec-probe` | `app/tts-fixtures`, `app/aec-probe` | Developer tools: spoken-audio fixtures for the engine tests, and an echo cancellation probe. Never shipped. |

Swift sources and their C headers live in `app/swift` and are linked into `souffle_lib` by `app/build.rs`. Packaging, signing and notarization are `scripts/bundle-macos.sh`.

The backend does not know about Slint. The UI calls backend functions directly (`souffle_lib::commands::*`) and reads state through plain Slint properties and callbacks: there is no IPC, no serialization and no generated binding layer between them. When backend code has to reach the window (tray menu, global shortcut, overlay stop button), it goes through `native::bridge::dispatch`, described below.

### Main modules of `app/src`

| Module | Role |
|---|---|
| `bootstrap` | Brings up the whole app: database, audio thread, engine actor, tray, overlay, schedulers. Returns the shared `Arc<AppState>`. When the audio thread, the engine actor or the database cannot start, `startup_failure` logs the error, shows an alert and exits. |
| `state`, `state_machine` | `AppState` (every shared handle) and `AppStateMachine`, the single authority on what the app is doing. |
| `audio` | Capture (`capture.rs`), system audio tap, mixer and echo cancellation, resampler, device watching, meeting recorder, and the reader of the audio files the user chooses (`file_reader.rs`). |
| `pipeline` | The engine actor (`actor.rs`), its session modes and its audio file job (`actor/file.rs`), health and meeting idle detection. |
| `engine` | The `TranscriptionEngine` trait and its implementations: Kyutai, Whisper, Parakeet, Cohere, GigaAM, Apple Speech. |
| `filter` | Audio filters (Silero VAD) and text filters (dictionary, fillers, whitespace). |
| `commands` | Everything the UI can ask for: start and stop sessions, settings, meetings, models, data. |
| `session` | What a recording session does below its commands: the capture and engine start and stop sequences, the per-segment callbacks, the stop a system sleep asks for. |
| `system_sleep` | Counts the Mac's sleeps, so a dictation that lived through one offers its text instead of pasting it. |
| `next_dictation` | The one dictation asked for while the previous one is still ending: the interface starts it as soon as it can, and a release, Escape, a sleep or a quit forgets it. |
| `media_pause` | Pauses the music or video that plays during a dictation or from the start of a meeting, and gives it back. Off by default. |
| `db` | SQLite access: schema, migrations, meetings, dictation, search. |
| `summary` | Local summaries and compaction (experimental). |
| `dictation_client` | Dictations another program asks for over the local socket: the JSON-RPC messages, the permission, the connections, and the `souffle dictate` commands. |
| `command_link` | Installs, replaces and uninstalls `/usr/local/bin/souffle` from Settings. The only code that asks for the rights of an administrator. |
| `native`, `pill`, `tray` | AppKit integration: app delegate, shortcuts, single instance, the floating overlay, the menu bar item. |
| `main_thread`, `async_runtime` | Hopping onto the AppKit main thread, and the small shared tokio runtime. |

## Threads

The process has a few long-lived threads and many short ones. Long-lived threads are named, so a crash log or a `sample` shows which one it was. To list every named thread in the tree:

```bash
grep -rhoE '\.name\("[a-z-]+"' app/src app/souffle-slint/src | sort -u
```

| Thread | Spawned in | Owns |
|---|---|---|
| main | `souffle-slint/src/main.rs` (`main`) | The Slint event loop and every AppKit object: windows, the overlay panel (Swift), the menu bar item. Runs `bootstrap` before the event loop starts. |
| `audio-capture` | `audio/capture.rs` (`AudioCapture::spawn`) | The microphone stream, the system audio leg, mixing, echo cancellation, resampling, the meeting recorder handoff. Runs at user-interactive QoS. |
| `engine-actor` | `pipeline/actor.rs` (`EngineActorHandle::spawn`) | The transcription engine, outright: creation, model load and unload, inference, teardown. Also VAD gating, text filters and the segment callback. Runs at user-initiated QoS. |
| `system-tap` | `audio/system_tap.rs` | Creation of the CoreAudio process tap that captures system audio. |
| `device-watch`, `input-route` | `audio/device_watch.rs`, `bootstrap.rs` | CoreAudio device notifications, and the thread that reacts to them by switching the microphone. |
| `meeting-recorder` | `audio/recorder.rs` | Opus encoding of meeting audio when retention is on. |
| `native-action-receiver` | `souffle-slint/src/main.rs` | Forwards `NativeAction`s from the backend onto the Slint event loop. |
| `global-hotkey-events`, `tray-icon-events`, `tray-menu-events` | `native/shortcuts.rs`, `tray.rs` | Event loops of the shortcut and menu bar libraries. |
| `single-instance-listener` | `native/single_instance.rs` | The local Unix socket. Accepts each client of the same user and hands it to a thread of its own. While 32 of them have yet to say what they want, it reads the next request itself, for half a second at most. |
| `single-instance-client` | `native/single_instance.rs` | One client: a second launch reopens the window, the MCP sidecar asks for a live meeting flush, and another program asks for a dictation. It has half a second to say which, and is the only thread to write to it. |
| `dictation-client-watch` | `dictation_client/server.rs` | Waits for a program that dictates to hang up. At most eight programs at once. |
| `apple-ai-helper` | `apple_intelligence/dictation_helper.rs` | The helper process that rewrites dictations: start, requests, deadline, idle stop. Started by the first dictation that is rewritten; `apple-ai-requests` and `apple-ai-answers` hold the two pipes of a running process. |
| `media-pause` | `media_pause/mod.rs` (`MediaPause::install`) | What Soufflé paused, and the process that holds it. Commands only send it events, so no recording waits for a pause. |
| tokio runtime | `async_runtime.rs` | Two workers for the calendar, retention and update check schedulers, plus `spawn_blocking` for slow commands. |

Short-lived named threads (`model-download`, `file-transcription`, `feedback-sound`, `mic-open`, `ort-warm`, `quit-*`, and others) do one job and exit. CoreAudio also calls into Rust from its own real-time threads; those callbacks never block and never take a lock that another thread may hold for long.

### Channels

```text
 UI (main thread)                         backend threads
 ----------------                         ---------------
 commands::* ---- AudioCommand (unbounded) ---------> audio-capture
 commands::* ---- EngineCommand (unbounded) --------> engine-actor
                                                          ^
 audio-capture -- AudioMessage (bounded, AUDIO_QUEUE_CAPACITY) --+
 engine-actor --- SegmentCallback -> ProgressChannel -> slint::invoke_from_event_loop -> UI
 any thread ----- native::bridge::dispatch(NativeAction) -> native-action-receiver -> UI
```

All channels are `crossbeam_channel`. The audio queue is bounded on purpose: Metal inference can fall behind real time, and when the queue is full the capture side drops the chunk (`try_send`) and counts it rather than blocking the audio callback. The engine actor reports the count as pipeline health.

## The lock invariant

**Never call a window or AppKit operation while holding an `AppState` mutex.**

Window and AppKit calls dispatch to the main thread and block until it services them (`main_thread::on_main`). The main thread is also where the UI runs commands, and a command may be waiting on that very mutex. Each thread then waits on the other forever. This rule is written above `AppState::apply_transition` in `app/src/state.rs`, and it is the one that cost the most to find.

The shape that follows from it is visible in the same file. A transition is two steps:

1. `transition_unsynced` takes the `machine` lock, applies the action and releases the lock.
2. `sync_transition` then refreshes the UI, the overlay, the menu bar item and the cancel shortcut, with no lock held.

`apply_transition` and `apply_guarded_transition` do both. A caller that already holds another `AppState` lock uses `transition_unsynced` and owes `sync_transition` once it has released that lock. Code elsewhere follows the same pattern: copy what you need out of the guard, close the scope, then touch a window.

Related rules:

- `main_thread::on_main` must not be called where no run loop is pumped (`cargo test`, the headless CLI): it would wait forever. The module comment in `app/src/main_thread.rs` explains how call sites guard against it.
- `async_runtime::block_on` must not be called from one of the runtime's own threads.
- Engine work, Metal included, stays on `engine-actor`. Do not share the engine behind a mutex with another thread.

## The state machine is the authority

`AppStateMachine` (`app/src/state_machine.rs`) is a single enum: idle, downloading, loading, ready, recording a dictation or a meeting, transcribing an audio file, stopping, error, and so on. Transitions are validated by `AppStateMachine::transition`. Nothing keeps its own copy of "is recording" or "is the model loaded": the UI, the overlay, the menu bar item and the commands all read the machine.

When it changes, `sync_transition` sends `NativeAction::RefreshRuntime` and the UI re-reads a snapshot instead of trusting an event payload. Commands that start or stop something check the machine first (`apply_guarded_transition` runs the check and the change under one lock), so a button that is still visible cannot start a second session.

## From a microphone frame to SQLite

1. **Capture.** On `audio-capture`, the microphone stream (and in a meeting, the system audio tap) delivers frames. Meetings mix both sources and run echo cancellation so your voice played back through the speakers is not transcribed twice. The result is resampled to the engine rate and sent as `AudioMessage`s on the bounded queue. A meeting with retention on also hands its audio to `meeting-recorder`.
2. **Session mode.** On `engine-actor`, a session runs in one of two modes:
   - `SingleMode` (dictation, and meetings without speaker separation) gates frames with Silero VAD, with a look-back and a drain window so the first and last words survive.
   - `DiarizedMode` (meetings that separate Me from Them) feeds the microphone and system audio as two lanes of one engine through `transcribe_dual`. It skips the actor's VAD because both lanes must advance together: Kyutai steps them as a batch of two, and batch engines keep a separate VAD state per lane on one loaded model.
3. **Engine and filters.** The engine produces `TranscriptionSegment`s, tentative or final. Text filters (dictionary, fillers, whitespace) run on each one, then the session's `SegmentCallback` is called, still on `engine-actor`.
4. **Callback.** The callback is built in `app/src/session/segment.rs`:
   - every segment goes to the UI through a `ProgressChannel`, which the UI turns into a `slint::invoke_from_event_loop` call;
   - for a dictation, the text also feeds the overlay preview, and the final text is saved to the history (`add_dictation_entry`) once the dictation stops. The dictionary first runs once more over that whole text (`correct_dictation_text`): a term or an alias of several words can be spread over segments, one word each with Kyutai;
   - for a meeting, final segments are kept in the `MeetingAccumulator` and appended to SQLite in small batches (`Database::append_segments`, threshold `MEETING_FLUSH_THRESHOLD`). Each append also reindexes the meeting for full-text search, so a live meeting is searchable.
5. **Stop.** Stopping drains the audio queue up to the end of the stream, flushes the engine, and saves the whole meeting (`Database::save_meeting`).

### The end of a dictation

There is one stop path. The Stop button, the toggle and hold shortcuts, the overlay and the menu bar all reach the window's `on_stop_requested`, and nothing after it depends on which one was used. A dictation that lived through a sleep keeps its text in the window. Otherwise `destination` in `souffle-slint/src/dictation_output.rs` decides between copying the text, pasting it, and pasting it then learning from the corrections. It looks at the settings, at the app in front at the stop, and at whether a snippet put clipboard text in the dictation, which is never learned from. The paste itself lands in whichever app is active when it is sent. Soufflé is a valid target for a paste, but it is never followed for corrections, because it must never query its own accessibility tree: a request from a worker thread can meet Slint updating that tree on the main one, and the app panics. `app/src/ax_text.rs` enforces this for every caller, by asking NSWorkspace for the frontmost process and sending requests to that process only.

### An audio file

A file chosen on Home (`commands/file_transcription.rs`) holds the machine in `TranscribingFile` from just before it opens to the end of its job. The state is exclusive: no recording starts, no model changes, and a shortcut pressed meanwhile says why on the overlay, or in a notification when the overlay is hidden. Nothing yields to anything, so there is no session to pause. A program that asks for a dictation meanwhile is answered `busy`, and the user is told nothing.

- The `file-transcription` thread drives the job. It claims the machine before it opens the file, which can be slow, and Home announces the file only then: it never says that nothing can be recorded while a shortcut still could. Until the engine takes the job, giving the machine back restores the state it was in (`GiveUpFile`), so a file that cannot be read changes nothing. The claim is made inside the capture start boundary, and a recording looks at the machine again once its own start is announced (`begin_capture`): one of the two always sees the other.
- `engine-actor` loads the selected model if it has to, then decodes the file block by block with ExtAudioFile and feeds every frame to the engine. Silero only tells whether anyone speaks at all; without it the job fails, because an engine makes up text from silence. Detailed logging never saves this audio (`set_input_capture`).
- Cancel closes a channel the engine thread looks at before each frame. During the model load, which nothing can interrupt, the machine goes to `Loading` instead and the load ends like any other. A quit stops the job the same way. A cancel and the text are decided between once, just before the database commits (`starts_saving`): a cancel that was accepted saves nothing.
- Whatever the end, the machine is given back by the drop of one guard (`ExclusiveState`), to `Ready` or `Downloaded` depending on what the engine holds.

The text goes through the text filters and the dictionary like a dictation, is never rewritten, and is saved in `file_transcripts` with the name and the duration of the file. The audio is not kept.

### A dictation for another program

`souffle dictate start` connects to the running app over the `single-instance-listener` socket and sends a JSON-RPC 2.0 request, one object per line. The connection stays open: it carries the states and the words heard so far, then the final text or an error.

- **Permission.** `DictationClients::permit` is the only way to build the proof a `ClientRequest` needs, and it reads the `external_dictation_enabled` setting for each request. Without it, the request never reaches the interface, which alone starts a dictation. The command checks nothing itself.
- **Withdrawal.** Switching the setting off counts at once, in memory, before it is saved. Every permit becomes void, every program still waiting gets `not_allowed`, wherever its dictation is, and the one in progress stops: its text goes to the history. If the save fails, the permission stays off until the app quits and the switch shows it off, but the next launch reads the stored value. Switching it on counts once it is saved and read back. When the app cannot read its settings, the switch shows off and every program is refused.
- **Microphone.** A dictation can still load a model, or wait for the capture thread, after its program is gone or no longer allowed. So `AudioCommand::Start` carries a `StillWanted`, which the capture thread checks right before it opens the microphone, and before it reopens one.
- **Recipient.** `AppState::dictation_owner` ties a program to the one dictation that starts for it. The stop path takes it as the `Recipient` of the text, in place of the app in front. A program that leaves stays the recipient: its dictation stops, the text goes to the history, and nothing is pasted. A program can only stop or cancel a dictation that a program started. After a cancel or a sleep, it hears no other word, not even the last ones the engine still gives. Its right to the text is checked before each chunk is written, so only the chunk being written can still go out.
- **Style.** A program can name the app it dictates for (`souffle dictate start --app`, `params.app`). The name is an `AppName`, checked where the request is read, and stays in the `ClientDictation`. `Recipient::style_app` gives it to the rewrite in place of the name of the app in front, so the per-app rules apply as if the cursor were in that app. It is a claim that nobody checks: it plays no part in the permission, and goes neither in the logs nor in the history. It has to be one line, because the prompt of the rewrite holds it.
- **Missing words.** A program gets `failed` when some audio of its dictation was lost, or when the engine failed on any of it. The words heard go to the history.
- **Requests that wait.** The interface may be too busy to act on a stop or a cancel. Five seconds after its request was received, the program is told that it failed, and the request can no longer act: another dictation may be in progress by then. Until the interface has got to it, it keeps its place among the eight, so nothing piles up.
- **No waiting.** The engine and the interface write into the mailbox of a `ClientDictation`, never to the socket. A slow program gets the latest words instead of every update, and one that stops reading for five seconds counts as gone.

### What survives a failure

- The meeting header is written before the first segment (`upsert_meeting_header`), so a crash leaves a meeting row with no end time that can be recovered.
- A crash loses at most the final segments of one unflushed batch.
- If a session dies while recording (engine failure, microphone lost), `AppState::abort_active_session` stops capture, saves the accumulated meeting to history, and moves the machine to its error state.
- Before the MCP sidecar reads an ongoing meeting, it asks the app over the local socket to flush what it still holds in memory. At most eight of these requests wait or run at once. Past that, the sidecar gets no answer and reads what is already saved.

## Apple Intelligence helpers

A Swift `fatalError` cannot be caught from Rust, so FoundationModels only ever runs in a child process: this same binary, started with an internal flag (`apple_intelligence.rs`).

- A **meeting summary** starts a process per request, with a long timeout and one retry.
- **Dictations** share one process, because someone is waiting to paste. It starts when a dictation begins in an app whose dictations are rewritten, loads the model while the user speaks, stays for the next dictation and stops after five idle minutes. A rewrite gets one attempt and a budget that depends on its length (`polish_time_budget`); past it, the process is killed, the text goes out as heard and the next dictation starts another process.

A helper watches for the end of the app itself (`end_with_parent`), so none outlives a quit, a crash or a forced quit.

## Pausing what plays

macOS has no public way to know what another app plays, or to pause it. `media_pause` uses MediaRemote, a private framework. Since macOS 15.4 it tells ordinary apps that nothing plays, but it still answers Apple's own programs, so the pause goes through `/usr/bin/osascript` running `media_pause/holder.js`. The script is compiled into the binary, takes no argument and gets an empty environment.

**If Apple closes this too**, the script fails or reads that nothing plays. No command is sent, recordings work as before, and the switches in Settings → Audio stop having an effect. The log says why each time (`Nothing plays`, `Cannot tell what plays`, `Media left playing`, `Did not ask for the media to resume`), and what was asked otherwise: nothing says that a player obeyed. The `private-media` cargo feature of `souffle-slint` removes the script and its switches from the app: take it out of `default`.

Rules that must hold:

- **One owner, one way back.** Each pause is one process. It resumes the media on `resume`, and also when its input closes, which is what a crash of Soufflé does. A process that is gone holds nothing, and is not handed to the next dictation.
- **The same item, from the first reading to the last command.** Player, title and `UniqueIdentifier` must not change, and the player is read again right before each command. An item with no title and no identifier is not paused. `ContentItemIdentifier` is no help: an app can get a new one each time it publishes (measured on a test player).
- **It resumes only what it paused.** Not after a command that was refused, nor when the media plays, or stands elsewhere: the person touched it. Without a position, as in a live stream, both the title and the identifier are needed.
- **It does not outlive Soufflé.** Between two waits for the app it has five seconds, loading the framework included, after which its own `alarm` ends it.
- **Never a toggle.** The play/pause key would start a player that was already paused.
- **A call is never paused, nor joined by music.** The microphone is read before the pause and again before the media comes back. For a dictation, any other app on it means no command, and that rule also covers the pause it keeps from an earlier recording. For a meeting, the app that plays and every process on the microphone must be known, and the player must not be among them. One process that cannot be read makes the whole answer unknown.
- **A meeting reads once, at its start.** What plays later may be what the person records, and a resumed meeting pauses nothing for the same reason. A start handled more than a second late pauses nothing either.
- **Nothing comes back aloud.** Headphones that came off, or an output that cannot be read, leave the media paused.
- **Nothing is checked before the process can act on the answer.** That takes about a second after the pause, so the last checks wait 1.5 s from it, except on a quit.

Known limits:

- When Soufflé crashes or is killed, the process checks the media but neither the microphone nor the headphones. A normal quit goes through the usual rules, unless the app exits first.
- A call or an unplugged headphone goes unseen between the last checks and the resume. They are normally milliseconds apart, but longer when the player took more than half a second to pause, or on a quit within a second of the pause.
- On a quit during a meeting, the media can come back just before the recording closes: a short burst of it may be recorded.
- A dictation asked for in the last moments of the second, or slow to start after it waited, can find the media already back: a short burst is heard, then it is paused again.
- A meeting that starts within a second of a very short dictation may pause nothing: giving back the first pause makes its start too late.
- Only the built-in speakers of the Mac count as aloud: from Bluetooth headphones to a Bluetooth speaker, the media comes back.
- A built-in output with no data source counts as the speakers. Headphones that come off are then not noticed.
- Someone who moves the position during the second that follows the pause is not noticed: a late position from the player looks the same. Nor is someone who plays and stops again within a second of where it stood.
- A command goes to whoever is the player at that instant, a few microseconds after it was read.
- A player that takes more than two seconds to pause stays paused.

The end of a recording is told by `AppState::sync_transition` (stopping or error), by `halt_starting_capture`, and by the drop of `StartingPause` when a start fails. A new way to end a recording must go through one of them.

## The command line

The binary of the bundle is both the app and the `souffle` command. `cli::try_run_headless` comes first in `main` and tells them apart by the path the process was started by, which macOS does not resolve:

- **A link outside of a bundle** is a command, and never opens the app. Without arguments it prints its help, and what it does not know is an error. Before it runs anything, it starts itself again by the real path: through the link, macOS gives no bundle identifier, so a link to Nightly would use the data and the socket of the released app, and the libraries in `Contents/Frameworks` are not found.
- **Any other path**, in the bundle or a bare `cargo run` binary, is the app. macOS adds arguments of its own, so unknown ones are ignored. It only acts as a command for a domain in first place, `--app` or a `--json` typed before a domain (refused, with what to type), `--help`, `--version`, or one of the options published before the commands.

`Action` is the only list of what can run. The published options, such as `--transcribe-file`, turn into the same actions and stay out of the help. The help is what a program or an AI agent has to go by, so what a command waits for, prints and exits with belongs there first.

### Installing the command

Settings, System, Command line makes that link in `/usr/local/bin`, a folder that belongs to root on most Macs. `command_link` keeps these rules:

- **The disk is the only state.** `CommandState` is read when the page shows and after each change, and each state allows one action at most. The page only shows that action.
- **A link is ours if it leads to a Soufflé.** The proof is the `CFBundleIdentifier` of the bundle it leads to, released or Nightly, and never a name. Without it there is no `SouffleLink`, so nothing to replace or remove: a file, a folder and a link to anything else are left alone. A dead link has no bundle to read, so only its text decides: the absolute path of a program like ours in an `.app` can be replaced, as another copy can, after a click on a page that shows that path. Any other dead link is left alone.
- **What runs as root trusts nothing the app saw.** `CHANGE` is one short script. It checks that the new target is an executable file, and that the path still holds the text that was proven, or still holds nothing. Then it creates, replaces or removes this one link. It never forces and never follows the link. The same script runs without a password where the user may write.
- **The rights stay in the folder the user agreed to.** As root, `FOLDERS` runs first. It refuses `/usr/local` or `/usr/local/bin` if one of them is a link or does not belong to root. It does not read their permissions: where root lets others write in `/usr/local`, they can still swap a folder after the check.
- **The password belongs to macOS.** `/usr/bin/osascript` opens the prompt with an empty environment. The paths are its arguments, and go to the shell through `quoted form of`. A prompt the user closes is not an error.
- **The app must stay where it is.** An app on a read-only volume, as a disk image and a translocated app are, is refused.

Between the checks and the change there are a few milliseconds in which another program with rights on that folder could swap the path, and what it put there would be removed if it is a file. Standard tools offer no way to compare and replace in one step.

## Database

SQLite in WAL mode, opened by `Database::open` in `app/src/db/mod.rs`. The schema is versioned by `SCHEMA_VERSION` in `souffle-schema`, and `app/src/db/migrate.rs` upgrades older databases step by step. Full-text search uses the FTS5 table `text_search`. Settings live in the same database.

## Deliberate duplication: the MCP sidecar

`souffle-mcp` opens the same database file read-only and implements its own queries instead of depending on the app crate. That is the point of it: it must build and run without the audio stack, the inference libraries and the UI. What both sides must agree on is declared once in `souffle-schema`. The remaining duplication, the queries themselves, is checked by `app/tests/mcp_sidecar_contract.rs`: it writes through the real app `Database` and reads back through the sidecar, field by field. When you change a table the sidecar reads, that test is the one to run.

The dependency only goes one way. The app crate uses the queries of `souffle-mcp` for `souffle meeting list` and `souffle meeting show`, without its `server` feature: those commands must read a database that another version of the app may be using, and `Database::open` creates or migrates it.

## Platform

Apple Silicon only, by design. Inference runs on Metal, system audio uses CoreAudio process taps, and the bundled `app/resources/libonnxruntime.dylib` is an arm64 build. There is no Intel, Windows or Linux build. Quick CI checks compile the portable crates on Linux; the app itself only builds on macOS.
