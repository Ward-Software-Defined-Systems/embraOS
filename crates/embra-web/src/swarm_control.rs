//! `POST /api/swarm`: what the operator asks of the swarm from the swarm
//! page (embraOS-Epoch-Swarm, experimental).
//!
//! The body is `/swarm` in fields, the brain's `SwarmCommandRequest` one
//! to one, and it goes to the brain through apid as everything of the
//! console's does. embra-web looks at its shape and its size and at
//! nothing else: which form may be asked when, by whom, and with what
//! second word is the brain's rule, written once there, and the brain's
//! sentence is the answer the page shows.
//!
//! The gate is the routes': the token, the page's own origin (a page of
//! the console's door is refused), the console session, which a POST
//! counts as input for, and a body of at most [`SWARM_BODY_LIMIT`]. No
//! writer's role is asked: the arbiter says who types in one
//! conversation, and this is no conversation. One request is carried out
//! at a time.
//!
//! Answers: 200 `{ok: true, message, started}`; 409 with the brain's
//! sentence when it refused; 429 while another request is carried out;
//! 503 with a sentence when the brain could not be asked. The log names
//! the form and never its text.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use embra_common::proto::apid;
use embra_common::proto::apid::embra_api_client::EmbraApiClient;
use embra_common::proto::brain;
use prost::Message as _;
use serde::Deserialize;
use serde_json::json;
use tonic::transport::Channel;

use crate::state::AppState;

/// The most a request's body may be: a goal is 2,000 characters at most,
/// and a form names sixteen machines at most.
pub const SWARM_BODY_LIMIT: usize = 16 << 10;
/// How long the brain is waited for. A form that starts long work (a
/// soul's judgment, the turn that drafts a frame) answers at once and
/// reports through the feed.
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

pub const BUSY: &str = "Another request of the swarm page's is being carried out. Ask again in a moment.";

/// One form of `/swarm`, in fields: `embra.brain.SwarmCommandRequest`,
/// field for field. A field that is left out is empty; one the brain's
/// request does not have is refused.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Ask {
    pub verb: String,
    pub names: Vec<String>,
    pub name: String,
    pub text: String,
    pub number: u32,
    pub confirmed: bool,
}

impl Ask {
    fn into_proto(self) -> brain::SwarmCommandRequest {
        brain::SwarmCommandRequest { verb: self.verb, names: self.names, name: self.name, text: self.text, number: self.number, confirmed: self.confirmed }
    }

    /// The form's word as the log names it: letters only, and few.
    fn form(&self) -> String {
        let word: String = self.verb.trim().chars().filter(char::is_ascii_lowercase).take(16).collect();
        if word.is_empty() { "show".to_string() } else { word }
    }
}

fn answer(status: StatusCode, ok: bool, message: &str, started: bool) -> Response {
    (status, Json(json!({ "ok": ok, "message": message, "started": started }))).into_response()
}

/// What the page is answered, of what the brain said or of why it could
/// not be asked: the brain's sentence either way it answered, a success
/// only when it carried the form out.
fn answer_of(asked: &Result<brain::SwarmCommandResponse, String>) -> Response {
    match asked {
        Ok(reply) if reply.refused => answer(StatusCode::CONFLICT, false, &reply.text, false),
        Ok(reply) => answer(StatusCode::OK, true, &reply.text, reply.started),
        Err(why) => answer(StatusCode::SERVICE_UNAVAILABLE, false, why, false),
    }
}

pub async fn api_swarm(State(st): State<AppState>, Json(ask): Json<Ask>) -> Response {
    let form = ask.form();
    // One at a time: two forms of one moment would each be planned on
    // what the other is about to change.
    let Ok(_one) = st.swarm_control.try_lock() else {
        tracing::info!(form = %form, "swarm request refused: another is being carried out");
        return answer(StatusCode::TOO_MANY_REQUESTS, false, BUSY, false);
    };
    let asked = ask_brain(&st.apid_addr, ask.into_proto(), CONTROL_TIMEOUT).await;
    match &asked {
        Ok(reply) => tracing::info!(form = %form, refused = reply.refused, started = reply.started, "swarm request answered"),
        Err(why) => tracing::warn!(form = %form, error = %why, "swarm request not answered"),
    }
    answer_of(&asked)
}

