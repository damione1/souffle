use std::sync::{Arc, Mutex};

use crate::db::Database;
use crate::lock_ext::MutexExt;
use crate::settings::{AppSettings, PreparedSettingsSaveError, ShortcutSettings};
use crate::state::AppState;
use crate::state_machine::AppStateMachine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsEffectFailure {
    Autostart { message: String },
    Logging { message: String },
}

impl SettingsEffectFailure {
    fn user_message(&self) -> &str {
        match self {
            Self::Autostart { message } | Self::Logging { message } => message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsSaveError {
    Rejected { message: String },
    NotCommitted { message: String },
    EffectFailedAfterCommit { cause: SettingsEffectFailure },
}

impl SettingsSaveError {
    pub fn user_message(&self) -> String {
        match self {
            Self::Rejected { message } => message.clone(),
            Self::NotCommitted { message } => message.clone(),
            Self::EffectFailedAfterCommit { cause } => {
                format!(
                    "Settings were saved, but a native effect failed: {}",
                    cause.user_message()
                )
            }
        }
    }

    pub fn committed(&self) -> bool {
        match self {
            Self::Rejected { .. } | Self::NotCommitted { .. } => false,
            Self::EffectFailedAfterCommit { .. } => true,
        }
    }
}

impl std::fmt::Display for SettingsSaveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.user_message())
    }
}

impl std::error::Error for SettingsSaveError {}

pub type SettingsSaveResult = Result<(), SettingsSaveError>;

/// The typed save result and the observed durable state are independent: a
/// native effect can fail after the atomic database commit, and the re-read can
/// fail independently of both.
#[derive(Debug)]
pub enum SettingsSaveOutcome {
    Observed {
        settings: Box<AppSettings>,
        result: SettingsSaveResult,
    },
    Unavailable {
        result: SettingsSaveResult,
        read_error: String,
    },
}

/// ServiceManagement is not a generic settings side effect. Most saves stay
/// entirely in the database/worker lane; only the autostart control opts into
/// the native login-item transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSaveLane {
    General,
    Autostart,
}

impl SettingsSaveOutcome {
    pub fn from_results(result: SettingsSaveResult, observed: Result<AppSettings, String>) -> Self {
        match observed {
            Ok(settings) => Self::Observed {
                settings: Box::new(settings),
                result,
            },
            Err(read_error) => Self::Unavailable { result, read_error },
        }
    }
}

/// Save a settings snapshot on one explicit effect lane. `General` never
/// consults ServiceManagement; only the autostart control selects `Autostart`.
pub fn save_settings_observed_in_lane(
    state: Arc<AppState>,
    settings: AppSettings,
    lane: SettingsSaveLane,
) -> SettingsSaveOutcome {
    match lane {
        SettingsSaveLane::General => {
            let result = save_settings_in_lane(state.clone(), settings, lane);
            SettingsSaveOutcome::from_results(result, get_stored_settings(state))
        }
        SettingsSaveLane::Autostart => {
            let result = save_settings_in_lane(state.clone(), settings, lane);
            SettingsSaveOutcome::from_results(result, get_settings(state))
        }
    }
}

/// Get the typed application settings.
pub fn get_settings(state: Arc<AppState>) -> Result<AppSettings, String> {
    let mut settings = get_stored_settings(state)?;
    #[cfg(target_os = "macos")]
    {
        settings.autostart_enabled = crate::autostart::is_enabled();
    }
    Ok(settings)
}

/// Read the durable snapshot without consulting any native service. Worker
/// queues use this after a generic save so unrelated controls never pay the
/// ServiceManagement cost.
pub fn get_stored_settings(state: Arc<AppState>) -> Result<AppSettings, String> {
    AppSettings::load_read_only(&state.db)
}

