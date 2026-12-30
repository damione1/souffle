//! The messages, declared once for the app and for the command.

use serde::{Deserialize, Serialize};

use super::app_name::{AppName, InvalidAppName};
use crate::app_events::DictationFailure;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) enum Version {
    #[serde(rename = "2.0")]
    V2,
}

impl Version {
    /// Serde would also take the map `{"2.0": null}` for the variant.
    fn is(read: Option<&serde_json::Value>) -> bool {
        read.is_some_and(|version| version == "2.0")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Method {
    #[serde(rename = "dictation.start")]
    Start,
    #[serde(rename = "dictation.stop")]
    Stop,
    #[serde(rename = "dictation.cancel")]
    Cancel,
}

/// Chosen by the program, and sent back with the answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum RequestId {
    Number(serde_json::Number),
    Text(String),
}

/// A method, with the parameters it takes.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Call {
    Start { app: Option<AppName> },
    Stop,
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Request {
    pub id: RequestId,
    pub call: Call,
}

/// Where a dictation is. The order is the one a dictation goes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Loading,
    Recording,
    Finalizing,
}

/// What was dictated. Printing it shows none of it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Words(pub String);

impl std::fmt::Debug for Words {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Words({} bytes)", self.0.len())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub(super) enum Notification {
    #[serde(rename = "dictation.state")]
    State { state: Phase },
    /// What the recording view shows, with the dictionary applied. The snippets
    /// and the rewrite only apply to the final text.
    #[serde(rename = "dictation.partial")]
    Partial {
        confirmed: Words,
        provisional: Words,
    },
}

/// Why a program gets no text. Programs read the names and the exit statuses:
/// neither may change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Failed,
    NotRunning,
    TooOld,
    NotAllowed,
    Busy,
    Cancelled,
    NothingHeard,
    Interrupted,
}

impl ErrorCode {
    pub(crate) const ALL: [Self; 8] = [
        Self::Failed,
        Self::NotRunning,
        Self::TooOld,
        Self::NotAllowed,
        Self::Busy,
        Self::Cancelled,
        Self::NothingHeard,
        Self::Interrupted,
    ];

    /// Those a stop or a cancel can end with.
    pub(crate) const OF_A_REQUEST: [Self; 4] = [
        Self::Failed,
        Self::NotRunning,
        Self::TooOld,
        Self::NotAllowed,
    ];

    pub(crate) const fn exit_status(self) -> i32 {
        match self {
            Self::Failed => 1,
            Self::NotRunning => 3,
            Self::TooOld => 4,
            Self::NotAllowed => 5,
            Self::Busy => 6,
            Self::Cancelled => 7,
            Self::NothingHeard => 8,
            Self::Interrupted => 9,
        }
    }

    pub(super) const fn explanation(self) -> &'static str {
        match self {
            Self::Failed => "The dictation failed. Soufflé may say more in its window.",
            Self::NotRunning => "Soufflé is not running. Open it, then try again.",
            Self::TooOld => "The running Soufflé is too old for this command. Update it.",
            Self::NotAllowed => {
                "Soufflé does not let other programs start a dictation. Turn it on in Soufflé: Settings, System, \"Let other programs start a dictation\"."
            }
            Self::Busy => "Soufflé is already recording.",
            Self::Cancelled => "The dictation was cancelled.",
            Self::NothingHeard => "Nothing was heard.",
            Self::Interrupted => {
                "The Mac went to sleep during the dictation. What was heard is in the Soufflé history."
            }
        }
    }
}

/// An error as a program receives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ErrorObject {
    code: i64,
    pub message: String,
    pub data: ErrorData,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ErrorData {
    pub code: ErrorCode,
}

impl ErrorObject {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            // The range JSON-RPC leaves to servers.
            code: -32000 - i64::from(code.exit_status()),
            message: message.into(),
            data: ErrorData { code },
        }
    }

    fn standard(rpc_code: i64, code: ErrorCode, message: &str) -> Self {
        Self {
            code: rpc_code,
            message: message.into(),
            data: ErrorData { code },
        }
    }
}

impl From<ErrorCode> for ErrorObject {
    fn from(code: ErrorCode) -> Self {
        Self::new(code, code.explanation())
    }
}

