//! gRPC client for talking to embra-brain via embra-apid.

use embra_common::proto::apid::embra_api_client::EmbraApiClient;
use embra_common::proto::apid::*;
use embra_common::proto::brain;

use prost::Message;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use tracing::{info, error};

pub struct BrainClient {
    client: EmbraApiClient<Channel>,
    /// How the conversation stream ended, once it has; `main` reads it for
    /// the exit code.
    stream_end: Arc<Mutex<Option<StreamEnd>>>,
}

/// How the conversation stream ended (Embra #21: a stream the gateway
/// ended left the console exiting 0, and its own `error!` line had no
/// subscriber, so the cause was nowhere). `main` exits with a code per
/// variant and says the sentence; embra-web names the code in its exit line.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEnd {
    /// The gateway closed the stream (`Ok(None)`): apid or the brain
    /// restarted, or the connection was reset.
    Closed,
    /// The stream failed with a status.
    Failed(String),
}

fn record_end(end: &Mutex<Option<StreamEnd>>, how: StreamEnd) {
    *end.lock().unwrap_or_else(|p| p.into_inner()) = Some(how);
}

/// Events that the TUI consumes (replaces Phase 0's StreamEvent + proactive notifications)
#[derive(Debug)]
pub enum ConsoleEvent {
    Token(String),
    ResponseDone(String),
    SystemMessage { content: String, msg_type: String },
    ToolExecution {
        /// The brain's per-boot call number; 0 from a brain without one.
        /// The marker row prints it and the web console opens the call
        /// from it.
        seq: u64,
        name: String,
        input_json: String,
        result: String,
        is_error: bool,
    },
    ThinkingState { is_thinking: bool, name: String, current_tool: Option<String> },
    ModeTransition { to_mode: i32, message: String },
    SetupPrompt { field_type: String, prompt: String, options: Vec<String>, default_value: String },
    /// The last prompt's question is over, unanswered (a command ended it).
    SetupEnded,
    /// Live reasoning/CoT shard from the brain. Routed exclusively to
    /// the expression panel surface; never appended to the response
    /// buffer or persisted. Cleared on user submit, ResponseDone,
    /// SystemMessage::Error, and ModeTransition.
    ReasoningDelta(String),
    /// An image became visible: operator-attached (`/attach`), produced
    /// or viewed by a tool, or replayed from history on attach
    /// (`replay == true`). The frame carries only the reference — bytes
    /// come from `BrainClient::get_media` when the pane renders.
    Media(brain::MediaRef),
    /// A workspace file that is not an image became visible: a text file
    /// the operator attached, a file offered for download, or a replay of
    /// either on attach (`replay == true`). The frame carries only the
    /// reference.
    File(brain::FileRef),
}

