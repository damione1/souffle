//! SOU-433: a program dictates over the app's local socket. All of it is real
//! from the program's connection to the end of the dictation, but the
//! microphone, the engine and what leaves for the app in front.

use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use crossbeam_channel::Receiver;
use serde_json::{Value, json};
use slint::ComponentHandle;
use souffle_lib::dictation_client::{ClientRequest, DictationServer, Host, Permit};
use souffle_lib::engine::mock::MockEngine;
use souffle_lib::frontmost::{FrontmostApp, FrontmostProcess};
use souffle_lib::native::bridge::NativeAction;
use souffle_lib::settings::AppSettings;
use souffle_lib::state_machine::AppStateMachine;

use crate::dictation_output::Recipient;
use crate::dictation_output::fake::Sent;
use crate::sleep_dictation_tests::{
    ALL_WORDS, Dictation, LAST_WORDS, SPOKEN, hearing_engine, segment,
};
use crate::ui_feedback_tests::{alone, settle_until};
use crate::{DictationDelivery, RecordingMode};

/// The app at rest, with its socket.
struct App {
    dictation: Dictation,
    server: &'static DictationServer,
}

impl App {
    fn new(engine: MockEngine) -> Self {
        let app = Self::refusing_programs(engine);
        allow_programs(&app.dictation);
        app
    }

    /// As installed, and as updated.
    fn refusing_programs(engine: MockEngine) -> Self {
        let dictation = Dictation::at_rest(engine);
        let db = Arc::clone(&dictation.state.db);
        let (weak, state) = (dictation.window.as_weak(), Arc::clone(&dictation.state));
        let server: &'static DictationServer = Box::leak(Box::default());
        server.set_host(Host::new(
            move || Permit::read(&db),
            move |request| {
                let state = Arc::clone(&state);
                weak.upgrade_in_event_loop(move |window| {
                    crate::dispatch_native_action(
                        &window,
                        &state,
                        &crate::StartupPresentationGate::new(),
                        NativeAction::DictationClient(request),
                    );
                })
                .unwrap();
            },
        ));
        Self { dictation, server }
    }

    fn program(&self, method: &str) -> Program {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method});
        Program::reading(self.server.connect(format!("{request}\n").as_bytes()))
    }

    /// A program whose dictation records.
    fn dictating(&self) -> Program {
        let program = self.program("dictation.start");
        self.wait_for_the_start();
        program
    }

    fn wait_for_the_start(&self) {
        let window = &self.dictation.window;
        settle_until("the dictation has started", || {
            window.get_recording_mode() == RecordingMode::Dictation
                && !window.get_recording_starting()
        });
    }

    /// Stops with `stop`, and lets the engine hear the last words.
    fn end(&self, stop: impl FnOnce()) {
        let session = self.dictation.session();
        stop();
        self.dictation.wait_for_the_drain();
        self.dictation.finish_the_drain(session);
        self.dictation.wait_for_the_view_to_close();
    }
}

fn allow_programs(dictation: &Dictation) {
    let db = &dictation.state.db;
    AppSettings {
        external_dictation_enabled: true,
        ..AppSettings::load(db).unwrap()
    }
    .save(db)
    .unwrap();
}

/// A program asking for a dictation, and its requests, which wait for the test
/// to hand them to the app.
fn asking(dictation: &Dictation) -> (Program, impl Fn() -> ClientRequest + use<>) {
    allow_programs(dictation);
    let db = Arc::clone(&dictation.state.db);
    let (submit, submitted) = crossbeam_channel::unbounded();
    let server: &'static DictationServer = Box::leak(Box::default());
    server.set_host(Host::new(
        move || Permit::read(&db),
        move |request| submit.send(request).unwrap(),
    ));
    let start = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"dictation.start\"}\n";
    let program = Program::reading(server.connect(start));
    (program, move || {
        submitted
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
    })
}

struct Program {
    connection: UnixStream,
    messages: Receiver<Value>,
}

