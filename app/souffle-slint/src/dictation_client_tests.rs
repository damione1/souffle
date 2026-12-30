//! SOU-433: a program dictates over the app's local socket. All of it is real
//! from the program's connection to the end of the dictation, but the
//! microphone, the engine and what leaves for the app in front.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crossbeam_channel::Receiver;
use serde_json::{Value, json};
use slint::ComponentHandle;
use souffle_lib::commands::{
    FileTranscriptionEvent, FileTranscriptionFailure, start_file_transcription,
};
use souffle_lib::dictation_client::{ClientRequest, DictationClients, DictationServer, Host};
use souffle_lib::engine::mock::MockEngine;
use souffle_lib::engine::{EngineError, default_transcription_profile};
use souffle_lib::frontmost::{FrontmostApp, FrontmostProcess};
use souffle_lib::native::bridge::NativeAction;
use souffle_lib::settings::{
    AppBranchPolish, AppBranchRule, AppBranchTarget, AppSettings, DictationPolishTemplate,
    PolishTemplateId,
};
use souffle_lib::state_machine::AppStateMachine;
use souffle_lib::summary::SummaryProviderChoice;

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
        let (weak, state) = (dictation.window.as_weak(), Arc::clone(&dictation.state));
        let app = Arc::clone(&state);
        let server: &'static DictationServer = Box::leak(Box::default());
        server.set_host(Host::new(
            move || app.dictation_clients.permit(&app.db),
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
        self.asking(&json!({"jsonrpc": "2.0", "id": 1, "method": method}))
    }

    fn program_naming(&self, app: &str) -> Program {
        let (method, params) = ("dictation.start", json!({"app": app}));
        self.asking(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
    }

    fn asking(&self, request: &Value) -> Program {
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
    asking_for(dictation, "dictation.start", DictationServer::new())
}

fn asking_for(
    dictation: &Dictation,
    method: &str,
    server: DictationServer,
) -> (Program, impl Fn() -> ClientRequest + use<>) {
    allow_programs(dictation);
    let app = Arc::clone(&dictation.state);
    let (submit, submitted) = crossbeam_channel::unbounded();
    let server: &'static DictationServer = Box::leak(Box::new(server));
    server.set_host(Host::new(
        move || app.dictation_clients.permit(&app.db),
        move |request| submit.send(request).unwrap(),
    ));
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method});
    let program = Program::reading(server.connect(format!("{request}\n").as_bytes()));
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

    /// As [`Self::error`], for a dictation that ended before [`LAST_WORDS`]:
    /// the engine still had them to give.
    fn error_without_the_last_words(self, code: &str) {
        let told = Value::Array(self.conversation());
        let answer = told.as_array().unwrap().last().expect("an answer");
        assert_eq!(answer["error"]["data"]["code"], code, "{told}");
        assert!(!told.to_string().contains(LAST_WORDS), "{told}");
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
fn a_program_that_leaves_during_the_start_opens_no_microphone() {
    alone(|| {
        let dictation = Dictation::at_rest(MockEngine::new());
        let (program, next_request) = asking(&dictation);
        dictation.act(NativeAction::DictationClient(next_request()));
        assert!(dictation.window.get_recording_starting());
        program.leave();
        dictation.act(NativeAction::DictationClient(next_request()));
        assert!(dictation.window.get_recording_stop_pending());

        let opened = dictation.wait_for_the_microphone_to_close();
        assert!(!opened, "nobody waits for this dictation");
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
            program.error_without_the_last_words("cancelled");
            assert_eq!(app.dictation.output.sent(), [], "{way}");
            assert!(app.dictation.history().is_empty(), "{way}");
        }
    });
}

/// The interface no longer holds the program by then: the stop has taken it.
#[test]
fn a_sleep_during_the_last_words_keeps_them_from_the_program() {
    alone(|| {
        let app = App::new(hearing_engine());
        let program = app.dictating();
        app.dictation.speak();
        let session = app.dictation.session();
        app.dictation.window.invoke_stop_requested();
        app.dictation.wait_for_the_drain();
        app.dictation.sleep();
        app.dictation.finish_the_drain(session);
        app.dictation.wait_for_the_view_to_close();
        program.error_without_the_last_words("interrupted");
        assert_eq!(app.dictation.history(), [ALL_WORDS]);
    });
}

/// The cancelled dictation still has to start before it can end.
#[test]
fn a_program_that_cancels_during_the_start_leaves_the_users_next_dictation_alone() {
    alone(|| {
        let dictation = Dictation::at_rest(hearing_twice());
        let (program, next_request) = asking(&dictation);
        dictation.act(NativeAction::DictationClient(next_request()));
        assert!(dictation.window.get_recording_starting());
        dictation.act(NativeAction::StopDictation);
        dictation.act(NativeAction::ToggleDictation);
        let (canceller, cancel) =
            asking_for(&dictation, "dictation.cancel", DictationServer::new());
        dictation.act(NativeAction::DictationClient(cancel()));
        assert_eq!(canceller.answer()["result"], json!({"active": true}));

        let opened = dictation.wait_for_the_microphone_to_close();
        assert!(!opened, "the dictation was cancelled first");
        program.error_without_the_last_words("cancelled");

        let window = &dictation.window;
        settle_until("the user's dictation has started", || {
            window.get_recording_mode() == RecordingMode::Dictation
                && !window.get_recording_starting()
                && !dictation.state.next_dictation.is_previous_ending()
        });
        dictation.speak();
        dictation.act(NativeAction::ToggleDictation);
        assert!(dictation.wait_for_the_microphone_to_close());
        dictation.wait_for_the_view_to_close();
        settle_until("the text is pasted", || !dictation.output.sent().is_empty());
        assert_eq!(dictation.output.sent()[0], Sent::Pasted(ALL_WORDS.into()));
        assert_eq!(dictation.history(), [ALL_WORDS]);
    });
}

/// The interface was busy for longer than the program could wait.
#[test]
fn a_stop_or_a_cancel_given_up_does_not_end_the_next_dictation() {
    alone(|| {
        for method in ["dictation.stop", "dictation.cancel"] {
            let app = App::new(hearing_twice());
            let first = app.dictating();
            let hasty = DictationServer::giving_up_after(std::time::Duration::ZERO);
            let (program, late_request) = asking_for(&app.dictation, method, hasty);
            assert_eq!(program.error(), "failed", "{method}");
            app.dictation.speak();
            app.end(|| app.dictation.window.invoke_stop_requested());
            assert_eq!(first.text(), ALL_WORDS);

            let second = app.dictating();
            app.dictation
                .act(NativeAction::DictationClient(late_request()));
            app.dictation.speak();
            app.end(|| app.dictation.window.invoke_stop_requested());
            assert_eq!(second.text(), ALL_WORDS, "{method}");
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

/// Its engine hears [`SPOKEN`] if anything is said, and fails on its last pass.
fn app_failing_to_drain() -> App {
    let engine = MockEngine::new()
        .with_transcribe_response(Ok(vec![segment(SPOKEN, 0.0)]), 1)
        .with_flush_response(Err(EngineError::InferenceError("no last pass".into())));
    let app = App::new(engine);
    let state = &app.dictation.state;
    // As in the running app, which the engine tells that its session died.
    state.engine_actor.attach_app(Arc::clone(state));
    app
}

/// Its engine fails on the end of the audio, and then ends well.
fn app_missing_the_end(speak: bool) -> App {
    let engine = if speak {
        MockEngine::new().with_transcribe_response(Ok(vec![segment(SPOKEN, 0.0)]), 1)
    } else {
        MockEngine::new()
    };
    let failure = EngineError::InferenceError("no end".into());
    App::new(engine.with_transcribe_response(Err(failure), 1))
}

/// What a program is told of a dictation whose last pass fails.
fn error_of_a_failed_drain(app: &App, speak: bool, stop: impl FnOnce()) -> String {
    let at_rest = Arc::strong_count(&app.dictation.output);
    let program = app.dictating();
    if speak {
        app.dictation.speak();
    }
    app.end(stop);
    let error = program.error();
    settle_until("the dictation is over", || {
        Arc::strong_count(&app.dictation.output) == at_rest
    });
    assert_eq!(app.dictation.output.sent(), []);
    error
}

#[test]
fn a_program_is_not_given_the_words_heard_before_the_last_pass_failed() {
    alone(|| {
        let app = app_failing_to_drain();
        let window = &app.dictation.window;
        let error = error_of_a_failed_drain(&app, true, || window.invoke_stop_requested());
        assert_eq!(error, "failed");
        assert_eq!(app.dictation.history(), [SPOKEN]);
        assert_eq!(window.get_dictation_recovery_text(), "");
    });
}

#[test]
fn a_last_pass_that_fails_is_not_nothing_heard() {
    alone(|| {
        let app = app_failing_to_drain();
        let window = &app.dictation.window;
        let error = error_of_a_failed_drain(&app, false, || window.invoke_stop_requested());
        assert_eq!(error, "failed");
        assert!(app.dictation.history().is_empty());
    });
}

#[test]
fn a_last_pass_that_fails_during_a_sleep_is_a_failure() {
    alone(|| {
        let app = app_failing_to_drain();
        let error = error_of_a_failed_drain(&app, true, || app.dictation.sleep());
        assert_eq!(error, "failed");
        assert_eq!(app.dictation.history(), [SPOKEN]);
        assert_eq!(app.dictation.window.get_dictation_recovery_text(), SPOKEN);
    });
}

#[test]
fn a_program_is_told_that_the_engine_failed_on_the_end_of_the_audio() {
    alone(|| {
        for speak in [true, false] {
            let app = app_missing_the_end(speak);
            let error = error_of_a_failed_drain(&app, speak, || {
                app.dictation.send_the_end_of_a_word();
                app.dictation.window.invoke_stop_requested();
            });
            assert_eq!(error, "failed");
            let heard: &[&str] = if speak { &[SPOKEN] } else { &[] };
            assert_eq!(app.dictation.history(), heard);
        }
    });
}

/// The user dictates, and the end is missing.
fn assert_pasted_as_heard(app: &App, speak: bool, stop: impl FnOnce()) {
    let at_rest = Arc::strong_count(&app.dictation.output);
    app.dictation.act(NativeAction::ToggleDictation);
    app.wait_for_the_start();
    if speak {
        app.dictation.speak();
    }
    app.end(stop);
    settle_until("the dictation is over", || {
        Arc::strong_count(&app.dictation.output) == at_rest
    });
    let heard: &[&str] = if speak { &[SPOKEN] } else { &[] };
    let pasted = heard.first().map(|text| Sent::Pasted((*text).into()));
    assert_eq!(app.dictation.output.sent().first(), pasted.as_ref());
    assert_eq!(app.dictation.history(), heard);
    assert_eq!(app.dictation.window.get_dictation_recovery_text(), "");
}

#[test]
fn the_users_dictation_whose_last_pass_fails_is_pasted_as_heard() {
    alone(|| {
        for speak in [true, false] {
            let app = app_failing_to_drain();
            assert_pasted_as_heard(&app, speak, || {
                app.dictation.act(NativeAction::ToggleDictation);
            });
            let app = app_missing_the_end(speak);
            assert_pasted_as_heard(&app, speak, || {
                app.dictation.send_the_end_of_a_word();
                app.dictation.act(NativeAction::ToggleDictation);
            });
            assert!(matches!(
                app.dictation.state.current_machine_state().unwrap(),
                AppStateMachine::Ready { .. }
            ));
        }
    });
}

/// Its engine fails on a frame, then hears [`SPOKEN`] in the next one.
fn app_skipping_a_frame() -> App {
    let skipped = Err(EngineError::InferenceError("one frame".into()));
    App::new(
        MockEngine::new()
            .with_transcribe_response(skipped, 1)
            .with_transcribe_response(Ok(vec![segment(SPOKEN, 0.0)]), 1),
    )
}

fn speak_past_a_skipped_frame(app: &App) {
    app.dictation.send_speech();
    app.dictation.speak();
}

#[test]
fn a_program_is_told_that_the_engine_skipped_a_frame() {
    alone(|| {
        let app = app_skipping_a_frame();
        let error = error_of_a_failed_drain(&app, false, || {
            speak_past_a_skipped_frame(&app);
            app.dictation.window.invoke_stop_requested();
        });
        assert_eq!(error, "failed");
        assert_eq!(app.dictation.history(), [SPOKEN]);
    });
}

#[test]
fn the_users_dictation_with_a_skipped_frame_is_pasted_as_heard() {
    alone(|| {
        let app = app_skipping_a_frame();
        let at_rest = Arc::strong_count(&app.dictation.output);
        app.dictation.act(NativeAction::ToggleDictation);
        app.wait_for_the_start();
        speak_past_a_skipped_frame(&app);
        app.end(|| app.dictation.window.invoke_stop_requested());
        settle_until("the dictation is over", || {
            Arc::strong_count(&app.dictation.output) == at_rest
        });
        assert_eq!(
            app.dictation.output.sent().first(),
            Some(&Sent::Pasted(SPOKEN.into()))
        );
        assert_eq!(app.dictation.history(), [SPOKEN]);
        assert_eq!(app.dictation.window.get_dictation_recovery_text(), "");
    });
}

type LosingEnd = fn(&App, u64);

/// The ways the end of the audio is lost, once the stop drains.
const LOSING_ENDS: [(&str, LosingEnd); 2] = [
    ("its last samples found no room", |app, session| {
        app.dictation.lose_audio();
        app.dictation.finish_the_drain(session);
    }),
    ("the microphone never said it was over", |_, _| {}),
];

fn end_losing_audio(app: &App, end: LosingEnd) {
    let session = app.dictation.session();
    app.dictation.window.invoke_stop_requested();
    app.dictation.wait_for_the_drain();
    end(app, session);
    // The engine gives up on the marker after a few seconds.
    settle_until("the drain is over", || {
        matches!(
            app.dictation.state.current_machine_state().unwrap(),
            AppStateMachine::Ready { .. }
        )
    });
    app.dictation.wait_for_the_view_to_close();
}

/// Its engine hears [`ALL_WORDS`], or nothing: it knows of no loss.
fn app_hearing(speak: bool) -> App {
    App::new(if speak {
        hearing_engine()
    } else {
        MockEngine::new()
    })
}

#[test]
fn a_program_is_told_that_the_end_of_its_audio_was_lost() {
    alone(|| {
        for (way, end) in LOSING_ENDS {
            for speak in [true, false] {
                let app = app_hearing(speak);
                let at_rest = Arc::strong_count(&app.dictation.output);
                let program = app.dictating();
                if speak {
                    app.dictation.speak();
                }
                end_losing_audio(&app, end);
                assert_eq!(program.error(), "failed", "{way}, speech: {speak}");
                settle_until("the dictation is over", || {
                    Arc::strong_count(&app.dictation.output) == at_rest
                });
                let heard: &[&str] = if speak { &[ALL_WORDS] } else { &[] };
                assert_eq!(app.dictation.history(), heard, "{way}");
                assert_eq!(app.dictation.output.sent(), [], "{way}");
            }
        }
    });
}

#[test]
fn the_users_dictation_whose_last_audio_was_lost_is_pasted_as_heard() {
    alone(|| {
        for (way, end) in LOSING_ENDS {
            for speak in [true, false] {
                let app = app_hearing(speak);
                let at_rest = Arc::strong_count(&app.dictation.output);
                app.dictation.act(NativeAction::ToggleDictation);
                app.wait_for_the_start();
                if speak {
                    app.dictation.speak();
                }
                end_losing_audio(&app, end);
                settle_until("the dictation is over", || {
                    Arc::strong_count(&app.dictation.output) == at_rest
                });
                let heard: &[&str] = if speak { &[ALL_WORDS] } else { &[] };
                let pasted = heard.first().map(|text| Sent::Pasted((*text).into()));
                assert_eq!(
                    app.dictation.output.sent().first(),
                    pasted.as_ref(),
                    "{way}"
                );
                assert_eq!(app.dictation.history(), heard, "{way}");
                assert_eq!(app.dictation.window.get_dictation_recovery_text(), "");
            }
        }
    });
}

/// The Mac fell asleep between the request and the interface.
#[test]
fn a_start_queued_across_a_sleep_is_interrupted_and_leaves_the_app_free() {
    alone(|| {
        let dictation = Dictation::at_rest(hearing_engine());
        let (program, next_request) = asking(&dictation);
        let start = next_request();
        dictation.sleep();
        dictation.act(NativeAction::SystemWokeUp);
        dictation.act(NativeAction::DictationClient(start));
        assert_eq!(dictation.window.get_recording_mode(), RecordingMode::Idle);
        assert!(dictation.capture.is_empty());
        assert_eq!(program.error(), "interrupted");

        dictation.act(NativeAction::ToggleDictation);
        settle_until("the user's dictation has started", || {
            dictation.window.get_recording_mode() == RecordingMode::Dictation
                && !dictation.window.get_recording_starting()
        });
        dictation.speak();
        dictation.act(NativeAction::ToggleDictation);
        assert!(dictation.wait_for_the_microphone_to_close());
        dictation.wait_for_the_view_to_close();
        settle_until("the text is pasted", || !dictation.output.sent().is_empty());
        assert_eq!(dictation.output.sent()[0], Sent::Pasted(ALL_WORDS.into()));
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
        program.error_without_the_last_words("interrupted");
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

fn switch(dictation: &Dictation, enabled: bool) {
    let window = &dictation.window;
    window.invoke_settings_external_dictation_enabled_changed(enabled);
}

/// AC7: the requests were allowed when they were made.
#[test]
fn requests_waiting_when_the_setting_is_switched_off_do_nothing() {
    alone(|| {
        let dictation = Dictation::at_rest(MockEngine::new());
        let (start, start_request) = asking(&dictation);
        let (start_request, ends) = (
            start_request(),
            ["dictation.stop", "dictation.cancel"].map(|method| {
                let (program, request) = asking_for(&dictation, method, DictationServer::new());
                (program, request())
            }),
        );
        switch(&dictation, false);
        assert_eq!(start.error(), "not_allowed");
        dictation.act(NativeAction::DictationClient(start_request));
        for (program, request) in ends {
            dictation.act(NativeAction::DictationClient(request));
            assert_eq!(program.error(), "not_allowed");
        }
        assert_eq!(dictation.window.get_recording_mode(), RecordingMode::Idle);
        assert!(dictation.capture.is_empty());
    });
}

/// AC7: the start is on its way to the capture thread.
#[test]
fn switching_the_setting_off_during_the_start_keeps_the_microphone_closed() {
    alone(|| {
        let dictation = Dictation::at_rest(MockEngine::new());
        let (program, next_request) = asking(&dictation);
        dictation.act(NativeAction::DictationClient(next_request()));
        assert!(dictation.window.get_recording_starting());
        switch(&dictation, false);

        let opened = dictation.wait_for_the_microphone_to_close();
        assert!(!opened, "the setting is off");
        assert_eq!(program.error(), "not_allowed");
        dictation.wait_for_the_view_to_close();
        assert_eq!(dictation.output.sent(), []);
        assert!(dictation.history().is_empty());
    });
}

/// AC7: the text stays the user's, in the history.
#[test]
fn switching_the_setting_off_ends_a_programs_dictation_without_its_text() {
    alone(|| {
        let app = App::new(hearing_twice());
        let at_rest = Arc::strong_count(&app.dictation.output);
        let program = app.dictating();
        app.dictation.speak();
        let session = app.dictation.session();
        switch(&app.dictation, false);
        app.dictation.wait_for_the_drain();
        // Without waiting for the engine.
        program.error_without_the_last_words("not_allowed");
        app.dictation.finish_the_drain(session);
        app.dictation.wait_for_the_view_to_close();
        settle_until("the dictation is over", || {
            Arc::strong_count(&app.dictation.output) == at_rest
        });
        assert_eq!(app.dictation.history(), [ALL_WORDS]);
        assert_eq!(app.dictation.output.sent(), []);

        app.dictation.act(NativeAction::ToggleDictation);
        app.wait_for_the_start();
        switch(&app.dictation, false);
        app.dictation.speak();
        app.end(|| app.dictation.act(NativeAction::ToggleDictation));
        settle_until("the user's own text is pasted", || {
            !app.dictation.output.sent().is_empty()
        });
        assert_eq!(
            app.dictation.output.sent()[0],
            Sent::Pasted(ALL_WORDS.into())
        );
    });
}

/// AC7: the recording was over, its text was still being prepared.
#[test]
fn switching_the_setting_off_before_the_answer_withholds_the_text() {
    alone(|| {
        let dictation = Dictation::at_rest(MockEngine::new());
        let (program, next_request) = asking(&dictation);
        let ClientRequest::Start(_, asked) = next_request() else {
            panic!("not a start");
        };
        switch(&dictation, false);
        souffle_lib::async_runtime::block_on(crate::finalize_dictation(
            Arc::clone(&dictation.state),
            ALL_WORDS.into(),
            FrontmostApp {
                process: FrontmostProcess::Unknown,
                name: None,
            },
            None,
            Recipient::Program(asked),
            dictation.state.system_sleep.mark(),
            &*dictation.output,
        ))
        .unwrap();
        assert_eq!(program.error(), "not_allowed");
        assert_eq!(dictation.output.sent(), []);
        assert_eq!(dictation.history(), [ALL_WORDS]);
    });
}

/// Off holds until the app quits, and the switch says so. The next launch can
/// only read what is stored, which the save error is about.
#[test]
fn switching_the_setting_off_counts_even_if_it_cannot_be_saved() {
    alone(|| {
        let app = App::new(MockEngine::new());
        let window = &app.dictation.window;
        for change in ["INSERT", "UPDATE"] {
            app.dictation.sql(&format!(
                "CREATE TRIGGER refuse_{change} BEFORE {change} ON settings
                 BEGIN SELECT RAISE(ABORT, 'refused by the test'); END"
            ));
        }
        switch(&app.dictation, false);
        settle_until("the save fails", || {
            !window.get_settings_save_error().is_empty()
        });
        assert!(window.get_settings_external_dictation_withdrawn());
        assert_eq!(app.program("dictation.start").error(), "not_allowed");
        assert!(app.dictation.capture.is_empty());

        app.dictation
            .sql("DROP TRIGGER refuse_INSERT; DROP TRIGGER refuse_UPDATE;");
        switch(&app.dictation, true);
        let state = &app.dictation.state;
        settle_until("the setting is saved", || {
            !state.dictation_clients.is_withdrawn()
        });
        assert!(!window.get_settings_external_dictation_withdrawn());
        app.dictating();
    });
}

/// What the switch in Settings shows.
fn shows_on(window: &crate::MainWindow) -> bool {
    window.get_settings_external_dictation_enabled()
        && !window.get_settings_external_dictation_withdrawn()
}

/// The yes is stored, but the app fails to read its settings back: the switch
/// returns to off.
#[test]
fn a_yes_the_switch_does_not_show_lets_no_program_in() {
    alone(|| {
        let app = App::refusing_programs(MockEngine::new());
        let (window, state) = (&app.dictation.window, &app.dictation.state);
        for change in ["INSERT", "UPDATE"] {
            app.dictation.sql(&format!(
                "CREATE TRIGGER spoil_{change} AFTER {change} ON settings
                 BEGIN UPDATE settings SET value = '{{' WHERE key = 'theme'; END"
            ));
        }
        switch(&app.dictation, true);
        settle_until("the settings are found unreadable", || {
            window.get_settings_save_error_unavailable()
        });
        app.dictation.sql(
            "DROP TRIGGER spoil_INSERT; DROP TRIGGER spoil_UPDATE;
             DELETE FROM settings WHERE key = 'theme';",
        );
        assert!(DictationClients::default().permit(&state.db).is_some());
        assert!(!shows_on(window));
        assert_eq!(app.program("dictation.start").error(), "not_allowed");
        assert!(app.dictation.capture.is_empty());

        switch(&app.dictation, true);
        settle_until("the setting is saved", || {
            state.dictation_clients.permit(&state.db).is_some()
        });
        assert!(shows_on(window));
        app.dictating();
    });
}

/// Its cleanup asks for no permission. The setting is off in the database only,
/// as another writer would leave it.
#[test]
fn a_program_that_leaves_ends_its_dictation_with_the_setting_off() {
    alone(|| {
        let app = App::new(hearing_engine());
        let at_rest = Arc::strong_count(&app.dictation.output);
        let program = app.dictating();
        app.dictation.speak();
        app.dictation
            .sql("UPDATE settings SET value = 'false' WHERE key = 'external_dictation_enabled'");
        assert_eq!(app.program("dictation.stop").error(), "not_allowed");
        app.end(|| program.leave());
        settle_until("the dictation is over", || {
            Arc::strong_count(&app.dictation.output) == at_rest
        });
        assert_eq!(app.dictation.history(), [ALL_WORDS]);
        assert_eq!(app.dictation.output.sent(), []);
    });
}

#[test]
fn a_program_hears_the_words_as_the_dictionary_writes_them() {
    alone(|| {
        let app = App::new(hearing_engine());
        let db = &app.dictation.state.db;
        db.add_dictionary_entry("Voigt", Some("voit"), None)
            .unwrap();
        let program = app.dictating();
        let session = app.dictation.session();
        app.dictation.send_speech();
        settle_until("the first words are shown", || {
            !app.dictation.window.get_live_text().is_empty()
        });
        app.dictation.window.invoke_stop_requested();
        app.dictation.wait_for_the_drain();
        app.dictation.finish_the_drain(session);
        let told = program.conversation();
        let partial = told
            .iter()
            .find(|message| message["method"] == "dictation.partial")
            .expect("a partial text");
        assert_eq!(partial["params"]["confirmed"], "on se Voigt");
        assert_eq!(told.last().unwrap()["result"]["text"], "on se Voigt mardi");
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

        let state = &app.dictation.state;
        let allowed = || state.dictation_clients.permit(&state.db).is_some();
        window.invoke_settings_external_dictation_enabled_changed(true);
        settle_until("the setting is saved", allowed);
        assert!(window.get_settings_external_dictation_enabled());
        let program = app.dictating();
        app.end(|| window.invoke_stop_requested());
        assert_eq!(program.error(), "nothing_heard");

        // What the app will find when it next opens.
        let allowed_from_now_on = || DictationClients::default().permit(&state.db).is_some();
        assert!(allowed_from_now_on());
        window.invoke_settings_external_dictation_enabled_changed(false);
        assert_eq!(app.program("dictation.start").error(), "not_allowed");
        settle_until("the setting is saved", || !allowed_from_now_on());
        assert!(!shows_on(window));
        assert!(matches!(
            app.dictation.state.current_machine_state().unwrap(),
            AppStateMachine::Ready { .. }
        ));
    });
}

/// No app of the Mac that runs the tests is called this: the start of a
/// dictation looks at the one really in front.
const NAMED: &str = "Zephyr Desk";

/// The styles the user has: theirs for every app, that of Notes, which is in
/// front, and that of [`NAMED`].
const STYLES: [&str; 3] = ["GENERAL", "FRONT", "NAMED"];

/// An Ollama that puts the style it is asked for ahead of the dictation.
#[derive(Default)]
struct Rewriter {
    requests: AtomicUsize,
    /// Held by a test to keep a rewrite waiting.
    turn: Mutex<()>,
}

impl Rewriter {
    fn serving(
        dictation: &Dictation,
        everywhere: bool,
        in_front: AppBranchPolish,
        named: AppBranchPolish,
    ) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let rule = |pattern: &str, style: &str, polish| AppBranchRule {
            enabled: true,
            polish,
            ..AppBranchRule::new(
                pattern.into(),
                AppBranchTarget::Template(PolishTemplateId(style.into())),
            )
        };
        let db = &dictation.state.db;
        AppSettings {
            dictation_polish_enabled: everywhere,
            dictation_polish_template_id: "GENERAL".into(),
            dictation_polish_templates: STYLES
                .map(|style| DictationPolishTemplate {
                    id: style.into(),
                    label: style.into(),
                    prompt: format!("Write in the {style} style."),
                })
                .into(),
            dictation_app_branches: vec![
                rule("notes", "FRONT", in_front),
                rule("zephyr", "NAMED", named),
            ],
            summary_provider: SummaryProviderChoice::Ollama,
            ollama_url: format!("http://{}", listener.local_addr().unwrap()),
            ..AppSettings::load(db).unwrap()
        }
        .save(db)
        .unwrap();
        let rewriter = Arc::new(Self::default());
        let serving = Arc::clone(&rewriter);
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                serving.answer(BufReader::new(connection.unwrap()));
            }
        });
        rewriter
    }

    fn answer(&self, mut connection: BufReader<TcpStream>) {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(connection.read_line(&mut head).unwrap(), 0);
        }
        let head = head.to_lowercase();
        let length = head.split("content-length: ").nth(1).map_or(0, |rest| {
            rest.lines().next().unwrap().parse::<usize>().unwrap()
        });
        let mut body = vec![0; length];
        connection.read_exact(&mut body).unwrap();
        let answer = if head.starts_with("get /api/tags ") {
            json!({"models": [{"name": "qwen2.5:7b"}]})
        } else if head.starts_with("post /api/generate ") {
            drop(self.turn.lock().unwrap());
            let request: Value = serde_json::from_slice(&body).unwrap();
            let prompt = request["prompt"].as_str().unwrap();
            // Without a prompt, it is only asked to load the model.
            let style = STYLES.iter().find(|style| prompt.contains(**style));
            let text = style.map(|style| format!("{style} {ALL_WORDS}"));
            json!({"response": text.unwrap_or_default(), "done": true})
        } else {
            json!({})
        };
        let answer = format!("{answer}\n");
        write!(
            connection.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        )
        .unwrap();
    }
}

/// SOU-438 AC1 to AC4, AC6 for the history, and AC7 for the dictation that
/// follows.
#[test]
fn a_program_gets_the_style_of_the_app_it_names() {
    alone(|| {
        use AppBranchPolish::{Always, Never};
        for (named, rule, expected) in [
            (Some(NAMED), Always, "NAMED on se voit mardi"),
            (Some(NAMED), Never, ALL_WORDS),
            (Some("Other"), Always, "GENERAL on se voit mardi"),
            (None, Always, "FRONT on se voit mardi"),
        ] {
            let app = App::new(hearing_twice());
            let at_rest = Arc::strong_count(&app.dictation.output);
            let rewriter = Rewriter::serving(&app.dictation, true, Always, rule);
            let program = match named {
                Some(name) => app.program_naming(name),
                None => app.program("dictation.start"),
            };
            app.wait_for_the_start();
            app.dictation.speak();
            app.end(|| app.dictation.window.invoke_stop_requested());
            assert_eq!(program.text(), expected, "{named:?} {rule:?}");
            if rule == Never {
                assert_eq!(rewriter.requests.load(Ordering::SeqCst), 0);
            }

            app.dictation.act(NativeAction::ToggleDictation);
            app.wait_for_the_start();
            app.dictation.speak();
            app.end(|| app.dictation.act(NativeAction::ToggleDictation));
            settle_until("both dictations are over", || {
                Arc::strong_count(&app.dictation.output) == at_rest
            });
            let pasted = Sent::Pasted("FRONT on se voit mardi".into());
            assert_eq!(app.dictation.output.sent()[0], pasted, "after {named:?}");

            let history = app.dictation.state.db.list_dictation_entries(10).unwrap();
            assert_eq!(history.len(), 2);
            assert!(!format!("{history:?}").contains(NAMED), "{history:?}");
        }
    });
}

/// SOU-438: only the app the program names has its dictations rewritten.
#[test]
fn the_window_says_that_the_text_of_a_named_app_is_being_rewritten() {
    alone(|| {
        let app = App::new(hearing_engine());
        let (never, always) = (AppBranchPolish::Never, AppBranchPolish::Always);
        let rewriter = Rewriter::serving(&app.dictation, false, never, always);
        let program = app.program_naming(NAMED);
        app.wait_for_the_start();
        app.dictation.speak();
        let turn = rewriter.turn.lock().unwrap();
        app.end(|| app.dictation.window.invoke_stop_requested());
        assert!(app.dictation.window.get_dictation_finalizing());
        drop(turn);
        assert_eq!(program.text(), "NAMED on se voit mardi");
    });
}

/// A file being transcribed (SOU-435) has the app to itself.
fn transcribe_a_file(dictation: &Dictation) {
    *dictation.state.machine.lock().unwrap() = AppStateMachine::TranscribingFile {
        profile: default_transcription_profile(),
    };
    dictation
        .window
        .global::<crate::FileTranscriptionUi>()
        .on_cancel_requested(|| panic!("the file was cancelled"));
}

fn assert_the_file_goes_on_alone(dictation: &Dictation) {
    let window = &dictation.window;
    let machine = dictation.state.current_machine_state().unwrap();
    assert!(machine.is_transcribing_file(), "{machine:?}");
    assert_eq!(window.get_recording_mode(), RecordingMode::Idle);
    assert_eq!(window.get_transcription_status_message(), "");
}

fn end_the_file(dictation: &Dictation) {
    *dictation.state.machine.lock().unwrap() = AppStateMachine::Ready {
        profile: default_transcription_profile(),
    };
}

#[test]
fn a_program_is_refused_during_a_file_and_the_user_hears_nothing_of_it() {
    alone(|| {
        let app = App::new(hearing_engine());
        transcribe_a_file(&app.dictation);

        let refusal = app.program("dictation.start").answer();
        assert_eq!(
            refusal["error"],
            json!({
                "code": -32006,
                "message": "Soufflé is transcribing an audio file.",
                "data": {"code": "busy"},
            })
        );
        for method in ["dictation.stop", "dictation.cancel"] {
            let answer = app.program(method).answer();
            assert_eq!(answer["result"], json!({"active": false}), "{method}");
        }
        assert_the_file_goes_on_alone(&app.dictation);
        assert!(app.dictation.capture.is_empty(), "the microphone opened");

        end_the_file(&app.dictation);
        app.dictation.act(NativeAction::ToggleDictation);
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
fn a_file_is_refused_during_a_programs_dictation_which_goes_on() {
    alone(|| {
        let app = App::new(hearing_engine());
        let program = app.dictating();
        let (events, ended) = crossbeam_channel::bounded(1);
        start_file_transcription(&app.dictation.state, "Interview.wav".into(), move |event| {
            events.send(event).unwrap();
        })
        .unwrap();
        assert_eq!(
            ended.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(FileTranscriptionEvent::Ended(Err(
                FileTranscriptionFailure::Busy
            )))
        );
        app.dictation.speak();
        app.end(|| app.dictation.window.invoke_stop_requested());
        assert_eq!(program.text(), ALL_WORDS);
    });
}

/// The file goes on after the wake, and the program is told of the sleep.
#[test]
fn a_sleep_during_a_file_interrupts_the_program_that_waits_and_not_the_file() {
    alone(|| {
        let app = App::new(hearing_engine());
        transcribe_a_file(&app.dictation);
        let (program, next_request) = asking(&app.dictation);
        let start = next_request();
        app.dictation.sleep();
        app.dictation.act(NativeAction::SystemWokeUp);
        app.dictation.act(NativeAction::DictationClient(start));
        assert_eq!(program.error(), "interrupted");
        assert_eq!(app.program("dictation.start").error(), "busy");
        assert_the_file_goes_on_alone(&app.dictation);
        assert!(app.dictation.capture.is_empty(), "the microphone opened");

        end_the_file(&app.dictation);
        let program = app.dictating();
        app.dictation.speak();
        app.end(|| app.dictation.window.invoke_stop_requested());
        assert_eq!(program.text(), ALL_WORDS);
    });
}
