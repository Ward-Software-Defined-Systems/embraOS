//! JSON ↔ proto translation for `/ws/chat` — the mobile chat UI's
//! conversation channel.
//!
//! The browser sends JSON [`ClientMsg`]s; the WS handler converts them to
//! [`apid::ConversationRequest`]s and forwards them through the
//! `Converse` gRPC stream to embra-apid. apid returns
//! [`apid::ConversationResponse`]s whose `payload` field is an opaque
//! serialized [`brain::ConversationResponse`] (pass-through); the handler
//! decodes that and re-encodes the variants as [`ServerMsg`] JSON for the
//! browser.
//!
//! Slash command parsing is *server-side* — the brain owns the slash
//! dispatcher. The client just sends [`ClientMsg::Slash`] (or types it
//! into a chat bubble as `/cmd args`); there is intentionally no
//! client-side slash parser here.
//!
//! [`ServerMsg::Reasoning`] is forwarded verbatim per the
//! REASONING-STREAM-01 contract: display-only, never persisted or
//! accumulated. Mirrors the TUI's expression panel.

use embra_common::proto::apid::{self, conversation_request};
use embra_common::proto::brain;
use serde::{Deserialize, Serialize};

/// What the browser sends over `/ws/chat`. Tagged with `t`.
#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ClientMsg {
    /// User text turn — becomes a `UserMessage` on the Converse stream.
    /// `attachment_ids` are media ids from `PUT /api/media`;
    /// `file_paths` are the workspace-relative paths of text uploads
    /// (the same route's file answer). Both default empty, so older
    /// clients keep parsing. `secret` marks what was typed into a prompt
    /// that masks it (`UserMessage.secret_answer`): the brain runs no turn
    /// on it.
    Msg {
        text: String,
        #[serde(default)]
        attachment_ids: Vec<String>,
        #[serde(default)]
        file_paths: Vec<String>,
        #[serde(default)]
        secret: bool,
    },
    /// Slash command — becomes a `SlashCommand`. The brain parses the
    /// command name + args server-side; `args` may be empty.
    Slash {
        command: String,
        #[serde(default)]
        args: String,
    },
    /// Session attach (sent once on initial connect or after reconnect).
    /// Empty `session` = restore the most recent active session, matching
    /// the embra-console default.
    Attach {
        #[serde(default)]
        session: String,
        /// Show this page the turns other consoles start, as they run
        /// (`SessionAttach.mirror`). A page that does not ask is sent its
        /// own turns alone, as before.
        #[serde(default)]
        mirror: bool,
    },
    /// The operator takes control: this page becomes the one console that
    /// writes, every other one observes (`arbiter.rs`). Never sent to the
    /// brain.
    Takeover,
}

impl ClientMsg {
    /// The kind of a message for the receipt line, never its content: a
    /// slash command is named by its command alone, since its arguments may
    /// carry a secret (`/github-token <token>`), and not at all when what a
    /// client sent for the command has not the form of one's name.
    pub fn kind(&self) -> String {
        match self {
            ClientMsg::Msg { attachment_ids, file_paths, .. } => {
                format!("message (attachments {}, files {})", attachment_ids.len(), file_paths.len())
            }
            ClientMsg::Slash { command, .. } => format!("slash {}", embra_tools_core::command_word(command).unwrap_or("(no command's name)")),
            ClientMsg::Attach { .. } => "attach".to_string(),
            ClientMsg::Takeover => "takeover".to_string(),
        }
    }

    /// Whether the message is the operator's input for the console login's
    /// idle time (`login.rs`): a message, a command and a takeover are; an
    /// attach is the page's own, sent at every connection.
    pub fn is_input(&self) -> bool {
        match self {
            ClientMsg::Msg { .. } | ClientMsg::Slash { .. } | ClientMsg::Takeover => true,
            ClientMsg::Attach { .. } => false,
        }
    }