impl Program {
    fn reading(connection: UnixStream) -> Self {
        let (heard, messages) = crossbeam_channel::unbounded();
        let lines = BufReader::new(connection.try_clone().unwrap()).lines();
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                let _ = heard.send(serde_json::from_str(&line).unwrap());
            }
        });
        Self {
            connection,
            messages,
        }
    }

    /// As when the process dies: the reading thread holds the connection too.
    fn leave(self) {
        self.connection.shutdown(Shutdown::Both).unwrap();
    }

    /// All it was told, the answer last, once the app has hung up.
    fn conversation(self) -> Vec<Value> {
        let told = std::cell::RefCell::new(Vec::new());
        settle_until("the app has answered the program", || {
            loop {
                match self.messages.try_recv() {
                    Ok(message) => told.borrow_mut().push(message),
                    Err(error) => return error.is_disconnected(),
                }
            }
        });
        told.into_inner()
    }

    fn answer(self) -> Value {
        self.conversation().pop().expect("an answer")
    }

    fn text(self) -> String {
        let answer = self.answer();
        let text = answer["result"]["text"].as_str();
        text.unwrap_or_else(|| panic!("no text: {answer}")).into()
    }

    fn error(self) -> String {
        let answer = self.answer();
        let code = answer["error"]["data"]["code"].as_str();
        code.unwrap_or_else(|| panic!("no error: {answer}")).into()
    }
}

fn hearing_twice() -> MockEngine {
    MockEngine::new()
        .with_transcribe_response(Ok(vec![segment(SPOKEN, 0.0)]), 2)
        .with_flush_response(Ok(vec![segment(LAST_WORDS, 1.0)]))
        .with_flush_response(Ok(vec![segment(LAST_WORDS, 1.0)]))
}

/// AC1, AC2, AC3.
#[test]
fn the_text_goes_to_the_program_whichever_way_the_dictation_is_stopped() {
    alone(|| {
        type Stop = fn(&App);
        let stops: [(&str, Stop); 5] = [
            ("the Stop button", |app| {
                app.dictation.window.invoke_stop_requested();
            }),
            ("the toggle shortcut", |app| {
                app.dictation.act(NativeAction::ToggleDictation);
            }),
            ("the hold shortcut", |app| {
                app.dictation.act(NativeAction::PttStop);
            }),
            ("the pill", |app| {
                app.dictation.act(NativeAction::StopDictation);
            }),
            ("another program", |app| {
                let answer = app.program("dictation.stop").answer();
                assert_eq!(answer["result"], json!({"active": true}));
            }),
        ];
        for (way, stop) in stops {
            let app = App::new(hearing_engine());
            let at_rest = Arc::strong_count(&app.dictation.output);
            let program = app.dictating();
            app.dictation.speak();
            app.end(|| stop(&app));

            let told = program.conversation();
            let states: Vec<_> = told
                .iter()
                .filter(|message| message["method"] == "dictation.state")
                .map(|message| message["params"]["state"].clone())
                .collect();
            assert_eq!(states, ["loading", "recording", "finalizing"], "{way}");
            let partial = json!({
                "jsonrpc": "2.0",
                "method": "dictation.partial",
                "params": {"confirmed": SPOKEN, "provisional": ""},
            });
            assert!(told.contains(&partial), "{way}: {told:?}");
            let answer = json!({"jsonrpc": "2.0", "id": 1, "result": {"text": ALL_WORDS}});
            assert_eq!(told.last(), Some(&answer), "{way}");

            settle_until("the dictation is over", || {
                Arc::strong_count(&app.dictation.output) == at_rest
            });
            assert_eq!(app.dictation.output.sent(), [], "{way}");
            assert_eq!(app.dictation.history(), [ALL_WORDS], "{way}");
            assert_eq!(app.dictation.window.get_dictation_recovery_text(), "");
        }
    });
}

