//! Application bootstrap (SOU-191).
//!
//! Replaces the pre-191 split between `lib.rs::run()` (the real, Tauri-based
//! startup, used only by the now-deleted webview binary) and
//! `slint_bridge::build()` (a fake headless `tauri::App` kept alive with
//! `mem::forget` purely so `tauri::State`/`AppHandle` had something to
//! resolve against). Neither exists anymore: this is the one real bootstrap
//! path, and `AppState` is a plain `Arc`, not something behind a Tauri
//! runtime container.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64};

use tracing::{info, warn};

use crate::audio::AudioCapture;
use crate::dictation_client::server::Host;
use crate::native::bridge::{self, NativeAction};
use crate::startup_failure::StartupFailure;
use crate::state::{AppState, AudioCommand};
use crate::{
    commands, constants, db, debug, engine, logging, permissions, pipeline, power, settings,
};

/// Log every panic (thread, message, location) before it unwinds. The macOS
/// crash report only says "abort() called" with no Rust context, so without
/// this a pipeline-thread panic is undiagnosable. Chains to the default hook.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string());
        let backtrace = std::backtrace::Backtrace::force_capture();
        // Capture before the default hook or any exit-time destructor runs;
        // RUST_BACKTRACE is not guaranteed in a bundled app.
        tracing::error!(thread = name, location = %location, backtrace = %backtrace, "PANIC: {message}");
        eprintln!("PANIC on {name} at {location}: {message}\n{backtrace}");
        default(info);
    }));
}

/// Try to become the sole running instance. Returns `false` if another
/// instance is already running (already asked to show its window) — the
/// caller must exit immediately without doing any of the startup work below.
pub fn acquire_single_instance() -> bool {
    crate::native::single_instance::acquire_or_notify_existing()
}