    /// The message as its seat sends it on. A reading seat is shown every
    /// turn of the conversation, whatever its attach asked for: it starts
    /// none of its own, so without the mirror it would be shown none. And an
    /// attach that names a session is a write in the brain: every console
    /// moves to it, and it is made where there is none. Only the console
    /// that writes names one; the page itself names none.
    pub fn for_seat(self, seat: Seat) -> Self {
        match (self, seat) {
            (ClientMsg::Attach { .. }, Seat::Reading) => ClientMsg::Attach { session: String::new(), mirror: true },
            (ClientMsg::Attach { mirror, .. }, Seat::Console { writer: false }) => ClientMsg::Attach { session: String::new(), mirror },
            (msg, _) => msg,
        }
    }
}

/// A chat socket's place among the consoles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seat {
    /// A console under the arbiter (`arbiter.rs`): it writes, or it
    /// observes and may take control.
    Console { writer: bool },
    /// The reading seat, `/ws/chat?read=1`: the conversation shown beside
    /// something else, as the swarm page's pane shows it on an instance
    /// whose turns are the swarm's (embraOS-Epoch-Swarm, experimental). It
    /// is no console of the arbiter's: it attaches, sends nothing, and
    /// never becomes the writer, so a pane that happens to open first
    /// does not hold the place of the console that writes.
    Reading,
}

/// What a chat frame does, by the sender's seat (`chat_action`).
#[derive(Debug, PartialEq, Eq)]
pub enum ChatAction {
    /// To the brain.
    Forward,
    /// The sender becomes the writer.
    Takeover,
    /// Not sent, and the sender is told why in this line
    /// ([`OBSERVER_REFUSAL`], [`READING_REFUSAL`]).
    Refuse(&'static str),
}

/// The one-writer rule on the chat page, pure: a message and a command reach
/// the brain from the writer alone; an attach passes from anyone, and only
/// the writer's may name a session ([`ClientMsg::for_seat`]); a takeover is
/// honoured from any console, as the terminal's is (`ws::terminal_action`).
/// A reading seat attaches and nothing else. The handler asks
/// `Arbiter::is_writer` and performs the action.
pub fn chat_action(msg: &ClientMsg, seat: Seat) -> ChatAction {
    match (msg, seat) {
        (ClientMsg::Attach { .. }, _) => ChatAction::Forward,
        (_, Seat::Reading) => ChatAction::Refuse(READING_REFUSAL),
        (ClientMsg::Takeover, Seat::Console { .. }) => ChatAction::Takeover,
        (ClientMsg::Msg { .. } | ClientMsg::Slash { .. }, Seat::Console { writer: true }) => ChatAction::Forward,
        (ClientMsg::Msg { .. } | ClientMsg::Slash { .. }, Seat::Console { writer: false }) => ChatAction::Refuse(OBSERVER_REFUSAL),
    }
}

/// What an observer's message or command is answered with, as a warning
/// line on its page; nothing of it reaches the brain.
pub const OBSERVER_REFUSAL: &str = "Not sent: another console writes and this one observes. Take control to send from here.";

/// What a reading seat is answered with when it sends anything but its
/// attach.
pub const READING_REFUSAL: &str = "Not sent: this pane shows the conversation and sends nothing.";

/// A role frame of the arbiter (`{"t":"role","role":…,"owner":…}`) as the
/// chat page's own frame, [`ServerMsg::Role`]; none for anything else.
pub fn role_msg(arbiter_frame: &str) -> Option<ServerMsg> {
    let v: serde_json::Value = serde_json::from_str(arbiter_frame).ok()?;
    if v["t"] != "role" {
        return None;
    }
    Some(ServerMsg::Role { role: v["role"].as_str()?.to_string(), owner: v["owner"].as_str()?.to_string() })
}

/// What the bridge sends back to the browser over `/ws/chat`.
#[derive(Debug, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ServerMsg {
    /// Streaming text chunk (one chunk per provider delta).
    Token { text: String },
    /// Assistant response complete — `text` is the assembled response.
    Done { text: String },
    /// System notification (info / warning / error / notification /
    /// reconnection). `kind` lower-cased from the proto enum so the
    /// frontend can switch on the string directly.
    System { content: String, kind: String },
    /// Tool execution record (after dispatch, with result).
    Tool {
        tool_use_id: String,
        name: String,
        input_json: String,
        result: String,
        is_error: bool,
    },
    /// Thinking-state indicator. `current_tool` is empty when no tool
    /// is in flight, populated while one is dispatching.
    Thinking {
        is_thinking: bool,
        name: String,
        current_tool: String,
    },
    /// Mode transition (setup → learning → operational). `from` / `to`
    /// are lower-cased mode names.
    Mode {
        from: String,
        to: String,
        message: String,
    },
    /// First-run wizard prompt. `field_type` is one of "text" /
    /// "selector" / "confirm".
    Setup {
        field_type: String,
        prompt: String,
        options: Vec<String>,
        default_value: String,
    },
    /// The last prompt's question is over, unanswered: a command ended the
    /// flow that asked. The page takes its form away.
    #[serde(rename = "setup_ended")]
    SetupEnded,
    /// Live reasoning shard — **display-only, never persist** per
    /// REASONING-STREAM-01.
    Reasoning { text: String },
    /// An image became visible — attached by the operator, produced or
    /// viewed by a tool, or replayed from history on attach. `url` is the
    /// embra-web route that serves the bytes (`/api/media/<id>`).
    Media {
        id: String,
        media_type: String,
        width: u32,
        height: u32,
        byte_size: u64,
        name: String,
        origin: String,
        path: String,
        caption: String,
        tool_use_id: String,
        replay: bool,
        url: String,
    },
    /// A workspace file that is not an image became visible: a text file
    /// the operator attached, a file offered for download, or a replay of
    /// either. `url` is the download route when the file can be fetched
    /// (`/api/files/<path>`), empty otherwise.
    File {
        path: String,
        name: String,
        byte_size: u64,
        media_type: String,
        origin: String,
        caption: String,
        tool_use_id: String,
        replay: bool,
        url: String,
    },
    /// Transport / decode error originating from this bridge.
    Error { message: String },
    /// This page's role among the consoles (`arbiter.rs`): `writer` or
    /// `observer`, and the id of the console that writes (`none` when no
    /// console does).
    Role { role: String, owner: String },
}