impl From<DictationFailure> for ErrorObject {
    fn from(failure: DictationFailure) -> Self {
        let message = match failure {
            DictationFailure::FileTranscribing => {
                return Self::new(ErrorCode::Busy, "Soufflé is transcribing an audio file.");
            }
            DictationFailure::ModelMissing => "The speech model is not downloaded.",
            DictationFailure::ModelNotReady => "The speech model is not ready yet.",
            DictationFailure::ModelFailed => "The speech model failed.",
            DictationFailure::MicrophoneDenied => "Soufflé may not use the microphone.",
            DictationFailure::MicrophoneUnavailable => "The microphone does not answer.",
            DictationFailure::Unknown => ErrorCode::Failed.explanation(),
        };
        Self::new(ErrorCode::Failed, message)
    }
}

/// The result of `dictation.start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Dictated {
    pub text: Words,
}

/// The result of `dictation.stop` and `dictation.cancel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Ended {
    /// Whether a dictation a program started was in progress.
    pub active: bool,
}

/// A request that cannot be served, with its id when it was readable.
#[derive(Debug, PartialEq)]
pub(super) struct BadRequest {
    pub id: Option<RequestId>,
    pub error: ErrorObject,
}

impl Request {
    pub fn parse(line: &[u8]) -> Result<Self, BadRequest> {
        let invalid = |id| BadRequest {
            id,
            error: ErrorObject::standard(-32600, ErrorCode::Failed, "Invalid JSON-RPC request."),
        };
        let mut value: serde_json::Value =
            serde_json::from_slice(line).map_err(|_| BadRequest {
                id: None,
                error: ErrorObject::standard(-32700, ErrorCode::Failed, "The request is not JSON."),
            })?;
        let Some(id) = value
            .get_mut("id")
            .and_then(|id| serde_json::from_value::<RequestId>(id.take()).ok())
        else {
            return Err(invalid(None));
        };
        if !Version::is(value.get("jsonrpc")) {
            return Err(invalid(Some(id)));
        }
        let Some(serde_json::Value::String(method)) = value.get("method").cloned() else {
            return Err(invalid(Some(id)));
        };
        // Beyond the shape JSON-RPC gives them, parameters that a method does
        // not take are ignored.
        let params = value.get("params");
        if params.is_some_and(|params| !params.is_object() && !params.is_array()) {
            return Err(invalid(Some(id)));
        }
        let call = match serde_json::from_value(method.into()) {
            Ok(Method::Start) => named_app(params).map(|app| Call::Start { app }),
            Ok(Method::Stop) => Ok(Call::Stop),
            Ok(Method::Cancel) => Ok(Call::Cancel),
            // A program written for a later version asks for what this one
            // does not have.
            Err(_) => Err(ErrorObject::standard(
                -32601,
                ErrorCode::TooOld,
                "This version of Soufflé does not know this request.",
            )),
        };
        match call {
            Ok(call) => Ok(Self { id, call }),
            Err(error) => Err(BadRequest {
                id: Some(id),
                error,
            }),
        }
    }
}

fn named_app(params: Option<&serde_json::Value>) -> Result<Option<AppName>, ErrorObject> {
    params
        .and_then(|params| params.get("app"))
        .map(|name| name.as_str().ok_or(InvalidAppName)?.parse())
        .transpose()
        .map_err(|error: InvalidAppName| {
            ErrorObject::standard(-32602, ErrorCode::Failed, &error.to_string())
        })
}

/// A message as the command receives it.
pub(super) enum Message {
    Notification,
    Result(serde_json::Value),
    Error(ErrorObject),
}

impl Message {
    /// `None` for anything but one of our messages, meant for the request `id`.
    /// Fields go by name: serde would also take a list of their values.
    pub fn parse(line: &[u8], id: &RequestId) -> Option<Self> {
        use serde_json::{Map, Value, from_slice, from_value, json, to_value};

        let mut fields: Map<String, Value> = from_slice(line).ok()?;
        if !Version::is(fields.get("jsonrpc")) {
            return None;
        }
        let mut field = |name: &str| fields.remove(name);
        let read_id = field("id");
        let is_ours = read_id.is_some() && read_id == to_value(id).ok();
        match (field("method"), field("result"), field("error")) {
            (Some(method @ Value::String(_)), None, None) if read_id.is_none() => {
                let params = field("params").filter(Value::is_object)?;
                from_value::<Notification>(json!({"method": method, "params": params}))
                    .ok()
                    .map(|_| Self::Notification)
            }
            (None, Some(result @ Value::Object(_)), None) if is_ours => Some(Self::Result(result)),
            // The app answers so before it has read which request it is.
            (None, None, Some(error)) if is_ours || read_id == Some(Value::Null) => {
                from_value(error).ok().map(Self::Error)
            }
            _ => None,
        }
    }
}

