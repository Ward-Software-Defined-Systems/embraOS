//! `/ws/chat` WebSocket handler — JSON↔gRPC bridge for the mobile chat
//! UI.
//!
//! Each connection opens its own tonic `Channel` to apid and a single
//! bidirectional `Converse` stream. Two tasks then pump in parallel:
//!
//! - **to_client:** each `apid::ConversationResponse`'s opaque `bytes
//!   payload` is decoded into a `brain::ConversationResponse`, translated
//!   to a [`ServerMsg`] (see `chat_bridge`), serialized as JSON, and
//!   shipped as a WS text frame.
//! - **from_client:** each WS text frame is deserialized into a
//!   [`ClientMsg`], converted to an `apid::ConversationRequest`, and
//!   pushed into the request stream that backs `Converse`.
//!
//! Binary frames are ignored (chat is text-only). Decode/encode errors
//! are reported back to the browser as a `ServerMsg::Error` and the
//! affected message is skipped — only stream-level failures terminate
//! the connection.
//!
//! The chat page is one more console under the arbiter (`arbiter.rs`), as
//! every terminal page is: a message and a command reach the brain from the
//! console that writes alone (`chat_bridge::chat_action`), an observer's are
//! answered with a line on its page, an attach passes from anyone, and a
//! takeover from anyone makes the page the writer. Its role reaches the page
//! as a frame of its own (`ServerMsg::Role`).
//!
//! `/ws/chat?read=1` is the reading seat (`chat_bridge::Seat::Reading`):
//! the swarm page's pane on an instance whose turns are the swarm's. It is
//! no console of the arbiter's and gets no role frame: it attaches, is
//! shown every turn, and whatever else it sends is answered with a line.

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use embra_common::proto::apid::ConversationRequest;
use embra_common::proto::apid::embra_api_client::EmbraApiClient;
use embra_common::proto::brain;
use futures_util::{SinkExt, StreamExt};
use prost::Message as ProstMessage;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::arbiter::{Arbiter, ClientId};
use crate::chat_bridge::{ChatAction, ClientMsg, Seat, ServerMsg, brain_to_server_msg, chat_action, role_msg};
use crate::login::Admission;
use crate::state::AppState;

/// What a chat socket's query says of it.
#[derive(Debug, Default, serde::Deserialize)]
pub struct ChatQuery {
    #[serde(default)]
    read: Option<String>,
}

impl ChatQuery {
    /// The query of a request's URI; one that does not read asks nothing.
    pub fn of(uri: &axum::http::Uri) -> Self {
        axum::extract::Query::<ChatQuery>::try_from_uri(uri).map(|query| query.0).unwrap_or_default()
    }

    /// `read=1`: the socket takes the reading seat.
    pub fn reads(&self) -> bool {
        self.read.as_deref() == Some("1")
    }
}

/// A chat socket's seat, taken: a console's place under the arbiter with
/// the role frames that come with it, or the reading seat, which is none
/// of the arbiter's and is told of no role.
pub struct Seated {
    pub id: Option<ClientId>,
    roles: mpsc::UnboundedReceiver<String>,
    /// Keeps a reading seat's role channel open and silent.
    _silent: Option<mpsc::UnboundedSender<String>>,
}

#[cfg(test)]
impl Seated {
    pub fn seat(&self, arbiter: &Arbiter) -> Seat {
        seat_of(arbiter, self.id)
    }
}

fn seat_of(arbiter: &Arbiter, id: Option<ClientId>) -> Seat {
    match id {
        Some(id) => Seat::Console { writer: arbiter.is_writer(id) },
        None => Seat::Reading,
    }
}

pub fn take_seat(arbiter: &Arbiter, reading: bool) -> Seated {
    if reading {
        let (silent, roles) = mpsc::unbounded_channel();
        return Seated { id: None, roles, _silent: Some(silent) };
    }
    let (id, roles) = arbiter.connect();
    Seated { id: Some(id), roles, _silent: None }
}

pub async fn ws_chat(ws: WebSocketUpgrade, State(st): State<AppState>, Extension(admission): Extension<Admission>, uri: axum::http::Uri) -> Response {
    let reading = ChatQuery::of(&uri).reads();
    crate::ws::bounded(ws).on_upgrade(move |socket| handle_chat_socket(socket, st, admission, reading))
}