impl ClientMsg {
    /// Convert to the apid wire type. Note `apid::UserMessage` only has
    /// `content` (timestamp is dropped at apid; the brain stamps its own
    /// on receipt). A takeover is the page's own and has none.
    pub fn into_proto(self) -> Option<apid::ConversationRequest> {
        use conversation_request::RequestType;
        let request_type = match self {
            ClientMsg::Msg { text, attachment_ids, file_paths, secret } => {
                RequestType::UserMessage(apid::UserMessage {
                    content: text,
                    attachment_ids,
                    file_paths,
                    secret_answer: secret,
                })
            }
            ClientMsg::Slash { command, args } => {
                RequestType::SlashCommand(apid::SlashCommand { command, args })
            }
            ClientMsg::Attach { session, mirror } => RequestType::SessionAttach(apid::SessionAttach {
                session_name: session,
                mirror,
            }),
            ClientMsg::Takeover => return None,
        };
        Some(apid::ConversationRequest {
            request_type: Some(request_type),
        })
    }
}

/// Map `brain::SystemMessageType` enum → lowercase string for JSON.
fn system_msg_kind(t: i32) -> &'static str {
    match t {
        1 => "info",
        2 => "warning",
        3 => "error",
        4 => "notification",
        5 => "reconnection",
        // The frames that follow replay a session's history: the client
        // clears its timeline first. `content` names the session.
        6 => "reset",
        // A turn this page did not start, shown as it runs: its row
        // (`[user] …`), then its frames, then its end.
        7 => "mirror_begin",
        8 => "mirror_end",
        // How many messages the session's history holds (`<count>
        // <session>`), after a replay and after a saved turn: a page that
        // reconnects draws only the replayed rows past it. No bubble.
        9 => "history_length",
        _ => "unspecified",
    }
}

/// Map `brain::OperatingMode` enum → lowercase string for JSON.
pub(crate) fn operating_mode(m: i32) -> &'static str {
    match m {
        1 => "setup",
        2 => "learning",
        3 => "operational",
        _ => "unspecified",
    }
}