fn save_settings_in_lane(
    state: Arc<AppState>,
    settings: AppSettings,
    lane: SettingsSaveLane,
) -> SettingsSaveResult {
    // This boundary covers the real audio start while the machine is Ready.
    // Native/window effects remain outside both locks.
    let previous = AppSettings::load_read_only(&state.db).ok();
    let enable = compression_install_requested(previous.as_ref(), &settings);
    let result = save_settings_with_effects(
        &state.db,
        &state.machine,
        settings,
        &state.capture_start,
        |settings| apply_settings_effects(&state, settings, lane),
    );
    let committed = result
        .as_ref()
        .map(|_| true)
        .unwrap_or_else(|error| error.committed());
    if committed {
        state.compression.cancel_install_if_disabled(&state);
    }
    if committed && enable {
        let service = state.compression.clone();
        let installation =
            service.ensure_model_native(Arc::downgrade(&state), service.native_install_intent());
        crate::async_runtime::spawn(async move {
            let _ = installation.await;
        });
    }
    result
}

/// Remember the compression preference while opted out, but only an explicit
/// enabled change can authorize an installation. Startup never calls this.
fn compression_install_requested(previous: Option<&AppSettings>, next: &AppSettings) -> bool {
    next.meeting_summaries_enabled
        && next.summary_compression_enabled
        && previous.is_some_and(|previous| {
            !previous.meeting_summaries_enabled || !previous.summary_compression_enabled
        })
}

fn save_settings_with_effects(
    db: &Database,
    machine: &Mutex<AppStateMachine>,
    settings: AppSettings,
    capture_start: &crate::audio::start_gate::CaptureStartGate,
    apply_effects: impl FnOnce(&AppSettings) -> Result<(), SettingsEffectFailure>,
) -> SettingsSaveResult {
    let settings = settings
        .prepare_for_save()
        .map_err(|message| SettingsSaveError::Rejected { message })?;

    // Keep the canonical machine stable from the decision through the SQLite
    // commit. Native/window effects run only after this guard is dropped.
    capture_start.with_start_boundary(|starting| {
        let machine = machine
            .acquire()
            .map_err(|message| SettingsSaveError::NotCommitted { message })?;
        settings
            .save_prepared_with_recording_guard(db, starting || machine.holds_engine())
            .map_err(|error| match error {
                PreparedSettingsSaveError::ModelChangeRejected => SettingsSaveError::Rejected {
                    message: "Cannot change the transcription model while it is in use".into(),
                },
                PreparedSettingsSaveError::Persistence { message } => {
                    SettingsSaveError::NotCommitted { message }
                }
            })
    })?;

    apply_effects(&settings).map_err(|cause| SettingsSaveError::EffectFailedAfterCommit { cause })
}

fn apply_settings_effects(
    state: &Arc<AppState>,
    settings: &AppSettings,
    lane: SettingsSaveLane,
) -> Result<(), SettingsEffectFailure> {
    // Toggling the calendar integration (or its lead time, or the selected
    // calendars) takes effect now: the scheduler parks between passes. Before
    // the effects that can fail: the settings are saved whatever they answer,
    // and nothing read under the previous ones may be shown any more.
    crate::calendar::scheduler::wake(state);
    #[cfg(target_os = "macos")]
    apply_autostart_effect(lane, settings.autostart_enabled, |enabled| {
        crate::autostart::set_enabled(enabled)
    })?;
    #[cfg(not(target_os = "macos"))]
    let _ = lane;

    crate::debug::set_transcription_debug(settings.detailed_logging);
    crate::logging::set_detailed(settings.detailed_logging)
        .map_err(|message| SettingsEffectFailure::Logging { message })?;
    state
        .engine_actor
        .set_unload_timeout(settings.model_unload_timeout_minutes);
    let _ = state
        .audio_cmd_sender
        .send(crate::state::AudioCommand::SetClamshellDevice(
            settings.clamshell_audio_device.clone(),
        ));
    let _ = state
        .audio_cmd_sender
        .send(crate::state::AudioCommand::SetInputPolicy {
            priority: settings.input_priority.clone(),
        });
    crate::pill::set_hidden(settings.pill_hidden);
    crate::pill::set_live_echo(settings.pill_echo);
    // A changed retention policy is swept with at once.
    crate::audio::retention::scheduler::wake();
    // A locale change must relabel the tray menu immediately. Hide/show of
    // the recording overlay is applied on the same pass.
    crate::i18n::remember(&settings.locale);
    if let Ok(machine) = state.current_machine_state() {
        crate::pill::sync(state, &machine);
        crate::tray::sync(state, &machine);
    }
    Ok(())
}