impl BrainClient {
    /// The gateway at `addr`, reached now over TLS under its own name,
    /// with the client certificate `config` carries (the console's own).
    pub async fn connect(addr: std::net::SocketAddr, config: std::sync::Arc<embra_common::tls::ClientTls>) -> anyhow::Result<Self> {
        let channel = embra_common::tls::channel_now(config, addr, "embra-apid").await?;
        info!("Connected to embra-apid at {}", addr);
        Ok(Self {
            // GetMedia responses carry stored image bytes (≤ 12 MiB);
            // tonic's 4 MiB default would reject them at this hop.
            client: EmbraApiClient::new(channel)
                .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES),
            stream_end: Arc::new(Mutex::new(None)),
        })
    }

    /// The slot the conversation's end is recorded in, for a reader that
    /// outlives the client (`terminal::run` hands the client to the loop).
    pub fn stream_end_handle(&self) -> Arc<Mutex<Option<StreamEnd>>> {
        self.stream_end.clone()
    }

    /// A detached handle for background fetches (tonic clients are
    /// cheap clones over the shared channel), so the main loop never
    /// holds `&mut self` across a download + decode.
    pub fn media_client(&self) -> EmbraApiClient<Channel> {
        self.client.clone()
    }

    /// Open a bidirectional conversation stream.
    /// Returns (sender for user input, receiver for brain events).
    pub async fn open_conversation(
        &mut self,
        session_name: &str,
    ) -> anyhow::Result<(
        mpsc::Sender<ConversationRequest>,
        mpsc::Receiver<ConsoleEvent>,
    )> {
        let (in_tx, in_rx) = mpsc::channel::<ConversationRequest>(32);
        let (out_tx, out_rx) = mpsc::channel::<ConsoleEvent>(100);

        // Send session attach as first message
        let _ = in_tx.send(attach(session_name)).await;

        // Open the bidirectional stream
        let in_stream = ReceiverStream::new(in_rx);
        let response = self.client.converse(in_stream).await?;
        let mut resp_stream = response.into_inner();
        let end = self.stream_end.clone();

        // Spawn task to read responses and convert to ConsoleEvents
        tokio::spawn(async move {
            loop {
                match resp_stream.message().await {
                    Ok(Some(resp)) => {
                        // Deserialize the pass-through payload into brain::ConversationResponse
                        if let Ok(brain_resp) =
                            brain::ConversationResponse::decode(resp.payload.as_slice())
                            && let Some(rt) = brain_resp.response_type
                        {
                            let event = match rt {
                                brain::conversation_response::ResponseType::Token(t) => {
                                    ConsoleEvent::Token(t.text)
                                }
                                brain::conversation_response::ResponseType::Done(d) => {
                                    ConsoleEvent::ResponseDone(d.full_response)
                                }
                                brain::conversation_response::ResponseType::System(s) => {
                                    ConsoleEvent::SystemMessage {
                                        content: s.content,
                                        msg_type: format!("{}", s.msg_type),
                                    }
                                }
                                brain::conversation_response::ResponseType::Tool(t) => {
                                    ConsoleEvent::ToolExecution {
                                        seq: t.seq,
                                        name: t.tool_name,
                                        input_json: t.input_json,
                                        result: t.result,
                                        is_error: t.is_error,
                                    }
                                }
                                brain::conversation_response::ResponseType::Thinking(t) => {
                                    ConsoleEvent::ThinkingState {
                                        is_thinking: t.is_thinking,
                                        name: t.name,
                                        current_tool: if t.current_tool.is_empty() {
                                            None
                                        } else {
                                            Some(t.current_tool)
                                        },
                                    }
                                }
                                brain::conversation_response::ResponseType::ModeChange(m) => {
                                    ConsoleEvent::ModeTransition {
                                        to_mode: m.to_mode,
                                        message: m.message,
                                    }
                                }
                                brain::conversation_response::ResponseType::Setup(s) => {
                                    ConsoleEvent::SetupPrompt {
                                        field_type: match s.field_type {
                                            1 => "text".to_string(),
                                            2 => "selector".to_string(),
                                            3 => "confirm".to_string(),
                                            // A key or a bearer: shown masked (#20).
                                            4 => "secret".to_string(),
                                            _ => "text".to_string(),
                                        },
                                        prompt: s.prompt,
                                        options: s.options,
                                        default_value: s.default_value,
                                    }
                                }
                                brain::conversation_response::ResponseType::SetupEnded(_) => ConsoleEvent::SetupEnded,
                                brain::conversation_response::ResponseType::ReasoningDelta(r) => {
                                    ConsoleEvent::ReasoningDelta(r.text)
                                }
                                brain::conversation_response::ResponseType::Media(m) => {
                                    ConsoleEvent::Media(m)
                                }
                                brain::conversation_response::ResponseType::File(f) => {
                                    ConsoleEvent::File(f)
                                }
                            };
                            if out_tx.send(event).await.is_err() {
                                break; // Console closed
                            }
                        }
                    }
                    Ok(None) => {
                        // The gateway ended the stream; the loop sees the
                        // closed channel and quits, `main` exits with it.
                        record_end(&end, StreamEnd::Closed);
                        break;
                    }
                    Err(e) => {
                        error!("Stream error: {}", e);
                        record_end(&end, StreamEnd::Failed(e.to_string()));
                        break;
                    }
                }
            }
        });

        Ok((in_tx, out_rx))
    }

    /// Fetch the current expression panel state.
    /// Returns (content, version) — updated_at is intentionally dropped
    /// because the console only uses version for cache-change detection.
    pub async fn get_expression(&mut self) -> anyhow::Result<(String, u64)> {
        let resp = self.client.get_expression(GetExpressionRequest {}).await?;
        let inner = resp.into_inner();
        Ok((inner.content, inner.version))
    }

    /// Out-of-band operator interrupt for a stuck in-flight turn. Unary on
    /// the same multiplexed channel as the Converse stream (the
    /// get_expression precedent) — it reaches the brain even while the
    /// stream is parked inside a turn. Returns whether a turn was actually
    /// in flight.
    pub async fn stop_turn(&mut self) -> anyhow::Result<bool> {
        let resp = self.client.stop_turn(StopTurnRequest {}).await?;
        let payload = resp.into_inner().payload;
        let inner = embra_common::proto::brain::StopTurnResponse::decode(&payload[..])?;
        Ok(inner.was_in_turn)
    }
}

/// Unary `GetMedia` through apid, decoded from the opaque payload.
pub async fn fetch_media(
    mut client: EmbraApiClient<Channel>,
    id: &str,
) -> anyhow::Result<(brain::MediaRef, Vec<u8>)> {
    let resp = client
        .get_media(GetMediaRequest { id: id.to_string() })
        .await?
        .into_inner();
    let decoded = brain::GetMediaResponse::decode(resp.payload.as_slice())?;
    let meta = decoded
        .media
        .ok_or_else(|| anyhow::anyhow!("GetMedia response without meta"))?;
    Ok((meta, decoded.data))
}

/// The attach the console opens its conversation with. It asks to be shown
/// every turn as it runs, whichever console started it (the phone's page, a
/// browser's chat view): it shows the one conversation the brain has, never
/// only its own part of it.
fn attach(session_name: &str) -> ConversationRequest {
    ConversationRequest {
        request_type: Some(conversation_request::RequestType::SessionAttach(SessionAttach {
            session_name: session_name.to_string(),
            mirror: true,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn another console runs is drawn here as it runs: the brain
    /// sends it to a console that asked at its attach, and to no other.
    #[test]
    fn the_console_asks_to_be_shown_every_turn() {
        let Some(conversation_request::RequestType::SessionAttach(sent)) = attach("main").request_type else {
            panic!("the conversation opens with an attach");
        };
        assert_eq!((sent.session_name.as_str(), sent.mirror), ("main", true));
    }
}