/// Map `brain::SetupFieldType` enum → lowercase string for JSON.
/// Defaults to "text" for unspecified — matches embra-console's
/// fallback in `grpc_client.rs`. `secret` is a text field whose value
/// the client never shows (#20).
fn setup_field_type(t: i32) -> &'static str {
    match t {
        2 => "selector",
        3 => "confirm",
        4 => "secret",
        _ => "text",
    }
}

/// Translate a decoded `brain::ConversationResponse` into a `ServerMsg`.
/// Returns `None` when the response has no `response_type` set (shouldn't
/// happen in practice — the brain always emits a variant).
pub fn brain_to_server_msg(resp: brain::ConversationResponse) -> Option<ServerMsg> {
    use brain::conversation_response::ResponseType;
    let rt = resp.response_type?;
    Some(match rt {
        ResponseType::Token(t) => ServerMsg::Token { text: t.text },
        ResponseType::Done(d) => ServerMsg::Done {
            text: d.full_response,
        },
        ResponseType::System(s) => ServerMsg::System {
            content: s.content,
            kind: system_msg_kind(s.msg_type).to_string(),
        },
        ResponseType::Tool(t) => ServerMsg::Tool {
            tool_use_id: t.tool_use_id,
            name: t.tool_name,
            input_json: t.input_json,
            result: t.result,
            is_error: t.is_error,
        },
        ResponseType::Thinking(t) => ServerMsg::Thinking {
            is_thinking: t.is_thinking,
            name: t.name,
            current_tool: t.current_tool,
        },
        ResponseType::ModeChange(m) => ServerMsg::Mode {
            from: operating_mode(m.from_mode).to_string(),
            to: operating_mode(m.to_mode).to_string(),
            message: m.message,
        },
        ResponseType::Setup(s) => ServerMsg::Setup {
            field_type: setup_field_type(s.field_type).to_string(),
            prompt: s.prompt,
            options: s.options,
            default_value: s.default_value,
        },
        ResponseType::SetupEnded(_) => ServerMsg::SetupEnded,
        ResponseType::ReasoningDelta(r) => ServerMsg::Reasoning { text: r.text },
        ResponseType::Media(m) => media_server_msg(m),
        ResponseType::File(f) => file_server_msg(f),
    })
}

/// `FileRef` → `ServerMsg::File` with the download route filled in
/// (`/api/files/<path under the workspace>`); empty for a path the route
/// would not serve, and the UI then shows a card without a link.
pub fn file_server_msg(f: brain::FileRef) -> ServerMsg {
    ServerMsg::File {
        url: embra_common::file_download_route(&f.path).unwrap_or_default(),
        path: f.path,
        name: f.name,
        byte_size: f.byte_size,
        media_type: f.media_type,
        origin: f.origin,
        caption: f.caption,
        tool_use_id: f.tool_use_id,
        replay: f.replay,
    }
}

/// `MediaRef` → `ServerMsg::Media` with the serving URL filled in.
pub fn media_server_msg(m: brain::MediaRef) -> ServerMsg {
    ServerMsg::Media {
        url: format!("/api/media/{}", m.id),
        id: m.id,
        media_type: m.media_type,
        width: m.width,
        height: m.height,
        byte_size: m.byte_size,
        name: m.name,
        origin: m.origin,
        path: m.path,
        caption: m.caption,
        tool_use_id: m.tool_use_id,
        replay: m.replay,
    }
}

#[cfg(test)]
mod media_bridge_tests {
    use super::*;