fn apply_autostart_effect(
    lane: SettingsSaveLane,
    enabled: bool,
    apply: impl FnOnce(bool) -> Result<(), String>,
) -> Result<(), SettingsEffectFailure> {
    match lane {
        SettingsSaveLane::General => Ok(()),
        SettingsSaveLane::Autostart => {
            apply(enabled).map_err(|message| SettingsEffectFailure::Autostart { message })
        }
    }
}

/// Register global shortcuts for toggle and push-to-talk dictation.
pub fn register_shortcuts(
    state: &Arc<AppState>,
    shortcuts: &ShortcutSettings,
) -> Result<(), super::SettingsCaptureError> {
    super::settings_guard::with_capture_idle(&state.capture_start, &state.machine, || {
        crate::native::shortcuts::register_shortcuts(state, shortcuts)
    })
}

/// Update shortcut bindings at runtime.
pub fn save_shortcuts(
    state: Arc<AppState>,
    shortcuts: ShortcutSettings,
) -> Result<(), super::SettingsCaptureError> {
    save_shortcuts_with(
        &state.db,
        &state.capture_start,
        &state.machine,
        shortcuts,
        crate::pill::unix_now(),
        |shortcuts| crate::native::shortcuts::register_shortcuts(&state, shortcuts),
    )?;
    crate::pill::set_shortcut_changed_at(
        crate::settings::push_to_talk_changed_at(&state.db).unwrap_or(None),
    );
    Ok(())
}

fn save_shortcuts_with(
    db: &Database,
    gate: &crate::audio::start_gate::CaptureStartGate,
    machine: &Mutex<AppStateMachine>,
    shortcuts: ShortcutSettings,
    now: i64,
    mut register: impl FnMut(&ShortcutSettings) -> Result<(), String>,
) -> Result<(), super::SettingsCaptureError> {
    super::settings_guard::with_capture_idle(gate, machine, || {
        let previous = ShortcutSettings::load(db)?;
        let shortcuts = shortcuts.normalize()?;
        register(&shortcuts)?;
        if let Err(error) = shortcuts.save(db) {
            let _ = register(&previous);
            return Err(error);
        }
        if !shortcuts.push_to_talk.is_empty()
            && shortcuts.push_to_talk != previous.push_to_talk
            && let Err(error) = crate::settings::record_push_to_talk_change(db, now)
        {
            tracing::warn!("Failed to record the push-to-talk change: {error}");
        }
        Ok(())
    })
}

/// The shipped defaults, with nothing read from the database.
///
/// `get_settings` returns the *effective* settings, so it is no help when the
/// database does not exist yet. The UI needs a starting point before its
/// first successful read, and this is it: `AppSettings::default()` stays the
/// only declaration of those values.
pub fn get_default_settings() -> AppSettings {
    AppSettings::default()
}

/// Get current shortcut settings
pub fn get_shortcuts(state: Arc<AppState>) -> Result<ShortcutSettings, String> {
    ShortcutSettings::load(&state.db)
}