/// The request to the brain, through apid. `Err` is the sentence the page
/// shows when the brain could not be asked.
async fn ask_brain(apid_addr: &str, request: brain::SwarmCommandRequest, within: Duration) -> Result<brain::SwarmCommandResponse, String> {
    let endpoint = Channel::from_shared(apid_addr.to_string()).map_err(|e| format!("The web console's gateway address does not read ({e}). Nothing was asked."))?;
    let mut client = EmbraApiClient::new(endpoint.connect_lazy());
    let call = client.swarm_command(apid::SwarmCommandRequest { payload: request.encode_to_vec() });
    let response = match tokio::time::timeout(within, call).await {
        Err(_) => return Err(format!("The intelligence did not answer within {} seconds. What was asked may still be carried out: the page shows where the swarm stands.", within.as_secs())),
        Ok(Err(status)) => return Err(format!("The intelligence could not be asked ({}). Nothing was changed from here.", status.message())),
        Ok(Ok(response)) => response.into_inner(),
    };
    brain::SwarmCommandResponse::decode(response.payload.as_slice()).map_err(|e| format!("The intelligence's answer does not read ({e})."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request, header};
    use tower::ServiceExt;

    const T: &str = "0123456789abcdef0123456789abcdef";

    async fn post(st: &AppState, body: impl Into<Body>, content_type: Option<&str>) -> (StatusCode, serde_json::Value, String) {
        let mut req = Request::builder().method(Method::POST).uri("/api/swarm").header(header::COOKIE, format!("embra_token={T}"));
        if let Some(content_type) = content_type {
            req = req.header(header::CONTENT_TYPE, content_type);
        }
        let mut req = req.body(body.into()).unwrap();
        req.extensions_mut().insert(axum::extract::ConnectInfo(crate::server::Peer("127.0.0.1:40000".parse().unwrap())));
        let resp = tokio::time::timeout(Duration::from_secs(60), crate::server::swarm_router(st.clone()).oneshot(req)).await.expect("an answer within the deadline").unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null), text)
    }

    /// The body is the brain's request, field for field: a field the
    /// brain's request gains is a field this struct literal lacks, and
    /// the build says so.
    #[test]
    fn the_request_is_the_brains_field_for_field() {
        let ask: Ask = serde_json::from_str(r#"{"verb":"form","names":["aspen","10.0.2.15:3447"],"name":"atlas","text":"Map the three archives.","number":12,"confirmed":true}"#).unwrap();
        assert_eq!(
            ask.into_proto(),
            brain::SwarmCommandRequest { verb: "form".into(), names: vec!["aspen".into(), "10.0.2.15:3447".into()], name: "atlas".into(), text: "Map the three archives.".into(), number: 12, confirmed: true }
        );
        // A field that is left out is empty: the bare request shows where the swarm stands.
        assert_eq!(serde_json::from_str::<Ask>("{}").unwrap(), Ask::default());
        assert_eq!(serde_json::from_str::<Ask>(r#"{"verb":"pause"}"#).unwrap().into_proto(), brain::SwarmCommandRequest { verb: "pause".into(), ..Default::default() });
        // One the request does not have is refused, and so is a field of another type.
        assert!(serde_json::from_str::<Ask>(r#"{"verb":"pause","session":"x"}"#).is_err());
        assert!(serde_json::from_str::<Ask>(r#"{"verb":"bound","number":"12"}"#).is_err());
        assert!(serde_json::from_str::<Ask>(r#"{"verb":"bound","number":-1}"#).is_err());
    }

    /// The log names the form by its word, made of letters, and never
    /// anything else a request carries.
    #[test]
    fn the_log_names_the_form_and_never_its_text() {
        let form = |verb: &str| Ask { verb: verb.into(), text: "a goal nobody logs".into(), ..Ask::default() }.form();
        assert_eq!(form("pause"), "pause");
        assert_eq!(form("  void "), "void");
        assert_eq!(form(""), "show");
        assert_eq!(form("judge sk-live-0001\n[embra-web] forged line"), "judgeskliveembra");
        assert_eq!(form("ACCEPT"), "show", "the brain's forms are lower case; another word is none");
    }

    /// The brain's sentence is the answer: a success when the form was
    /// carried out, with whether a turn was started for it; a refusal as
    /// a refusal, with the sentence that says why; and what could not be
    /// asked as that. Nothing the brain refused reads as done.
    #[tokio::test]
    async fn the_brains_sentence_is_the_answer_and_a_refusal_is_no_success() {
        async fn read(response: Response) -> (StatusCode, serde_json::Value) {
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        let said = |text: &str, refused: bool, started: bool| Ok(brain::SwarmCommandResponse { text: text.into(), refused, started });
        assert_eq!(read(answer_of(&said("The epoch's work is paused.", false, false))).await, (StatusCode::OK, json!({"ok": true, "message": "The epoch's work is paused.", "started": false})));
        assert_eq!(
            read(answer_of(&said("The intelligence drafts the epoch's frame.", false, true))).await,
            (StatusCode::OK, json!({"ok": true, "message": "The intelligence drafts the epoch's frame.", "started": true}))
        );
        let refusal = "This instance's soul refused the charter: the charter is not joined.";
        assert_eq!(read(answer_of(&said(refusal, true, false))).await, (StatusCode::CONFLICT, json!({"ok": false, "message": refusal, "started": false})));
        assert_eq!(read(answer_of(&said(refusal, true, true))).await.1["started"], false, "a form that was refused started nothing");
        let away = "The intelligence could not be asked (tcp connect error). Nothing was changed from here.";
        assert_eq!(read(answer_of(&Err(away.to_string()))).await, (StatusCode::SERVICE_UNAVAILABLE, json!({"ok": false, "message": away, "started": false})));
    }

    /// With no gateway behind the door the page is told so, as a failure
    /// and in a sentence: never a success, and never silence.
    #[tokio::test]
    async fn a_control_with_no_apid_behind_the_door_is_answered_as_a_failure() {
        let (st, _input) = AppState::stub();
        let (status, answer, text) = post(&st, r#"{"verb":"pause"}"#, Some("application/json")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        assert_eq!((answer["ok"].as_bool(), answer["started"].as_bool()), (Some(false), Some(false)));
        let message = answer["message"].as_str().unwrap();
        assert!(message.starts_with("The intelligence could not be asked (") && message.ends_with("Nothing was changed from here."), "{message}");
    }

    /// What is refused before the brain is asked anything: a body past
    /// its size, one that is not the request's fields in JSON, one
    /// without the JSON content type, and a second request while one is
    /// carried out.
    #[tokio::test]
    async fn a_control_past_its_size_is_refused_before_the_rpc() {
        let (st, _input) = AppState::stub();
        let large = format!(r#"{{"verb":"form","name":"atlas","text":"{}"}}"#, "g".repeat(SWARM_BODY_LIMIT));
        let (status, _, text) = post(&st, large, Some("application/json")).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
        // A goal of the most characters a goal has, in the widest of them, fits.
        let goal = format!(r#"{{"verb":"form","name":"atlas","text":"{}"}}"#, "語".repeat(2_000));
        assert!(goal.len() < SWARM_BODY_LIMIT);
        let (status, _, _) = post(&st, goal, Some("application/json")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "it reached the door to the gateway");

        for (body, content_type, expected) in [
            (r#"{"verb":"pause","extra":1}"#, Some("application/json"), StatusCode::UNPROCESSABLE_ENTITY),
            (r#""pause""#, Some("application/json"), StatusCode::UNPROCESSABLE_ENTITY),
            ("null", Some("application/json"), StatusCode::UNPROCESSABLE_ENTITY),
            (r#"{"verb":"#, Some("application/json"), StatusCode::BAD_REQUEST),
            (r#"{"verb":"pause"}"#, Some("text/plain"), StatusCode::UNSUPPORTED_MEDIA_TYPE),
            (r#"{"verb":"pause"}"#, None, StatusCode::UNSUPPORTED_MEDIA_TYPE),
        ] {
            let (status, _, text) = post(&st, body, content_type).await;
            assert_eq!(status, expected, "{body} as {content_type:?}: {text}");
        }

        // One at a time.
        let held = st.swarm_control.clone().try_lock_owned().unwrap();
        let (status, answer, _) = post(&st, r#"{"verb":"pause"}"#, Some("application/json")).await;
        assert_eq!((status, answer["message"].as_str(), answer["ok"].as_bool()), (StatusCode::TOO_MANY_REQUESTS, Some(BUSY), Some(false)));
        drop(held);
        let (status, _, _) = post(&st, r#"{"verb":"pause"}"#, Some("application/json")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
}