    #[test]
    fn client_msg_msg_without_attachment_ids_still_parses() {
        // Pre-media clients send `{"t":"msg","text":...}` — must keep parsing.
        let m: ClientMsg = serde_json::from_str(r#"{"t":"msg","text":"hi"}"#).unwrap();
        match m {
            ClientMsg::Msg { text, attachment_ids, file_paths, .. } => {
                assert_eq!(text, "hi");
                assert!(attachment_ids.is_empty());
                assert!(file_paths.is_empty());
            }
            other => panic!("expected Msg, got {other:?}"),
        }
        let m: ClientMsg = serde_json::from_str(
            r#"{"t":"msg","text":"","attachment_ids":["att-20260820T153012Z-1a2b3c4d"]}"#,
        )
        .unwrap();
        let req = m.into_proto().expect("a message reaches the brain");
        match req.request_type {
            Some(conversation_request::RequestType::UserMessage(um)) => {
                assert_eq!(um.attachment_ids, vec!["att-20260820T153012Z-1a2b3c4d"]);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }

    #[test]
    fn media_ref_maps_to_server_msg_with_url() {
        let resp = brain::ConversationResponse {
            response_type: Some(brain::conversation_response::ResponseType::Media(brain::MediaRef {
                id: "gen-20260820T153012Z-deadbeef".into(),
                media_type: "image/png".into(),
                width: 1024,
                height: 768,
                byte_size: 4096,
                name: "poster.png".into(),
                origin: "generated".into(),
                path: "/embra/workspace/MEDIA/gen-20260820T153012Z-deadbeef.png".into(),
                caption: String::new(),
                tool_use_id: "toolu_1".into(),
                replay: false,
            })),
        };
        let msg = brain_to_server_msg(resp).unwrap();
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(v["t"], "media");
        assert_eq!(v["url"], "/api/media/gen-20260820T153012Z-deadbeef");
        assert_eq!(v["origin"], "generated");
        assert_eq!(v["width"], 1024);
        assert_eq!(v["replay"], false);
    }

    #[test]
    fn a_message_with_file_paths_reaches_the_brain_field() {
        let m: ClientMsg = serde_json::from_str(
            r#"{"t":"msg","text":"read this","file_paths":["uploads/notes.md"]}"#,
        )
        .unwrap();
        match m.into_proto().and_then(|req| req.request_type) {
            Some(conversation_request::RequestType::UserMessage(um)) => {
                assert_eq!(um.content, "read this");
                assert!(um.attachment_ids.is_empty());
                assert_eq!(um.file_paths, vec!["uploads/notes.md"]);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }

    #[test]
    fn a_file_ref_maps_to_a_file_server_msg_and_its_json_is_pinned() {
        let resp = brain::ConversationResponse {
            response_type: Some(brain::conversation_response::ResponseType::File(brain::FileRef {
                path: "/embra/workspace/uploads/notes.md".into(),
                name: "notes.md".into(),
                byte_size: 12_300,
                media_type: "text/markdown".into(),
                origin: "attached".into(),
                caption: String::new(),
                tool_use_id: String::new(),
                replay: true,
            })),
        };
        let msg = brain_to_server_msg(resp).unwrap();
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "t": "file",
                "path": "/embra/workspace/uploads/notes.md",
                "name": "notes.md",
                "byte_size": 12_300,
                "media_type": "text/markdown",
                "origin": "attached",
                "caption": "",
                "tool_use_id": "",
                "replay": true,
                "url": "/api/files/uploads/notes.md"
            })
        );
    }

    #[test]
    fn a_transcript_reset_maps_to_the_reset_kind() {
        assert_eq!(system_msg_kind(6), "reset");
        assert_eq!(system_msg_kind(5), "reconnection");
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use brain::conversation_response::ResponseType;
    use serde_json::{Value, json};

    fn frame(rt: ResponseType) -> Value {
        let msg = brain_to_server_msg(brain::ConversationResponse { response_type: Some(rt) }).expect("a frame");
        serde_json::to_value(&msg).unwrap()
    }

    /// The three string tables are read off the proto enums themselves, so
    /// a renumbered enum fails here and not in the browser (#54).
    #[test]
    fn the_enum_tables_follow_the_proto() {
        use brain::{OperatingMode, SetupFieldType, SystemMessageType};
        for (kind, name) in [
            (SystemMessageType::Info, "info"),
            (SystemMessageType::Warning, "warning"),
            (SystemMessageType::Error, "error"),
            (SystemMessageType::Notification, "notification"),
            (SystemMessageType::Reconnection, "reconnection"),
            (SystemMessageType::TranscriptReset, "reset"),
            (SystemMessageType::MirrorBegin, "mirror_begin"),
            (SystemMessageType::MirrorEnd, "mirror_end"),
            (SystemMessageType::HistoryLength, "history_length"),
            (SystemMessageType::Unspecified, "unspecified"),
        ] {
            assert_eq!(system_msg_kind(kind as i32), name, "{kind:?}");
        }
        assert_eq!(system_msg_kind(99), "unspecified");
        for (mode, name) in [
            (OperatingMode::Setup, "setup"),
            (OperatingMode::Learning, "learning"),
            (OperatingMode::Operational, "operational"),
            (OperatingMode::Unspecified, "unspecified"),
        ] {
            assert_eq!(operating_mode(mode as i32), name, "{mode:?}");
        }
        for (field, name) in [
            (SetupFieldType::Text, "text"),
            (SetupFieldType::Selector, "selector"),
            (SetupFieldType::Confirm, "confirm"),
            (SetupFieldType::Secret, "secret"),
            (SetupFieldType::Unspecified, "text"),
        ] {
            assert_eq!(setup_field_type(field as i32), name, "{field:?}");
        }
    }

    /// Each frame of the brain's becomes the JSON the browser switches on:
    /// the tag, the field names and the booleans are pinned, and a response
    /// with no variant is no frame (#54).
    /// The one-writer rule on the chat page: a message and a command from
    /// the writer alone; an attach and a takeover from anyone (#B12).
    #[test]
    fn only_the_writer_sends_a_chat_message_or_a_command_and_anyone_may_attach_or_take_over() {
        let msg = || ClientMsg::Msg { text: "hello".into(), attachment_ids: vec![], file_paths: vec![], secret: false };
        let slash = || ClientMsg::Slash { command: "status".into(), args: String::new() };
        let attach = || ClientMsg::Attach { session: String::new(), mirror: false };
        for (writer, expected) in [(true, ChatAction::Forward), (false, ChatAction::Refuse(OBSERVER_REFUSAL))] {
            let seat = Seat::Console { writer };
            assert_eq!(chat_action(&msg(), seat), expected, "a message (writer: {writer})");
            assert_eq!(chat_action(&slash(), seat), expected, "a command (writer: {writer})");
            assert_eq!(chat_action(&attach(), seat), ChatAction::Forward, "an attach (writer: {writer})");
            assert_eq!(chat_action(&ClientMsg::Takeover, seat), ChatAction::Takeover, "a takeover (writer: {writer})");
        }
        // The takeover is the page's own: it never reaches the brain.
        let m: ClientMsg = serde_json::from_str(r#"{"t":"takeover"}"#).unwrap();
        assert!(matches!(m, ClientMsg::Takeover));
        assert_eq!(m.kind(), "takeover");
        assert!(m.into_proto().is_none());
    }

    /// What was typed into a form that masks it goes on marked, so that the
    /// brain runs no turn on it, and a frame that says nothing of it (a page
    /// of before) is a plain message. The log's line for a frame names a
    /// command that has the form of one, and never what stands behind it:
    /// a client that sends the token in the command's place has neither in
    /// the log, which the intelligence's tools read.
    #[test]
    fn a_secret_goes_on_marked_and_no_receipt_line_holds_one() {
        let sent = |frame: &str| match serde_json::from_str::<ClientMsg>(frame).unwrap().into_proto().unwrap().request_type {
            Some(conversation_request::RequestType::UserMessage(m)) => (m.content, m.secret_answer),
            other => panic!("a message, got {other:?}"),
        };
        assert_eq!(sent(r#"{"t":"msg","text":"made-up","attachment_ids":[],"file_paths":[],"secret":true}"#), ("made-up".to_string(), true));
        assert_eq!(sent(r#"{"t":"msg","text":"hello"}"#), ("hello".to_string(), false));
        let kind = |command: &str| ClientMsg::Slash { command: command.into(), args: "made-up-value".into() }.kind();
        assert_eq!(kind("/github-token"), "slash /github-token");
        for command in ["/github-token\nmade-up-value", "/made_up_value_0123", "made-up-value"] {
            assert_eq!(kind(command), "slash (no command's name)", "{command:?}");
        }
        assert_eq!(ClientMsg::Msg { text: "made-up-value".into(), attachment_ids: vec![], file_paths: vec![], secret: true }.kind(), "message (attachments 0, files 0)");
    }

    /// The reading seat (`/ws/chat?read=1`), which the swarm page's pane
    /// takes on an instance whose turns are the swarm's: it attaches, and
    /// its attach asks for every turn of the conversation whatever the
    /// page sent; a message, a command and a takeover from it are refused
    /// with its own line and reach neither the brain nor the arbiter. It
    /// is no console: one that opens first leaves the writer's place to
    /// the console that comes after.
    #[test]
    fn a_reading_pane_attaches_and_sends_nothing_and_never_becomes_the_writer() {
        let msg = ClientMsg::Msg { text: "hello".into(), attachment_ids: vec![], file_paths: vec![], secret: false };
        let slash = ClientMsg::Slash { command: "swarm".into(), args: "leave".into() };
        let attach = || ClientMsg::Attach { session: "epoch-3f9a1c2e77b0".into(), mirror: false };
        assert_eq!(chat_action(&attach(), Seat::Reading), ChatAction::Forward);
        for sent in [&msg, &slash, &ClientMsg::Takeover] {
            assert_eq!(chat_action(sent, Seat::Reading), ChatAction::Refuse(READING_REFUSAL), "{}", sent.kind());
        }
        assert_ne!(READING_REFUSAL, OBSERVER_REFUSAL, "a pane is not told to take control");

        // Its attach mirrors; a console's is sent as the page asked. An
        // attach that names a session moves every console to it, and makes
        // it when there is none: the console that writes may ask for that.
        // Any other seat's attach names none, and lands where the consoles
        // are.
        let attached = |seat: Seat| {
            let sent = attach().for_seat(seat).into_proto().unwrap();
            let Some(conversation_request::RequestType::SessionAttach(sent)) = sent.request_type else { panic!("an attach") };
            (sent.session_name, sent.mirror)
        };
        assert_eq!(attached(Seat::Reading), (String::new(), true));
        assert_eq!(attached(Seat::Console { writer: true }), ("epoch-3f9a1c2e77b0".to_string(), false));
        assert_eq!(attached(Seat::Console { writer: false }), (String::new(), false));

        // The query's word, and what takes the seat among the consoles.
        let reads = |uri: &str| crate::ws_chat::ChatQuery::of(&uri.parse().unwrap()).reads();
        assert!(reads("/ws/chat?read=1") && reads("/ws/chat?token=0123456789abcdef&read=1"));
        for other in ["/ws/chat", "/ws/chat?read=0", "/ws/chat?read=true", "/ws/chat?read=", "/ws/chat?reading=1", "/ws/chat?token=read%3D1"] {
            assert!(!reads(other), "{other}");
        }
        let arbiter = crate::arbiter::Arbiter::new();
        let pane = crate::ws_chat::take_seat(&arbiter, true);
        assert!(pane.id.is_none(), "a reading seat is no console of the arbiter's");
        assert_eq!(pane.seat(&arbiter), Seat::Reading);
        let console = crate::ws_chat::take_seat(&arbiter, false);
        assert_eq!(console.seat(&arbiter), Seat::Console { writer: true }, "the console that came after the pane writes");
        let second = crate::ws_chat::take_seat(&arbiter, false);
        assert_eq!(second.seat(&arbiter), Seat::Console { writer: false });
        assert_eq!(pane.seat(&arbiter), Seat::Reading);
        // The writer leaves: the place is free, and it is not the pane's.
        arbiter.disconnect(console.id.unwrap());
        assert_eq!((pane.seat(&arbiter), second.seat(&arbiter)), (Seat::Reading, Seat::Console { writer: false }));
    }

    /// The arbiter's role frame reaches the chat page as a frame of its own,
    /// its JSON pinned; nothing else is read as one.
    #[test]
    fn the_role_frame_reaches_the_chat_page_with_its_json_pinned() {
        let arbiter = crate::arbiter::Arbiter::new();
        let (writer, mut writer_rx) = arbiter.connect();
        let (_observer, mut observer_rx) = arbiter.connect();
        let last = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>| {
            let mut last = None;
            while let Ok(f) = rx.try_recv() {
                last = Some(f);
            }
            last.expect("a role frame")
        };
        let as_json = |frame: &str| serde_json::to_value(role_msg(frame).expect("a role frame")).unwrap();
        assert_eq!(as_json(&last(&mut writer_rx)), json!({"t": "role", "role": "writer", "owner": writer.to_string()}));
        assert_eq!(as_json(&last(&mut observer_rx)), json!({"t": "role", "role": "observer", "owner": writer.to_string()}));
        arbiter.disconnect(writer);
        assert_eq!(as_json(&last(&mut observer_rx)), json!({"t": "role", "role": "observer", "owner": "none"}));
        for other in [r#"{"t":"token","text":"x"}"#, "not json", r#"{"t":"role"}"#] {
            assert!(role_msg(other).is_none(), "{other}");
        }
        let refusal = serde_json::to_value(ServerMsg::System { content: OBSERVER_REFUSAL.into(), kind: "warning".into() }).unwrap();
        assert_eq!(refusal, json!({"t": "system", "content": OBSERVER_REFUSAL, "kind": "warning"}));
    }

    #[test]
    fn each_brain_frame_becomes_its_json_frame() {
        assert_eq!(
            frame(ResponseType::Token(brain::StreamToken { text: "hel".into() })),
            json!({"t": "token", "text": "hel"})
        );
        assert_eq!(
            frame(ResponseType::Done(brain::StreamDone { full_response: "hello".into() })),
            json!({"t": "done", "text": "hello"})
        );
        assert_eq!(
            frame(ResponseType::System(brain::SystemMessage {
                content: "saved".into(),
                msg_type: brain::SystemMessageType::Warning as i32,
            })),
            json!({"t": "system", "content": "saved", "kind": "warning"})
        );
        assert_eq!(
            frame(ResponseType::Tool(brain::ToolExecution {
                tool_use_id: "toolu_1".into(),
                tool_name: "git_status".into(),
                input_json: "{}".into(),
                result: "refused".into(),
                is_error: true,
                ..Default::default()
            })),
            json!({
                "t": "tool",
                "tool_use_id": "toolu_1",
                "name": "git_status",
                "input_json": "{}",
                "result": "refused",
                "is_error": true
            })
        );
        assert_eq!(
            frame(ResponseType::Thinking(brain::ThinkingState {
                is_thinking: true,
                name: "Embra".into(),
                current_tool: "recall".into(),
            })),
            json!({"t": "thinking", "is_thinking": true, "name": "Embra", "current_tool": "recall"})
        );
        assert_eq!(
            frame(ResponseType::ModeChange(brain::ModeTransition {
                from_mode: brain::OperatingMode::Learning as i32,
                to_mode: brain::OperatingMode::Operational as i32,
                message: "sealed".into(),
            })),
            json!({"t": "mode", "from": "learning", "to": "operational", "message": "sealed"})
        );
        assert_eq!(
            frame(ResponseType::Setup(brain::SetupPrompt {
                field_type: brain::SetupFieldType::Selector as i32,
                prompt: "Provider?".into(),
                options: vec!["anthropic".into(), "gemini".into()],
                default_value: "anthropic".into(),
            })),
            json!({
                "t": "setup",
                "field_type": "selector",
                "prompt": "Provider?",
                "options": ["anthropic", "gemini"],
                "default_value": "anthropic"
            })
        );
        assert_eq!(frame(ResponseType::SetupEnded(brain::SetupEnded {})), json!({"t": "setup_ended"}));
        assert_eq!(
            frame(ResponseType::ReasoningDelta(brain::ReasoningDelta { text: "hm".into() })),
            json!({"t": "reasoning", "text": "hm"})
        );
        assert!(brain_to_server_msg(brain::ConversationResponse { response_type: None }).is_none());
    }
}
