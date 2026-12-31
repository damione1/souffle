//! The two switches that pause what plays during a recording.

use std::rc::Rc;

use slint::ComponentHandle;
use souffle_lib::commands::SettingsSaveLane;
use souffle_lib::settings::AppSettings;

use crate::MainWindow;
use crate::settings_io::SettingsIoCoordinator;

pub fn populate(window: &MainWindow, settings: &AppSettings) {
    window.set_settings_pause_media_supported(souffle_lib::media_pause::supported());
    window.set_settings_pause_media_during_dictation(settings.pause_media_during_dictation);
    window.set_settings_pause_media_during_meetings(settings.pause_media_during_meetings);
}

pub fn install(window: &MainWindow, settings_io: &Rc<SettingsIoCoordinator>) {
    let weak = window.as_weak();
    let io = Rc::clone(settings_io);
    window.on_settings_pause_media_during_dictation_changed(move |enabled| {
        save(&io, move |settings| {
            settings.pause_media_during_dictation = enabled;
        });
        if let Some(window) = weak.upgrade() {
            window.set_settings_pause_media_during_dictation(enabled);
        }
    });

    let weak = window.as_weak();
    let io = Rc::clone(settings_io);
    window.on_settings_pause_media_during_meetings_changed(move |enabled| {
        save(&io, move |settings| {
            settings.pause_media_during_meetings = enabled;
        });
        if let Some(window) = weak.upgrade() {
            window.set_settings_pause_media_during_meetings(enabled);
        }
    });
}

fn save(io: &Rc<SettingsIoCoordinator>, change: impl FnOnce(&mut AppSettings) + Send + 'static) {
    io.submit(SettingsSaveLane::General, change, |_, outcome| {
        crate::log_settings_save_outcome("settings", outcome);
    });
}
