use std::sync::Arc;

use crate::calendar::{self, CalendarInfo, TodayCalendar};
use crate::permissions::PermState;
use crate::settings::AppSettings;
use crate::state::AppState;

/// Calendars available for the settings picker. Errors when access is not
/// granted (the picker is only reachable once the permission flow succeeded).
pub async fn list_calendars() -> Result<Vec<CalendarInfo>, String> {
    crate::async_runtime::spawn_blocking(calendar::list_calendars)
        .await
        .map_err(|e| format!("Calendar query failed: {e}"))?
}

/// Today's timed events for the home view, none when the integration is off.
/// Missing permission is a state the UI renders, not an error, so it comes back
/// inside the payload.
pub async fn list_todays_calendar_events(state: Arc<AppState>) -> Result<TodayCalendar, String> {
    let rank = state.today.begin();
    crate::async_runtime::spawn_blocking(move || {
        let source = &state.today.source;
        let settings = AppSettings::load_read_only(&state.db)?;
        let permission = source.authorization();
        if !settings.calendar_integration_enabled || permission != PermState::Granted {
            return Ok(TodayCalendar::new(rank, permission, Vec::new()));
        }
        let events = source.events(
            &settings.calendar_selected_ids,
            settings.calendar_only_with_others,
        )?;
        Ok(TodayCalendar::new(rank, source.authorization(), events))
    })
    .await
    .map_err(|e| format!("Calendar query failed: {e}"))?
}

/// Open the macOS System Settings to the Calendars privacy pane.
pub fn open_calendar_settings() {
    crate::calendar::open_calendar_settings();
}