/// AC4.
#[test]
fn a_program_that_leaves_ends_its_dictation_which_stays_in_the_history() {
    alone(|| {
        let app = App::new(hearing_engine());
        let at_rest = Arc::strong_count(&app.dictation.output);
        let program = app.dictating();
        app.dictation.speak();
        app.end(|| program.leave());
        settle_until("the dictation is over", || {
            Arc::strong_count(&app.dictation.output) == at_rest
        });
        assert_eq!(app.dictation.output.sent(), []);
        assert_eq!(app.dictation.history(), [ALL_WORDS]);
    });
}

/// AC4: its departure is a stop, kept until the start settles.
#[test]
fn a_program_that_leaves_during_the_start_closes_the_microphone() {
    alone(|| {
        let dictation = Dictation::at_rest(MockEngine::new());
        let (program, next_request) = asking(&dictation);
        dictation.act(NativeAction::DictationClient(next_request()));
        assert!(dictation.window.get_recording_starting());
        program.leave();
        dictation.act(NativeAction::DictationClient(next_request()));
        assert!(dictation.window.get_recording_stop_pending());

        dictation.wait_for_the_microphone_to_close();
        dictation.wait_for_the_view_to_close();
        assert_eq!(dictation.output.sent(), []);
        assert!(dictation.history().is_empty());
    });
}

#[test]
fn a_program_gone_before_the_app_gets_to_it_opens_no_microphone() {
    alone(|| {
        let dictation = Dictation::at_rest(MockEngine::new());
        let (program, next_request) = asking(&dictation);
        let start = next_request();
        program.leave();
        let left = next_request();
        for request in [start, left] {
            dictation.act(NativeAction::DictationClient(request));
        }
        assert_eq!(dictation.window.get_recording_mode(), RecordingMode::Idle);
        assert!(dictation.capture.is_empty());
    });
}

/// AC5, AC6: neither the user's dictation nor its paste changes.
#[test]
fn a_program_can_neither_take_over_nor_end_the_users_dictation() {
    alone(|| {
        let app = App::new(hearing_engine());
        app.dictation.act(NativeAction::ToggleDictation);
        app.wait_for_the_start();
        app.dictation.speak();
        let session = app.dictation.session();

        assert_eq!(app.program("dictation.start").error(), "busy");
        for method in ["dictation.stop", "dictation.cancel"] {
            let answer = app.program(method).answer();
            assert_eq!(answer["result"], json!({"active": false}), "{method}");
        }
        assert_eq!(app.dictation.session(), session);

        app.end(|| app.dictation.act(NativeAction::ToggleDictation));
        settle_until("the text is pasted", || {
            !app.dictation.output.sent().is_empty()
        });
        assert_eq!(
            app.dictation.output.sent()[0],
            Sent::Pasted(ALL_WORDS.into())
        );
    });
}

/// AC5.
#[test]
fn a_program_leaves_a_meeting_alone() {
    alone(|| {
        let app = App::new(MockEngine::new());
        let window = &app.dictation.window;
        window.on_stop_requested(|| panic!("the meeting was stopped"));
        window.on_cancel_dictation_requested(|| panic!("the meeting was cancelled"));
        window.set_recording_mode(RecordingMode::Meeting);

        assert_eq!(app.program("dictation.start").error(), "busy");
        for method in ["dictation.stop", "dictation.cancel"] {
            let answer = app.program(method).answer();
            assert_eq!(answer["result"], json!({"active": false}), "{method}");
        }
        assert_eq!(window.get_recording_mode(), RecordingMode::Meeting);
    });
}

#[test]
fn a_second_program_is_refused_and_the_first_gets_its_text() {
    alone(|| {
        let app = App::new(hearing_engine());
        let program = app.dictating();
        app.dictation.speak();
        assert_eq!(app.program("dictation.start").error(), "busy");
        app.end(|| app.dictation.window.invoke_stop_requested());
        assert_eq!(program.text(), ALL_WORDS);
    });
}