/// Accelerators that are registered through the `CGEventTap` rather than
/// a combo shortcut. The settings UI needs the list to warn that a binding
/// will require Accessibility.
pub fn get_native_shortcuts() -> Vec<String> {
    crate::modifier_shortcut::NATIVE_SHORTCUTS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// The numeric choices the settings UI may offer. Declared in
/// `settings::SettingsOptions`, next to the bounds `sanitize_for_save`
/// validates them against, so the components do not restate them.
pub fn get_settings_options() -> crate::settings::SettingsOptions {
    crate::settings::SettingsOptions::current()
}

/// Last native PTT `CGEventTap` install status, for a UI that queries after
/// the transition already happened. `None` before the first install attempt
/// (including the startup delay).
pub fn get_modifier_tap_status() -> Option<crate::app_events::ModifierTapStatus> {
    crate::modifier_shortcut::modifier_tap_status()
}

/// Open the macOS System Settings to the Apple Intelligence & Siri pane.
pub fn open_apple_intelligence_settings() {
    open_system_settings(SystemSettingsPane::AppleIntelligence);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemSettingsPane {
    AppleIntelligence,
    LanguageAndRegion,
    SoftwareUpdate,
}

impl SystemSettingsPane {
    fn url(self) -> &'static str {
        match self {
            Self::AppleIntelligence => {
                "x-apple.systempreferences:com.apple.Siri-Settings.extension"
            }
            Self::LanguageAndRegion => {
                "x-apple.systempreferences:com.apple.Localization-Settings.extension"
            }
            Self::SoftwareUpdate => {
                "x-apple.systempreferences:com.apple.Software-Update-Settings.extension"
            }
        }
    }
}

pub fn open_system_settings(pane: SystemSettingsPane) {
    let _ = std::process::Command::new("open").arg(pane.url()).spawn();
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::{Arc, Barrier, Mutex};

    use super::{
        SettingsEffectFailure, SettingsSaveError, SettingsSaveLane, apply_autostart_effect,
        save_settings_with_effects, save_shortcuts_with,
    };
    use crate::audio::InputPriority;
    use crate::engine::default_transcription_profile;
    use crate::settings::{AppSettings, ShortcutSettings, Theme};
    use crate::state_machine::AppStateMachine;
    use crate::test_helpers::fixtures::test_db;

    #[test]
    fn summarization_opt_in_controls_compression_installation() {
        let mut previous = AppSettings::default();
        let mut next = previous.clone();
        next.summary_compression_enabled = true;
        assert!(!super::compression_install_requested(
            Some(&previous),
            &next
        ));
        previous = next.clone();
        next.meeting_summaries_enabled = true;
        assert!(super::compression_install_requested(Some(&previous), &next));
        previous = next.clone();
        // Unrelated saves and startup snapshots must not authorize downloads.
        assert!(!super::compression_install_requested(
            Some(&previous),
            &next
        ));
        assert!(!super::compression_install_requested(None, &next));
        next.meeting_summaries_enabled = false;
        assert!(!super::compression_install_requested(
            Some(&previous),
            &next
        ));
        next.summary_compression_enabled = false;
        previous = next.clone();
        next.meeting_summaries_enabled = true;
        assert!(!super::compression_install_requested(
            Some(&previous),
            &next
        ));
        previous = next.clone();
        next.summary_compression_enabled = true;
        assert!(super::compression_install_requested(Some(&previous), &next));
    }

    fn recording_machine() -> AppStateMachine {
        AppStateMachine::RecordingDictation {
            profile: default_transcription_profile(),
            session_id: 7,
        }
    }

    #[test]
    fn shortcut_refusal_preserves_database_and_native_bindings() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::state_machine::RecordingKind;
        let profile = crate::engine::default_transcription_profile();
        for machine in [
            recording_machine(),
            AppStateMachine::RecordingMeeting {
                profile: profile.clone(),
                session_id: 2,
                meeting_id: "fixture".into(),
            },
            AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Dictation,
            },
            AppStateMachine::Ready { profile },
        ] {
            let (db, _dir) = test_db();
            let previous = ShortcutSettings::default();
            previous.save(&db).unwrap();
            let before = db.get_all_settings().unwrap();
            let gate = CaptureStartGate::new();
            if !machine.is_recording() {
                gate.begin(1);
            }
            let registered = Cell::new(0);
            let result = save_shortcuts_with(
                &db,
                &gate,
                &Mutex::new(machine),
                ShortcutSettings {
                    toggle: String::new(),
                    ..previous
                },
                0,
                |_| {
                    registered.set(registered.get() + 1);
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(registered.get(), 0, "PTT and Escape bindings stay intact");
            assert_eq!(db.get_all_settings().unwrap(), before);
        }
    }

    /// SOU-039: the pill's shortcut chip counts its 7 days from the moment
    /// the push-to-talk key was set or changed, not from any other save.
    #[test]
    fn only_a_new_push_to_talk_key_restarts_the_chip() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::settings::push_to_talk_changed_at;
        let (db, _dir) = test_db();
        let gate = CaptureStartGate::new();
        let machine = Mutex::new(AppStateMachine::Idle);
        let save = |shortcuts: ShortcutSettings, now: i64| {
            save_shortcuts_with(&db, &gate, &machine, shortcuts, now, |_| Ok(())).unwrap();
        };

        save(ShortcutSettings::default(), 10);
        assert_eq!(push_to_talk_changed_at(&db).unwrap(), None, "no key bound");

        let bound = ShortcutSettings {
            push_to_talk: "AltRight".into(),
            ..ShortcutSettings::default()
        };
        save(bound.clone(), 20);
        assert_eq!(push_to_talk_changed_at(&db).unwrap(), Some(20));

        save(
            ShortcutSettings {
                toggle: "CommandOrControl+Shift+D".into(),
                ..bound
            },
            30,
        );
        assert_eq!(push_to_talk_changed_at(&db).unwrap(), Some(20), "same key");

        save(
            ShortcutSettings {
                push_to_talk: "MetaRight".into(),
                ..ShortcutSettings::default()
            },
            40,
        );
        assert_eq!(push_to_talk_changed_at(&db).unwrap(), Some(40));
    }

    #[test]
    fn reserved_start_rejects_model_before_every_write_but_allows_hot_settings() {
        use crate::audio::start_gate::CaptureStartGate;
        let (db, _dir) = test_db();
        let initial = AppSettings::default();
        initial.save(&db).unwrap();
        let before = db.get_all_settings().unwrap();
        let gate = CaptureStartGate::new();
        gate.begin(1);
        let machine = Mutex::new(AppStateMachine::Ready {
            profile: crate::engine::default_transcription_profile(),
        });
        let effects = Cell::new(0);
        let result = save_settings_with_effects(
            &db,
            &machine,
            AppSettings {
                transcription_engine_id: "kyutai".into(),
                transcription_model_id: "stt-2.6b-en".into(),
                transcription_backend_id: "candle".into(),
                theme: Theme::Dark,
                ..initial.clone()
            },
            &gate,
            |_| {
                effects.set(effects.get() + 1);
                Ok(())
            },
        );
        assert!(matches!(result, Err(SettingsSaveError::Rejected { .. })));
        assert_eq!(effects.get(), 0);
        assert_eq!(db.get_all_settings().unwrap(), before);
        let result = save_settings_with_effects(
            &db,
            &machine,
            AppSettings {
                theme: Theme::Dark,
                locale: "fr".into(),
                ..initial
            },
            &gate,
            |_| {
                effects.set(effects.get() + 1);
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(effects.get(), 1);
        let stored = AppSettings::load(&db).unwrap();
        assert_eq!(stored.theme, Theme::Dark);
        assert_eq!(stored.locale, "fr");
    }

    #[test]
    fn generic_effect_lane_never_consults_service_management() {
        let calls = Cell::new(0);

        let result = apply_autostart_effect(SettingsSaveLane::General, true, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });

        assert_eq!(result, Ok(()));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn autostart_effect_lane_calls_service_management_once_and_maps_errors() {
        let calls = Cell::new(0);
        let result = apply_autostart_effect(SettingsSaveLane::Autostart, true, |enabled| {
            assert!(enabled);
            calls.set(calls.get() + 1);
            Err("injected ServiceManagement failure".into())
        });

        assert_eq!(calls.get(), 1);
        assert_eq!(
            result,
            Err(SettingsEffectFailure::Autostart {
                message: "injected ServiceManagement failure".into()
            })
        );
    }

    #[test]
    fn recording_model_refusal_precedes_every_database_and_native_mutation() {
        let (db, _dir) = test_db();
        let initial = AppSettings::default();
        initial.save(&db).expect("save initial settings");
        let mut before = db.get_all_settings().expect("read initial settings");
        before.sort();

        let candidate = AppSettings {
            theme: Theme::Dark,
            locale: "fr".into(),
            transcription_engine_id: "kyutai".into(),
            transcription_model_id: "stt-2.6b-en".into(),
            transcription_backend_id: "candle".into(),
            ..initial
        };
        for machine in [
            recording_machine(),
            AppStateMachine::TranscribingFile {
                profile: default_transcription_profile(),
            },
        ] {
            let effects_applied = Cell::new(false);
            let result = save_settings_with_effects(
                &db,
                &Mutex::new(machine),
                candidate.clone(),
                &crate::audio::start_gate::CaptureStartGate::new(),
                |_| {
                    effects_applied.set(true);
                    Ok(())
                },
            );

            assert!(matches!(result, Err(SettingsSaveError::Rejected { .. })));
            assert!(!effects_applied.get());
            let mut after = db.get_all_settings().expect("read rejected settings");
            after.sort();
            assert_eq!(after, before, "a machine refusal must change no key");
        }

        let result = save_settings_with_effects(
            &db,
            &Mutex::new(AppStateMachine::Idle),
            candidate,
            &crate::audio::start_gate::CaptureStartGate::new(),
            |_| Ok(()),
        );
        assert_eq!(result, Ok(()));
        let stored = AppSettings::load(&db).expect("load idle settings");
        assert_eq!(stored.transcription_model_id, "stt-2.6b-en");
        assert_eq!(stored.theme, Theme::Dark);
        assert_eq!(stored.locale, "fr");
    }

    #[test]
    fn recording_allows_theme_locale_and_microphone_policy_changes() {
        let (db, _dir) = test_db();
        // A model selection is persisted before its asynchronous load starts.
        // Hot settings must remain writable if recording begins on the still
        // active previous profile during that transition window.
        let initial = AppSettings {
            transcription_engine_id: "kyutai".into(),
            transcription_model_id: "stt-2.6b-en".into(),
            transcription_backend_id: "candle".into(),
            ..AppSettings::default()
        };
        initial.save(&db).expect("save initial settings");
        let candidate = AppSettings {
            theme: Theme::Dark,
            locale: "fr".into(),
            input_priority: InputPriority {
                priorities: vec!["preferred-mic".into()],
                ..InputPriority::default()
            },
            ..initial
        };

        let result = save_settings_with_effects(
            &db,
            &Mutex::new(recording_machine()),
            candidate,
            &crate::audio::start_gate::CaptureStartGate::new(),
            |_| Ok(()),
        );
        assert_eq!(result, Ok(()));
        let stored = AppSettings::load(&db).expect("load hot settings");
        assert_eq!(stored.theme, Theme::Dark);
        assert_eq!(stored.locale, "fr");
        assert_eq!(stored.input_priority.priorities, ["preferred-mic"]);
        assert_eq!(stored.transcription_model_id, "stt-2.6b-en");
    }

    #[test]
    fn native_effect_failure_reports_that_the_commit_succeeded() {
        let (db, _dir) = test_db();
        let initial = AppSettings::default();
        initial.save(&db).expect("save initial settings");
        let candidate = AppSettings {
            paste_delay_ms: 250,
            ..initial
        };

        let result = save_settings_with_effects(
            &db,
            &Mutex::new(AppStateMachine::Idle),
            candidate,
            &crate::audio::start_gate::CaptureStartGate::new(),
            |_| {
                Err(SettingsEffectFailure::Logging {
                    message: "injected native effect failure".into(),
                })
            },
        );
        let error = result.expect_err("native effect must fail");
        assert_eq!(
            error,
            SettingsSaveError::EffectFailedAfterCommit {
                cause: SettingsEffectFailure::Logging {
                    message: "injected native effect failure".into()
                }
            }
        );
        assert!(error.committed());
        assert!(error.user_message().contains("Settings were saved"));
        assert_eq!(
            AppSettings::load(&db)
                .expect("load committed settings")
                .paste_delay_ms,
            250
        );
    }

    #[test]
    fn sqlite_persistence_failure_is_typed_and_skips_native_effects() {
        let (db, _dir) = test_db();
        let initial = AppSettings::default();
        initial.save(&db).expect("save initial settings");
        let mut before = db.get_all_settings().expect("read initial settings");
        before.sort();
        db.execute_settings_sql_for_test(
            r#"
            CREATE TRIGGER fail_calendar_integration_write
            BEFORE INSERT ON settings
            WHEN NEW.key = 'calendar_integration_enabled'
            BEGIN
                SELECT RAISE(ABORT, 'injected persistence failure');
            END;
            "#,
        )
        .expect("install failure trigger");

        let effects_applied = Cell::new(false);
        let candidate = AppSettings {
            theme: Theme::Dark,
            calendar_integration_enabled: true,
            ..initial
        };
        let result = save_settings_with_effects(
            &db,
            &Mutex::new(AppStateMachine::Idle),
            candidate,
            &crate::audio::start_gate::CaptureStartGate::new(),
            |_| {
                effects_applied.set(true);
                Ok(())
            },
        );
        let error = result.expect_err("persistence must fail");
        assert!(matches!(error, SettingsSaveError::NotCommitted { .. }));
        assert!(!error.committed());
        assert!(!effects_applied.get());
        let mut after = db.get_all_settings().expect("read settings after failure");
        after.sort();
        assert_eq!(after, before);
    }

    #[test]
    fn queued_recording_transition_is_seen_before_the_model_commit() {
        let (db, _dir) = test_db();
        let db = Arc::new(db);
        let initial = AppSettings::default();
        initial.save(&db).expect("save initial settings");
        let mut before = db.get_all_settings().expect("read initial settings");
        before.sort();

        let machine = Arc::new(Mutex::new(AppStateMachine::Idle));
        let mut transition = machine.lock().expect("lock machine before save");
        let started = Arc::new(Barrier::new(2));
        let worker_db = Arc::clone(&db);
        let worker_machine = Arc::clone(&machine);
        let worker_started = Arc::clone(&started);
        let candidate = AppSettings {
            theme: Theme::Dark,
            transcription_engine_id: "kyutai".into(),
            transcription_model_id: "stt-2.6b-en".into(),
            transcription_backend_id: "candle".into(),
            ..initial
        };
        let worker = std::thread::spawn(move || {
            worker_started.wait();
            save_settings_with_effects(
                &worker_db,
                &worker_machine,
                candidate,
                &crate::audio::start_gate::CaptureStartGate::new(),
                |_| Ok(()),
            )
        });

        started.wait();
        *transition = recording_machine();
        drop(transition);

        let result = worker.join().expect("join settings save");
        assert!(matches!(result, Err(SettingsSaveError::Rejected { .. })));
        let mut after = db.get_all_settings().expect("read settings after refusal");
        after.sort();
        assert_eq!(after, before, "the transition must win before commit");
    }

    #[test]
    fn poisoned_machine_lock_reports_not_committed_without_mutation() {
        let (db, _dir) = test_db();
        let initial = AppSettings::default();
        initial.save(&db).expect("save initial settings");
        let mut before = db.get_all_settings().expect("read initial settings");
        before.sort();

        let machine = Arc::new(Mutex::new(AppStateMachine::Idle));
        let poison = Arc::clone(&machine);
        let _ = std::thread::spawn(move || {
            let _guard = poison.lock().expect("lock machine for poisoning");
            panic!("inject poisoned machine lock");
        })
        .join();

        let effects_applied = Cell::new(false);
        let candidate = AppSettings {
            theme: Theme::Dark,
            ..initial
        };
        let result = save_settings_with_effects(
            &db,
            &machine,
            candidate,
            &crate::audio::start_gate::CaptureStartGate::new(),
            |_| {
                effects_applied.set(true);
                Ok(())
            },
        );
        let error = result.expect_err("poisoned machine lock must fail");
        assert!(matches!(error, SettingsSaveError::NotCommitted { .. }));
        assert!(!error.committed());
        assert!(!effects_applied.get());
        let mut after = db
            .get_all_settings()
            .expect("read settings after lock failure");
        after.sort();
        assert_eq!(after, before);
    }
}