/// Bring up the whole application: audio thread, engine actor, database,
/// global shortcuts, tray, pill, retention/update schedulers. Returns the
/// shared state the UI layer drives everything else through.
///
/// `used_before`: whether the first-run setup was already completed or
/// begun. If not, the interface takes the language of the Mac.
pub fn bootstrap(used_before: bool) -> Arc<AppState> {
    // Must run before logging or the database open the data dir.
    constants::migrate_legacy_data_dir();
    logging::init();
    // A crash or a timed out quit can leave the excerpt of the last session.
    let engine_input_capture = debug::engine_input_capture_path();
    debug::remove_engine_input_capture(&engine_input_capture);
    install_panic_hook();
    crate::native::notifications::request_authorization();

    let audio_rms = Arc::new(AtomicU32::new(0f32.to_bits()));
    let dropped_counter = Arc::new(AtomicU64::new(0));
    let audio_gone_reason = Arc::new(Mutex::new(None));

    let (cmd_tx, audio_rx) = AudioCapture::spawn(
        Arc::clone(&audio_rms),
        Arc::clone(&dropped_counter),
        Arc::clone(&audio_gone_reason),
    )
    .unwrap_or_else(|e| StartupFailure::Audio(e).show_and_exit());

    let engine_actor = pipeline::EngineActorHandle::spawn(
        audio_rx,
        dropped_counter,
        audio_gone_reason,
        Box::new(engine::create_engine),
    )
    .map(Arc::new)
    .unwrap_or_else(|e| StartupFailure::Engine(e).show_and_exit());
    engine_actor.delete_engine_input_capture_after_sessions(engine_input_capture);

    let db_path = constants::app_data_dir().join(crate::constants::DB_FILENAME);
    let database = db::Database::open(&db_path)
        .map(Arc::new)
        .unwrap_or_else(|e| StartupFailure::Database(e).show_and_exit());
    match database.recover_unfinished_meetings() {
        Ok(0) => {}
        Ok(n) => info!(
            count = n,
            "Recovered unfinished meetings from a previous run"
        ),
        Err(e) => warn!("Meeting recovery failed: {e}"),
    }

    let state = Arc::new(AppState::new(cmd_tx, engine_actor, database, audio_rms));
    state.engine_actor.attach_app(Arc::clone(&state));
    state.media_pause.install(&state);
    let flush_state = Arc::downgrade(&state);
    crate::native::single_instance::on_flush_request(move || {
        flush_state
            .upgrade()
            .map_or(0, |state| commands::flush_live_meeting_segments(&state))
    });
    let permit_state = Arc::downgrade(&state);
    crate::native::single_instance::on_dictation_request(Host::new(
        move || {
            let state = permit_state.upgrade()?;
            state.dictation_clients.permit(&state.db)
        },
        |request| bridge::dispatch(NativeAction::DictationClient(request)),
    ));

    // Launch Services must resolve this binary before TCC looks it up, or
    // System Settings shows the row of a previous build. Registering is not
    // a TCC request: nothing here may prompt, a permission is only ever
    // asked for on a user action.
    permissions::register_with_launch_services();

    let shortcuts = match settings::ShortcutSettings::load(&state.db) {
        Ok(shortcuts) => shortcuts,
        Err(e) => {
            warn!("Failed to load shortcuts on startup, using defaults: {e}");
            settings::ShortcutSettings::default()
        }
    };
    if let Err(e) = commands::register_shortcuts(&state, &shortcuts) {
        warn!("Failed to register shortcuts on startup: {e}");
    }
    crate::native::shortcuts::spawn_event_loop(Arc::clone(&state));

    match settings::AppSettings::load(&state.db) {
        Ok(mut app_settings) => {
            if let Err(e) = app_settings.adopt_first_launch_locale(
                &state.db,
                used_before,
                &crate::i18n::system_languages(),
            ) {
                warn!("Failed to save the language of the Mac: {e}");
            }
            // Before the pill panel and tray exist, so their first sync
            // already has the right language.
            crate::i18n::remember(&app_settings.locale);
            debug::set_transcription_debug(app_settings.detailed_logging);
            if let Err(e) = logging::set_detailed(app_settings.detailed_logging) {
                warn!("Failed to apply detailed logging: {e}");
            }
            crate::pill::restore_from_db(
                &state.db,
                app_settings.pill_hidden,
                app_settings.pill_echo,
            );
            state
                .engine_actor
                .set_unload_timeout(app_settings.model_unload_timeout_minutes);
            let _ = state
                .audio_cmd_sender
                .send(AudioCommand::SetClamshellDevice(
                    app_settings.clamshell_audio_device,
                ));
            let _ = state.audio_cmd_sender.send(AudioCommand::SetInputPolicy {
                priority: app_settings.input_priority,
            });
        }
        Err(e) => warn!("Failed to load settings on startup: {e}"),
    }

    // Sleep pauses an active recording cleanly instead of leaving CoreAudio
    // IO dead mid-session; wake tells the UI to offer a resume. Must run on
    // the main thread (required by NSWorkspace) — this whole function does.
    let will_sleep_state = Arc::clone(&state);
    let did_wake_state = Arc::clone(&state);
    power::install_sleep_observers(
        move || commands::handle_system_will_sleep(&will_sleep_state),
        move || {
            commands::handle_system_did_wake();
            // Timers do not advance during sleep; re-plan reminders and
            // re-evaluate audio retention now.
            crate::calendar::scheduler::wake(&did_wake_state);
            crate::audio::retention::scheduler::wake();
        },
    );

    #[cfg(target_os = "macos")]
    {
        use crate::audio::device_watch::{self, ChangeKind};
        use std::sync::mpsc::channel;

        let (route_tx, route_rx) = channel::<ChangeKind>();
        std::mem::forget(device_watch::start(Some(route_tx)));

        let route_db = state.db.clone();
        let route_cmd_tx = state.audio_cmd_sender.clone();
        std::thread::Builder::new()
            .name("input-route".into())
            .spawn(move || {
                commands::prime_input_route_snapshot(&route_db);
                for kind in route_rx {
                    match kind {
                        ChangeKind::DeviceList | ChangeKind::DefaultInput => {
                            if let Err(e) =
                                commands::handle_input_route_change(&route_db, &route_cmd_tx)
                            {
                                warn!("Input route refresh failed: {e}");
                            }
                            crate::native::bridge::dispatch(
                                crate::native::bridge::NativeAction::InputDevicesChanged,
                            );
                        }
                        ChangeKind::DefaultOutput => {}
                    }
                }
            })
            .expect("failed to spawn input-route thread");

        device_watch::destroy_orphaned_souffle_taps();
    }

    // Native NSPanel pill (SOU-051). Owned by Swift; must run on the main
    // thread, which this function does.
    crate::pill::create_panel(&state);

    if let Err(e) = crate::tray::setup_tray(&state) {
        warn!("Failed to set up tray: {e}");
    }

    crate::audio::retention::scheduler::spawn(Arc::clone(&state));
    crate::update_check::scheduler::spawn(Arc::clone(&state));

    // Load the ONNX Runtime dylib off the critical path so the first
    // dictation no longer pays the dlopen (SOU-286). Once-guarded: the engine
    // actor's own call blocks on, then skips, this initialization.
    if let Err(e) = std::thread::Builder::new()
        .name("ort-warm".into())
        .spawn(crate::ort_runtime::ensure_ort_initialized)
    {
        warn!("Failed to spawn ONNX Runtime warm-up thread: {e}");
    }

    info!("Soufflé started");
    state
}
