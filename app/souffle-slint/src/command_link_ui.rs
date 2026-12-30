//! The `souffle` command in Settings > System (SOU-445): its state is read when
//! the page shows. A change runs on a worker, as macOS may ask for a password.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, SharedString};
use souffle_lib::command_link::{ChangeEnd, CommandAction, CommandLink, CommandState};
use souffle_lib::i18n;
use souffle_slint::failures::{UserAction, log_safe};

use crate::{CommandLineUi, CommandLinkAction, CommandLinkState, MainWindow};

struct Reading {
    state: CommandState,
    can_link: bool,
}

impl Reading {
    fn of(command: &CommandLink) -> Self {
        Self {
            state: command.state(),
            can_link: command.can_link(),
        }
    }

    fn show(self, ui: &CommandLineUi) {
        let (state, detail) = match self.state {
            CommandState::Absent => (CommandLinkState::Absent, String::new()),
            CommandState::Installed(_) => (CommandLinkState::Installed, String::new()),
            CommandState::OtherCopy(link) => (
                CommandLinkState::OtherCopy,
                link.app().display().to_string(),
            ),
            CommandState::Gone(link) => (CommandLinkState::Gone, link.app().display().to_string()),
            CommandState::Broken(target) => {
                (CommandLinkState::Broken, target.display().to_string())
            }
            CommandState::Taken => (CommandLinkState::Taken, String::new()),
            CommandState::Unreadable(error) => (CommandLinkState::Unreadable, error),
        };
        ui.set_state(state);
        ui.set_detail(detail.into());
        ui.set_temporary(!self.can_link);
    }
}

/// `double_click` is the longest time between two clicks of one double click.
pub fn wire(window: &MainWindow, command: CommandLink, double_click: Duration) {
    let command = Arc::new(command);
    // Only what started last knows the state.
    let started = Rc::new(Cell::new(0_u64));
    let ui = window.global::<CommandLineUi>();

    let weak = window.as_weak();
    let (read, turns) = (Arc::clone(&command), Rc::clone(&started));
    ui.on_refresh_requested(move || {
        // A change in progress ends with a reading of its own.
        if weak
            .upgrade()
            .is_none_or(|window| window.global::<CommandLineUi>().get_busy())
        {
            return;
        }
        let turn = next(&turns);
        let read = Arc::clone(&read);
        let worker = souffle_lib::async_runtime::spawn_blocking(move || Reading::of(&read));
        let (weak, turns) = (weak.clone(), Rc::clone(&turns));
        slint::spawn_local(async move {
            let reading = worker.await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match reading {
                Ok(reading) if turns.get() == turn => {
                    reading.show(&window.global::<CommandLineUi>());
                }
                Ok(_) => {}
                Err(error) => tracing::error!("Command link not read: {}", log_safe(error)),
            }
        })
        .expect("slint event loop not running");
    });

    let weak = window.as_weak();
    ui.on_action_requested(move |action| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let ui = window.global::<CommandLineUi>();
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        ui.set_error(SharedString::default());
        next(&started);
        let command = Arc::clone(&command);
        let worker = souffle_lib::async_runtime::spawn_blocking(move || {
            let ended = command.apply(asked(action));
            (ended, Reading::of(&command))
        });
        let weak = weak.clone();
        slint::spawn_local(async move {
            let ended = worker.await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            let ui = window.global::<CommandLineUi>();
            let ended = match ended {
                Ok((ended, reading)) => {
                    reading.show(&ui);
                    ended
                }
                Err(error) => Err(error.to_string()),
            };
            ui.set_error(what_to_say(ended));
            // The button now offers the opposite action, and the second click
            // of a double click may still come.
            let weak = window.as_weak();
            slint::Timer::single_shot(double_click, move || {
                if let Some(window) = weak.upgrade() {
                    window.global::<CommandLineUi>().set_busy(false);
                }
            });
        })
        .expect("slint event loop not running");
    });
}

fn next(turns: &Cell<u64>) -> u64 {
    turns.set(turns.get() + 1);
    turns.get()
}

fn asked(action: CommandLinkAction) -> CommandAction {
    match action {
        CommandLinkAction::Install => CommandAction::Install,
        CommandLinkAction::Replace => CommandAction::Replace,
        CommandLinkAction::Uninstall => CommandAction::Uninstall,
    }
}

fn what_to_say(ended: Result<ChangeEnd, String>) -> SharedString {
    let messages = &i18n::current().strings().messages;
    match ended {
        Ok(ChangeEnd::Done | ChangeEnd::Cancelled) => SharedString::default(),
        Ok(ChangeEnd::Outdated) => messages.command_change_outdated.into(),
        Ok(ChangeEnd::FolderRefused) => messages.command_change_folder.into(),
        Err(error) => UserAction::ChangeCommand.failed(error),
    }
}
