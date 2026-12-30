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
    let settings = AppSettings::load(&state.db)?;

    let permission = state.today.source.authorization();
    if !settings.calendar_integration_enabled || permission != PermState::Granted {
        return Ok(TodayCalendar::new(rank, permission, Vec::new()));
    }

    let source = Arc::clone(&state.today.source);
    let events = crate::async_runtime::spawn_blocking(move || {
        source.events(
            &settings.calendar_selected_ids,
            settings.calendar_only_with_others,
        )
    })
    .await
    .map_err(|e| format!("Calendar query failed: {e}"))??;

    Ok(TodayCalendar::new(
        rank,
        state.today.source.authorization(),
        events,
    ))
}

/// Open the macOS System Settings to the Calendars privacy pane.
pub fn open_calendar_settings() {
    crate::calendar::open_calendar_settings();
}