/// AC6: the destination goes with its dictation.
#[test]
fn the_dictation_after_a_programs_is_pasted_and_the_one_after_the_users_is_not() {
    alone(|| {
        for program_first in [true, false] {
            let app = App::new(hearing_twice());
            for for_a_program in [program_first, !program_first] {
                let already_sent = app.dictation.output.sent().len();
                let program = for_a_program.then(|| app.dictating());
                if !for_a_program {
                    app.dictation.act(NativeAction::ToggleDictation);
                    app.wait_for_the_start();
                }
                app.dictation.speak();
                app.end(|| app.dictation.act(NativeAction::ToggleDictation));
                match program {
                    Some(program) => {
                        assert_eq!(program.text(), ALL_WORDS);
                        assert_eq!(app.dictation.output.sent().len(), already_sent);
                    }
                    None => {
                        settle_until("the text is pasted and learned from", || {
                            app.dictation.output.sent().len() == already_sent + 2
                        });
                        assert_eq!(
                            app.dictation.output.sent()[already_sent],
                            Sent::Pasted(ALL_WORDS.into())
                        );
                    }
                }
            }
            assert_eq!(app.dictation.history(), [ALL_WORDS, ALL_WORDS]);
        }
    });
}

/// AC6: a shortcut pressed while a program's dictation ends asks for the
/// user's own.
#[test]
fn a_dictation_asked_for_while_a_programs_ends_is_the_users() {
    alone(|| {
        let app = App::new(hearing_twice());
        let program = app.dictating();
        app.dictation.speak();
        let session = app.dictation.session();
        app.dictation.act(NativeAction::ToggleDictation);
        app.dictation.wait_for_the_drain();
        app.dictation.act(NativeAction::ToggleDictation);
        app.dictation.finish_the_drain(session);
        assert_eq!(program.text(), ALL_WORDS);

        app.wait_for_the_start();
        app.dictation.speak();
        app.end(|| app.dictation.act(NativeAction::ToggleDictation));
        settle_until("the text is pasted", || {
            !app.dictation.output.sent().is_empty()
        });
        assert_eq!(
            app.dictation.output.sent()[0],
            Sent::Pasted(ALL_WORDS.into())
        );
    });
}

#[test]
fn a_cancelled_dictation_reaches_nobody() {
    alone(|| {
        type Cancel = fn(&App);
        let cancels: [(&str, Cancel); 2] = [
            ("Escape", |app| {
                app.dictation.act(NativeAction::CancelDictation);
            }),
            ("another program", |app| {
                let answer = app.program("dictation.cancel").answer();
                assert_eq!(answer["result"], json!({"active": true}));
            }),
        ];
        for (way, cancel) in cancels {
            let app = App::new(hearing_engine());
            let program = app.dictating();
            app.dictation.speak();
            app.end(|| cancel(&app));
            assert_eq!(program.error(), "cancelled", "{way}");
            assert_eq!(app.dictation.output.sent(), [], "{way}");
            assert!(app.dictation.history().is_empty(), "{way}");
        }
    });
}

#[test]
fn a_dictation_cancelled_during_its_start_is_not_said_to_finalize() {
    alone(|| {
        let dictation = Dictation::at_rest(MockEngine::new());
        let (program, next_request) = asking(&dictation);
        dictation.act(NativeAction::DictationClient(next_request()));
        assert!(dictation.window.get_recording_starting());
        dictation.act(NativeAction::CancelDictation);

        dictation.wait_for_the_microphone_to_close();
        dictation.wait_for_the_view_to_close();
        let told = program.conversation();
        assert_eq!(told.last().unwrap()["error"]["data"]["code"], "cancelled");
        assert!(
            told.iter()
                .all(|message| message["params"]["state"] != "finalizing"),
            "{told:?}"
        );
    });
}

