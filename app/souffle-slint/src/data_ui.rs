//! Data + About tabs (SOU-188, remaining "Système" scope). See
//! `data_section.slint`'s doc comment for why "Export archive" uses a
//! native `osascript` folder picker instead of a Tauri dialog plugin.

use crate::MainWindow;
use souffle_lib::archive::DataStats;
use souffle_lib::commands::McpSetupInfo;
use souffle_lib::settings::AppSettings;

pub fn populate(window: &MainWindow, settings: &AppSettings) {
    window.set_settings_meeting_audio_retention(crate::settings_ui::audio_retention_to_slint(
        settings.meeting_audio_retention,
    ));
    window.set_settings_auto_update_check(settings.auto_update_check_enabled);
}

pub fn populate_stats(window: &MainWindow, stats: &DataStats) {
    let kib = |bytes: u64| (bytes as f64 / 1024.0) as f32;
    window.set_settings_data_stats(crate::DataStats {
        loaded: true,
        database_kib: kib(stats.db_size_bytes),
        recordings_kib: kib(stats.recordings_size_bytes),
        meetings: i32::try_from(stats.meeting_count).unwrap_or(i32::MAX),
        dictations: i32::try_from(stats.dictation_count).unwrap_or(i32::MAX),
        files: i32::try_from(stats.file_count).unwrap_or(i32::MAX),
    });
}

pub fn populate_mcp(window: &MainWindow, info: &McpSetupInfo) {
    window.set_settings_mcp_exists(info.exists);
    window.set_settings_mcp_claude_desktop_snippet(info.claude_desktop_snippet.as_str().into());
    window.set_settings_mcp_claude_code_command(info.claude_code_command.as_str().into());
}