async fn handle_chat_socket(socket: WebSocket, st: AppState, admission: Admission, reading: bool) {
    let (mut sender, mut receiver) = socket.split();
    let (mut ended, mut over) = (admission.clone(), admission.clone());

    // The channel to the gateway connects at its first call, which is the
    // very next: `converse`. One that cannot be made is said as a single
    // error frame.
    let channel = match st.gateway.channel(None) {
        Ok(channel) => channel,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    json_err(&format!("no channel to the gateway: {e}")).into(),
                ))
                .await;
            return;
        }
    };
    // Every hop that receives brain payloads takes the shared limit
    // (`media.rs` does the same): a `ToolExecution` carries a result of up
    // to 2 MiB and an uncapped input, and tonic's default is 4 MiB.
    let mut client = EmbraApiClient::new(channel)
        .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES);

    // Bridge the WS receiver into the request stream via an mpsc — same
    // pattern as embra-console's `grpc_client::open_conversation`.
    let (req_tx, req_rx) = mpsc::channel::<ConversationRequest>(32);
    let req_stream = ReceiverStream::new(req_rx);

    let mut resp_stream = match client.converse(req_stream).await {
        Ok(r) => r.into_inner(),
        Err(e) => {
            tracing::warn!("chat converse open failed: {e}");
            let _ = sender
                .send(Message::Text(
                    json_err(&format!("converse open failed: {e}")).into(),
                ))
                .await;
            return;
        }
    };
    // One more console under the arbiter: the first is the writer, the rest
    // observe. A reading seat is none of them. The receipt lines (Embra
    // #21): the chat attached with its id and role, each message by its
    // kind and size, a refusal, a takeover, the chat detached — never the
    // text.
    let Seated { id, mut roles, _silent } = take_seat(&st.arbiter, reading);
    tracing::info!(client = ?id, seat = ?seat_of(&st.arbiter, id), "chat attached");
    // The lines the browser's side asks to show (an observer's refusal).
    let (notice_tx, mut notices) = mpsc::channel::<String>(8);

    // gRPC → WS, until the console login ends the session.
    let mut to_client = tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                next = resp_stream.message() => next,
                Some(frame) = roles.recv() => {
                    // The page's role among the consoles, as a frame of its own.
                    let Some(json) = role_msg(&frame).and_then(|msg| serde_json::to_string(&msg).ok()) else {
                        continue;
                    };
                    if sender.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                Some(line) = notices.recv() => {
                    if sender.send(Message::Text(line.into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                () = ended.ended() => {
                    let _ = sender.send(crate::login::lock_close()).await;
                    return "the console login ended the session";
                }
            };
            match next {
                Ok(Some(apid_resp)) => {
                    let frame = match translate_apid_payload(&apid_resp.payload) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => continue,
                        Err(error_frame) => {
                            let _ = sender.send(Message::Text(error_frame.into())).await;
                            continue;
                        }
                    };
                    if sender.send(Message::Text(frame.into())).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break, // stream ended cleanly
                Err(e) => {
                    let _ = sender
                        .send(Message::Text(
                            json_err(&format!("stream error: {e}")).into(),
                        ))
                        .await;
                    break;
                }
            }
        }
        "the gateway's side ended"
    });

    // WS → gRPC, by the one-writer rule. Drops `req_tx` on exit, which
    // closes the request stream and lets the brain see EOF on its side.
    let arbiter = st.arbiter.clone();
    let mut from_client = tokio::spawn(async move {
        while let Some(Ok(msg)) = receiver.next().await {
            if admission.is_over() {
                continue;
            }
            match msg {
                Message::Text(t) => {
                    let Ok(client_msg) = serde_json::from_str::<ClientMsg>(&t) else {
                        // Malformed JSON from the browser: the frame is
                        // dropped, and the drop is on record.
                        tracing::warn!(bytes = t.len(), "chat frame dropped: not a client message");
                        continue;
                    };
                    let seat = seat_of(&arbiter, id);
                    tracing::info!(client = ?id, seat = ?seat, kind = %client_msg.kind(), bytes = t.len(), "chat message received");
                    match chat_action(&client_msg, seat) {
                        ChatAction::Forward => {
                            if client_msg.is_input() {
                                admission.touch();
                            }
                            let Some(req) = client_msg.for_seat(seat).into_proto() else { continue };
                            if req_tx.send(req).await.is_err() {
                                break; // request stream closed
                            }
                        }
                        ChatAction::Takeover => {
                            // Only a console is answered with a takeover.
                            let Some(id) = id else { continue };
                            admission.touch();
                            tracing::info!(client = id, "chat takeover");
                            arbiter.takeover(id);
                        }
                        ChatAction::Refuse(why) => {
                            tracing::info!(client = ?id, seat = ?seat, kind = %client_msg.kind(), "chat message refused");
                            let line = ServerMsg::System { content: why.to_string(), kind: "warning".to_string() };
                            if let Ok(json) = serde_json::to_string(&line) {
                                let _ = notice_tx.try_send(json);
                            }
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {} // binary frames ignored on the chat channel
            }
        }
    });

    // Either direction terminating tears down the other — symmetric
    // shutdown.
    let side = tokio::select! {
        ended = &mut to_client => {
            from_client.abort();
            ended.unwrap_or("the gateway's task failed")
        }
        _ = &mut from_client => {
            to_client.abort();
            "the browser's side ended"
        }
        // As in `ws.rs`: a browser that takes nothing holds the task that
        // writes in its write, and nothing more is read from it.
        () = over.ended() => {
            from_client.abort();
            if tokio::time::timeout(crate::login::CLOSE_WITHIN, &mut to_client).await.is_err() {
                to_client.abort();
            }
            "the console login ended the session"
        }
    };
    if let Some(id) = id {
        st.arbiter.disconnect(id);
    }
    tracing::info!(client = ?id, reason = side, "chat detached");
}

/// One apid frame as the browser's text frame: the opaque payload decoded
/// as the brain's response, translated (`brain_to_server_msg`) and
/// serialized. `Ok(None)` is a response with no variant, nothing to send;
/// `Err` is the error frame to send in its place.
fn translate_apid_payload(payload: &[u8]) -> Result<Option<String>, String> {
    let brain_resp = brain::ConversationResponse::decode(payload)
        .map_err(|e| json_err(&format!("decode brain response: {e}")))?;
    let Some(srv_msg) = brain_to_server_msg(brain_resp) else {
        return Ok(None);
    };
    serde_json::to_string(&srv_msg)
        .map(Some)
        .map_err(|e| json_err(&format!("encode server msg: {e}")))
}

/// Serialize a `ServerMsg::Error` so we can ship a structured failure
/// to the browser before closing. Falls back to a hand-built JSON
/// string on the (extremely unlikely) chance the serializer itself
/// fails.
fn json_err(message: &str) -> String {
    serde_json::to_string(&ServerMsg::Error {
        message: message.to_string(),
    })
    .unwrap_or_else(|_| r#"{"t":"error","message":"json_err fallback"}"#.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// A failure of this bridge reaches the browser as the error frame the
    /// UI shows, with the message as given (#54).
    #[test]
    fn a_bridge_error_is_the_error_frame() {
        let v: Value = serde_json::from_str(&json_err("converse open failed: x")).unwrap();
        assert_eq!(v, json!({"t": "error", "message": "converse open failed: x"}));
    }

    /// What apid hands over goes to the browser as the frame the brain
    /// meant; bytes that are not a brain response become the error frame,
    /// never a dropped connection; a response with no variant sends
    /// nothing (#54).
    #[test]
    fn an_apid_payload_becomes_the_frame_the_brain_meant_or_an_error_frame() {
        let token = brain::ConversationResponse {
            response_type: Some(brain::conversation_response::ResponseType::Token(brain::StreamToken {
                text: "hel".into(),
            })),
        };
        let frame = translate_apid_payload(&token.encode_to_vec()).unwrap().expect("a frame");
        assert_eq!(serde_json::from_str::<Value>(&frame).unwrap(), json!({"t": "token", "text": "hel"}));

        let empty = brain::ConversationResponse { response_type: None };
        assert_eq!(translate_apid_payload(&empty.encode_to_vec()).unwrap(), None);

        let error_frame = translate_apid_payload(&[0xff, 0xff, 0xff, 0xff, 0xff]).unwrap_err();
        let v: Value = serde_json::from_str(&error_frame).unwrap();
        assert_eq!(v["t"], "error");
        assert!(v["message"].as_str().unwrap().starts_with("decode brain response: "), "{v}");
    }
}