#[test]
fn a_dictation_without_a_word_is_nothing_heard() {
    alone(|| {
        let app = App::new(MockEngine::new());
        let program = app.dictating();
        app.end(|| app.dictation.window.invoke_stop_requested());
        assert_eq!(program.error(), "nothing_heard");
        assert_eq!(app.dictation.output.sent(), []);
        assert!(app.dictation.history().is_empty());
    });
}

/// The text is offered in the app, as for any dictation the sleep interrupts.
#[test]
fn a_dictation_the_sleep_interrupts_is_an_error_for_its_program() {
    alone(|| {
        let app = App::new(hearing_engine());
        let program = app.dictating();
        app.dictation.speak();
        app.end(|| app.dictation.sleep());
        assert_eq!(program.error(), "interrupted");
        assert_eq!(
            app.dictation.window.get_dictation_recovery_text(),
            ALL_WORDS
        );
        assert_eq!(app.dictation.history(), [ALL_WORDS]);
        assert_eq!(app.dictation.output.sent(), []);
    });
}

/// The recording was over, its text was still being prepared.
#[test]
fn a_sleep_before_the_answer_withholds_the_text() {
    let dictation = Dictation::at_rest(MockEngine::new());
    let (program, next_request) = asking(&dictation);
    let ClientRequest::Start(_, asked) = next_request() else {
        panic!("not a start");
    };

    let started = dictation.state.system_sleep.mark();
    souffle_lib::commands::handle_system_will_sleep(&dictation.state);
    let delivery = souffle_lib::async_runtime::block_on(crate::finalize_dictation(
        Arc::clone(&dictation.state),
        ALL_WORDS.into(),
        FrontmostApp {
            process: FrontmostProcess::Unknown,
            name: None,
        },
        None,
        Recipient::Program(asked),
        started,
        &*dictation.output,
    ));
    assert_eq!(delivery, Ok(DictationDelivery::Withheld));
    assert_eq!(program.error(), "interrupted");
    assert_eq!(dictation.output.sent(), []);
}

#[test]
fn a_dictation_that_cannot_start_says_why_and_frees_the_app() {
    alone(|| {
        let mut app = App::new(hearing_engine());
        app.dictation.capture = crossbeam_channel::never();
        let answer = app.program("dictation.start").answer();
        assert_eq!(answer["error"]["data"]["code"], "failed");
        assert_eq!(
            answer["error"]["message"],
            "The microphone does not answer."
        );
        assert_eq!(
            app.dictation.window.get_recording_mode(),
            RecordingMode::Idle
        );
        assert!(app.dictation.state.dictation_owner.current().is_none());
    });
}

/// AC7, down to the capture thread. The switch in Settings opens the door, and
/// closes it again.
#[test]
fn the_microphone_stays_closed_until_the_user_allows_other_programs() {
    alone(|| {
        let app = App::refusing_programs(MockEngine::new());
        let window = &app.dictation.window;
        assert_eq!(app.program("dictation.start").error(), "not_allowed");
        assert_eq!(app.program("dictation.stop").error(), "not_allowed");
        assert_eq!(app.program("dictation.cancel").error(), "not_allowed");
        assert!(app.dictation.capture.is_empty());
        assert_eq!(window.get_recording_mode(), RecordingMode::Idle);

        let allowed = || Permit::read(&app.dictation.state.db).is_some();
        window.invoke_settings_external_dictation_enabled_changed(true);
        settle_until("the setting is saved", allowed);
        assert!(window.get_settings_external_dictation_enabled());
        let program = app.dictating();
        app.end(|| window.invoke_stop_requested());
        assert_eq!(program.error(), "nothing_heard");

        window.invoke_settings_external_dictation_enabled_changed(false);
        settle_until("the setting is saved", || !allowed());
        assert_eq!(app.program("dictation.start").error(), "not_allowed");
        assert!(matches!(
            app.dictation.state.current_machine_state().unwrap(),
            AppStateMachine::Ready { .. }
        ));
    });
}