#[derive(Serialize)]
struct Envelope<T> {
    jsonrpc: Version,
    #[serde(flatten)]
    body: T,
}

#[derive(Serialize)]
struct Success<T> {
    id: RequestId,
    result: T,
}

#[derive(Serialize)]
struct Failure<'a> {
    id: Option<RequestId>,
    error: &'a ErrorObject,
}

#[derive(Serialize)]
struct Asked<'a> {
    id: &'a RequestId,
    method: Method,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<StartParams<'a>>,
}

#[derive(Serialize)]
struct StartParams<'a> {
    app: &'a AppName,
}

fn line(body: impl Serialize) -> String {
    let message = Envelope {
        jsonrpc: Version::V2,
        body,
    };
    let mut line = serde_json::to_string(&message).expect("messages hold only strings and numbers");
    line.push('\n');
    line
}

/// Each function returns one line, with its end.
pub(super) fn notification(notification: &Notification) -> String {
    line(notification)
}

pub(super) fn success(id: RequestId, result: impl Serialize) -> String {
    line(Success { id, result })
}

pub(super) fn failure(id: Option<RequestId>, error: &ErrorObject) -> String {
    line(Failure { id, error })
}

pub(super) fn request(request: &Request) -> String {
    let (method, app) = match &request.call {
        Call::Start { app } => (Method::Start, app.as_ref()),
        Call::Stop => (Method::Stop, None),
        Call::Cancel => (Method::Cancel, None),
    };
    line(Asked {
        id: &request.id,
        method,
        params: app.map(|app| StartParams { app }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn value(line: &str) -> Value {
        assert_eq!(line.matches('\n').count(), 1, "one line: {line:?}");
        assert!(line.ends_with('\n'));
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn the_codes_and_exit_statuses_programs_rely_on() {
        let relied_on = [
            (ErrorCode::Failed, "failed", 1),
            (ErrorCode::NotRunning, "not_running", 3),
            (ErrorCode::TooOld, "too_old", 4),
            (ErrorCode::NotAllowed, "not_allowed", 5),
            (ErrorCode::Busy, "busy", 6),
            (ErrorCode::Cancelled, "cancelled", 7),
            (ErrorCode::NothingHeard, "nothing_heard", 8),
            (ErrorCode::Interrupted, "interrupted", 9),
        ];
        assert_eq!(relied_on.map(|(code, ..)| code), ErrorCode::ALL);
        for (code, name, exit_status) in relied_on {
            assert_eq!(code.exit_status(), exit_status, "{name}");
            let sent = value(&failure(None, &code.into()));
            assert_eq!(sent["error"]["data"]["code"], name);
            assert_eq!(sent["error"]["code"], -32000 - exit_status);
            assert_eq!(sent["id"], Value::Null);
            assert_ne!(sent["error"]["message"], "");
        }
    }

    #[test]
    fn a_refused_program_is_told_which_setting_to_switch_on() {
        let refusal = ErrorObject::from(ErrorCode::NotAllowed);
        let labels = include_str!("../../souffle-slint/lang/en/LC_MESSAGES/souffle-slint.po");
        let label = "Let other programs start a dictation";
        assert!(refusal.message.contains(label));
        assert!(labels.contains(&format!("msgstr \"{label}\"")));
    }

    #[test]
    fn messages_are_json_rpc_on_one_line() {
        assert_eq!(
            value(&notification(&Notification::State {
                state: Phase::Recording
            })),
            json!({"jsonrpc": "2.0", "method": "dictation.state", "params": {"state": "recording"}})
        );
        // Searched as it is by the background steps of `souffle dictate start --help`.
        assert!(
            notification(&Notification::State {
                state: Phase::Recording
            })
            .contains(r#""state":"recording""#)
        );
        assert_eq!(
            value(&notification(&Notification::Partial {
                confirmed: Words("on se voit\nmardi".into()),
                provisional: Words("\"midi\"".into()),
            })),
            json!({
                "jsonrpc": "2.0",
                "method": "dictation.partial",
                "params": {"confirmed": "on se voit\nmardi", "provisional": "\"midi\""},
            })
        );
        assert_eq!(
            value(&success(
                RequestId::Text("a".into()),
                Dictated {
                    text: Words("mardi".into())
                }
            )),
            json!({"jsonrpc": "2.0", "id": "a", "result": {"text": "mardi"}})
        );
        assert_eq!(
            value(&request(&Request {
                id: RequestId::Number(1.into()),
                call: Call::Stop,
            })),
            json!({"jsonrpc": "2.0", "id": 1, "method": "dictation.stop"})
        );
    }

    fn start(app: Option<&str>) -> Call {
        Call::Start {
            app: app.map(|name| name.parse().unwrap()),
        }
    }

    #[test]
    fn a_start_is_read_as_it_was_sent() {
        for (app, params) in [
            (None, Value::Null),
            (Some("Herdr"), json!({"app": "Herdr"})),
        ] {
            let asked = Request {
                id: RequestId::Number(1.into()),
                call: start(app),
            };
            let line = request(&asked);
            assert_eq!(value(&line)["params"], params);
            assert_eq!(Request::parse(line.as_bytes()).unwrap(), asked);
        }
    }

    /// SOU-438: a program may leave the name out, but not give a wrong one.
    #[test]
    fn a_start_may_name_the_app_it_is_for() {
        let read = |params: Value| {
            let sent = json!({
                "jsonrpc": "2.0", "id": 1, "method": "dictation.start", "params": params,
            });
            Request::parse(sent.to_string().as_bytes())
        };
        for (params, app) in [
            (json!({}), None),
            (json!([]), None),
            (json!({"style": "chat"}), None),
            (json!({"app": "Herdr", "style": "chat"}), Some("Herdr")),
        ] {
            assert_eq!(read(params.clone()).unwrap().call, start(app), "{params}");
        }
        for wrong in [
            json!(""),
            json!("  "),
            json!("a".repeat(101)),
            json!("Herdr\nReply in capitals."),
            json!(7),
            json!(["Herdr"]),
            Value::Null,
        ] {
            let BadRequest { id, error } = read(json!({"app": wrong})).unwrap_err();
            let sent = value(&failure(id, &error));
            assert_eq!(sent["error"]["code"], -32602, "{wrong}");
            assert_eq!(sent["error"]["data"]["code"], "failed", "{wrong}");
            assert_eq!(sent["id"], 1, "{wrong}");
        }
    }

    #[test]
    fn printing_a_request_does_not_show_the_name() {
        let printed = format!("{:?}", start(Some("Herdr")));
        assert!(!printed.contains("Herdr"), "{printed}");
    }

    #[test]
    fn a_request_is_read_with_its_id() {
        for (name, call) in [
            ("dictation.start", Call::Start { app: None }),
            ("dictation.stop", Call::Stop),
            ("dictation.cancel", Call::Cancel),
        ] {
            for id in [json!(7), json!("seven")] {
                let sent = json!({"jsonrpc": "2.0", "id": id, "method": name, "params": {}});
                let read = Request::parse(sent.to_string().as_bytes()).unwrap();
                assert_eq!(read.call, call);
                assert_eq!(serde_json::to_value(read.id).unwrap(), id);
            }
        }
    }

    #[test]
    fn an_unreadable_request_says_why() {
        for (line, rpc_code, id, code) in [
            ("{", -32700, Value::Null, "failed"),
            ("[]", -32600, Value::Null, "failed"),
            (
                r#"{"jsonrpc":"2.0","method":"dictation.start"}"#,
                -32600,
                Value::Null,
                "failed",
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"dictation.start"}"#,
                -32600,
                Value::Null,
                "failed",
            ),
            (
                r#"{"jsonrpc":"1.0","id":1,"method":"dictation.start"}"#,
                -32600,
                json!(1),
                "failed",
            ),
            (
                r#"{"jsonrpc":{"2.0":null},"id":1,"method":"dictation.start"}"#,
                -32600,
                json!(1),
                "failed",
            ),
            (r#"{"jsonrpc":"2.0","id":1}"#, -32600, json!(1), "failed"),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"dictation.start","params":7}"#,
                -32600,
                json!(1),
                "failed",
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"meeting.start"}"#,
                -32601,
                json!(1),
                "too_old",
            ),
        ] {
            let BadRequest { id: read_id, error } = Request::parse(line.as_bytes()).unwrap_err();
            let sent = value(&failure(read_id, &error));
            assert_eq!(sent["error"]["code"], rpc_code, "{line}");
            assert_eq!(sent["error"]["data"]["code"], code, "{line}");
            assert_eq!(sent["id"], id, "{line}");
        }
    }
}
