//! Mobile chat-style UI.
//!
//! Bypasses xterm.js + the ratatui TUI entirely — talks to embra-apid's
//! `Converse` gRPC stream via the new `/ws/chat` WebSocket bridge in
//! `embra-web`. Each ServerMsg is rendered as a chat bubble (user vs
//! assistant vs system vs tool); incoming tokens stream into a live
//! "assistant typing" bubble that commits to history on `done`.
//!
//! The wire protocol is the JSON tagged enum defined in
//! `embra-web/src/chat_bridge.rs` (mirrored here client-side — see the
//! `ClientMsg` / `ServerMsg` enums below).
//!
//! Reasoning shards (`ServerMsg::Reasoning`) go into a signal of their own
//! and are shown in the side sheet. They never enter the message timeline
//! and are never sent back (REASONING-STREAM-01).
//!
//! The page is one console among the machine's (the display console, a
//! desktop browser's terminal): one writes, the others observe (embra-web's
//! `arbiter.rs`). Its role arrives as `ServerMsg::Role`; while it observes,
//! a send or a command first asks the operator to take control, the
//! desktop's two steps (`send_step`), and the takeover goes out before the
//! message.
//!
//! WS connection is auto-reconnected with exponential backoff (1 → 2 → 4
//! → 8 → 10 s cap). During disconnect the Send button is disabled.
//! There's no outbound queue — messages typed mid-disconnect would
//! need pre-reconnect resend logic that isn't worth the complexity for
//! a v1.
//!
//! One conversation on a page is a [`Chat`]: its state and its socket,
//! with the four ways something is sent. The phone's page ([`ChatApp`])
//! is one, for the page's lifetime. The swarm page's pane ([`ChatPane`],
//! embraOS-Epoch-Swarm, experimental) is another, which comes and goes
//! with the view it is in and takes its [`Seat`] from where the instance
//! stands in its epoch: a console's on the leader, the reading seat on a
//! member.

use futures::channel::mpsc;
use futures_util::{SinkExt, StreamExt};
use gloo_net::websocket::Message as WsMessage;
use gloo_net::websocket::futures::WebSocket;
use gloo_timers::future::TimeoutFuture;
use leptos::ev::{KeyboardEvent, MouseEvent};
use leptos::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::json_view::{json_pre, pretty_json_capped, truncate};
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::status::{StatusData, use_status};

// ── Wire protocol — mirrors embra-web/src/chat_bridge.rs ─────────────

#[derive(Debug, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum ClientMsg {
    /// `attachment_ids` = media ids from `PUT /api/media`; `file_paths` =
    /// the workspace-relative paths of text uploads (the same route's file
    /// answer). Both empty for a plain text turn; the bridge defaults
    /// them, so older bridges parse. `secret` marks what was typed into a
    /// form that masks it: the brain runs no turn on such a message.
    Msg { text: String, attachment_ids: Vec<String>, file_paths: Vec<String>, secret: bool },
    /// The operator took control: this page writes, every other console
    /// observes. Sent before the message that asked for it.
    Takeover,
    Slash { command: String, args: String },
    /// `mirror` asks to be shown the turns other consoles start, as they
    /// run. Every page asks: a page shows the one conversation the brain
    /// has, whichever console a turn came from.
    Attach {
        session: String,
        mirror: bool,
    },
}

/// A chat socket's seat (embra-web's `chat_bridge::Seat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seat {
    /// The reading seat, `/ws/chat?read=1`: it attaches and sends nothing,
    /// and is no console of the one-writer rule.
    pub reading: bool,
}

impl Seat {
    /// A console: the phone's page, and the swarm page's pane on the
    /// leader. It writes or observes, and is shown every turn.
    pub const CONSOLE: Seat = Seat { reading: false };
    /// The conversation read, on an instance whose turns are the swarm's.
    pub const READING: Seat = Seat { reading: true };

    /// The socket's path and query on this origin.
    const fn path(self) -> &'static str {
        if self.reading { "/ws/chat?read=1" } else { "/ws/chat" }
    }
}

// Several variant fields are deserialized but not yet consumed in the
// MVP (e.g. ServerMsg::Tool's tool_use_id + input_json are kept for the
// Phase 3 expandable card; ServerMsg::Setup's field_type/options for
// the Phase 3 inline form). Suppress the dead-field warnings rather
// than refactoring the wire shape just to silence them.
#[allow(dead_code)]
#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "t", rename_all = "lowercase")]
enum ServerMsg {
    Token { text: String },
    Done {
        #[serde(default)]
        text: String,
    },
    System { content: String, kind: String },
    Tool {
        #[serde(default)]
        tool_use_id: String,
        name: String,
        #[serde(default)]
        input_json: String,
        #[serde(default)]
        result: String,
        is_error: bool,
    },
    Thinking {
        is_thinking: bool,
        #[serde(default)]
        name: String,
        #[serde(default)]
        current_tool: String,
    },
    Mode {
        from: String,
        to: String,
        message: String,
    },
    Setup {
        field_type: String,
        prompt: String,
        #[serde(default)]
        options: Vec<String>,
        #[serde(default)]
        default_value: String,
    },
    /// The last prompt's question is over, unanswered: a command ended it.
    #[serde(rename = "setup_ended")]
    SetupEnded,
    Reasoning {
        #[serde(default)]
        text: String,
    },
    /// This page's role among the consoles: `writer` or `observer`.
    Role {
        role: String,
        #[serde(default)]
        owner: String,
    },
    /// An image became visible (attached / tool-produced / replayed).
    /// `url` is the serving route — the frame never carries bytes.
    Media {
        id: String,
        #[serde(default)]
        media_type: String,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        byte_size: u64,
        #[serde(default)]
        name: String,
        #[serde(default)]
        origin: String,
        #[serde(default)]
        caption: String,
        #[serde(default)]
        replay: bool,
        url: String,
    },
    /// A workspace file that is not an image became visible (attached by
    /// the operator, offered for download, or replayed). `url` is the
    /// download route, empty when the file cannot be fetched.
    File {
        #[serde(default)]
        path: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        byte_size: u64,
        #[serde(default)]
        media_type: String,
        #[serde(default)]
        origin: String,
        #[serde(default)]
        caption: String,
        #[serde(default)]
        tool_use_id: String,
        #[serde(default)]
        replay: bool,
        #[serde(default)]
        url: String,
    },
    Error { message: String },
}

// ── The catch-up after a reconnect ───────────────────────────────────

/// What the timeline holds of the session it shows, for the replay a
/// reconnect brings (the phone's socket closes whenever it sleeps, and a
/// turn typed at another console meanwhile reaches it no other way). The
/// brain says after every replay and every saved turn how many messages the
/// session's history holds (`history_length`). A replay of the session the
/// timeline shows draws only its rows past that count, each with its cards:
/// the turns missed are added, and what is on screen stays, the tool cards
/// among it, which no history carries. A replay of another session, or into
/// an empty timeline, draws every row.
#[derive(Debug, Default)]
struct Catchup {
    /// The session the timeline shows: the last reset's.
    session: String,
    /// How many of its messages the timeline accounts for, as the brain
    /// last said; `None` before it said.
    held: Option<usize>,
    /// The replay that runs, from its reset to its history length.
    replay: Option<Replay>,
    /// The last replay was of the session shown, into a timeline with
    /// something in it: the attach's notice is not drawn (a reconnect
    /// would add one each time).
    quiet: bool,
    /// A user row drawn live (the operator's own message, the row of a
    /// turn another console started) whose save the brain has not said:
    /// a replay's copy of it is on screen already.
    unsaved: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Replay {
    /// The index of the next row.
    next: usize,
    /// The first row drawn: those before it are on screen.
    from: usize,
    /// The last row was drawn: its cards follow it.
    drawing: bool,
}

impl Catchup {
    /// A reset: the replay of `session` follows. `empty` says that the
    /// timeline holds nothing. Returns whether the timeline starts over:
    /// another session's replay is drawn whole.
    fn reset(&mut self, session: &str, empty: bool) -> bool {
        let same = session == self.session;
        // A count the brain never said draws nothing again, as a reconnect
        // always did.
        let from = if same && !empty { self.held.unwrap_or(usize::MAX) } else { 0 };
        self.quiet = same && !empty;
        self.replay = Some(Replay { next: 0, from, drawing: false });
        if !same {
            self.session = session.to_string();
            self.held = None;
            self.unsaved = None;
        }
        !same
    }

    /// A replayed row; `user` is a user row's text. Whether it is drawn.
    fn row(&mut self, user: Option<&str>) -> bool {
        let Some(replay) = self.replay.as_mut() else { return true };
        let index = replay.next;
        replay.next += 1;
        let mut draw = index >= replay.from;
        // Drawn live, and saved while this page was away: on screen.
        if draw && user.is_some() && user == self.unsaved.as_deref() {
            self.unsaved = None;
            draw = false;
        }
        replay.drawing = draw;
        draw
    }

    /// A replayed card (`replay: true`): drawn when its row was.
    fn card(&self) -> bool {
        self.replay.as_ref().is_none_or(|replay| replay.drawing)
    }

    /// A reconnection frame that is no row: the attach's notice.
    fn notice(&self) -> bool {
        !self.quiet
    }

    /// The brain says how many messages a session's history holds
    /// (`<count> <session>`): the end of a replay, or a saved turn, which
    /// the timeline showed as it ran.
    fn length(&mut self, content: &str) {
        let Some((count, session)) = content.split_once(' ') else { return };
        let Ok(count) = count.parse::<usize>() else { return };
        if session != self.session {
            return;
        }
        self.held = Some(count);
        if self.replay.take().is_none() {
            self.unsaved = None;
        }
    }

    /// A user row drawn as its turn begins.
    fn drawn_live(&mut self, text: &str) {
        self.unsaved = Some(text.to_string());
    }
}

// ── UI model ─────────────────────────────────────────────────────────

/// One displayable image (a stored media item, by URL).
#[derive(Debug, Clone, PartialEq)]
struct MediaCard {
    id: String,
    url: String,
    name: String,
    width: u32,
    height: u32,
    byte_size: u64,
    origin: String,
    caption: String,
}

/// `PUT /api/media` response shape: `kind:"image"` with an id, or
/// `kind:"file"` with a path (a text upload, named by where it landed).
#[derive(Debug, Deserialize)]
struct UploadResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    bytes: u64,
    #[serde(default)]
    url: String,
    /// What the brain's reader said of a document ("PDF, 34 pages").
    #[serde(default)]
    caption: String,
    #[serde(default)]
    error: String,
}

/// A file picked/pasted/dropped into the composer, awaiting send.
/// `preview` is an object URL for an image (revoked when the strip
/// clears) and empty for a text file; `media` or `file` is set once the
/// upload returns; `error` keeps a failed pick visible (the operator
/// removes it explicitly).
#[derive(Debug, Clone, PartialEq)]
struct PendingAttachment {
    local_id: u32,
    name: String,
    preview: String,
    media: Option<MediaCard>,
    file: Option<FileCard>,
    error: Option<String>,
}

/// One text file the operator attached or a file offered for download.
/// `url` is the download route, empty when there is none.
#[derive(Debug, Clone, PartialEq)]
struct FileCard {
    path: String,
    name: String,
    byte_size: u64,
    media_type: String,
    origin: String,
    caption: String,
    url: String,
}

/// What an upload came back as.
enum Uploaded {
    Image(MediaCard),
    File(FileCard),
}

/// The extensions an upload is taken by whatever type the browser gives
/// it: the text files browsers leave untyped, and the documents the brain
/// reads (or refuses by name); with the types in `app::ACCEPT`, what the
/// picker, a drop or a paste may upload.
const ATTACH_EXTENSIONS: &[&str] = &[".md", ".markdown", ".txt", ".csv", ".json", ".jsonl", ".yaml", ".yml", ".toml", ".pdf", ".docx", ".docm", ".dotx", ".dotm", ".xlsx", ".xlsm", ".xltx", ".xltm", ".xlsb", ".xls", ".pptx", ".pptm", ".ppsx", ".ppsm", ".potx", ".potm", ".odt", ".ott", ".ods", ".ots", ".odp", ".otp", ".doc", ".ppt", ".pem", ".crt"];

fn accepts_file(file: &web_sys::File) -> bool {
    let t = file.type_();
    let name = file.name().to_ascii_lowercase();
    t.starts_with("image/")
        || t.starts_with("text/")
        || t == "application/json"
        || t.is_empty()
        || ATTACH_EXTENSIONS.iter().any(|ext| name.ends_with(ext))
}

/// Upload one picked file to the store. Raw body (the browser streams the
/// Blob), type + name + session as headers — see embra-web `media.rs`.
async fn upload_file(file: web_sys::File, session: String) -> Result<Uploaded, String> {
    let name = file.name();
    let encoded = js_sys::encode_uri_component(&name)
        .as_string()
        .unwrap_or_default();
    let mime = if file.type_().is_empty() {
        "application/octet-stream".to_string()
    } else {
        file.type_()
    };
    let body: wasm_bindgen::JsValue = file.into();
    let resp = gloo_net::http::Request::put("/api/media")
        .header("Content-Type", &mime)
        .header("X-Embra-Name", &encoded)
        .header("X-Embra-Session", &session)
        .body(body)
        .map_err(|e| format!("upload request: {e}"))?
        .send()
        .await
        .map_err(|e| format!("upload failed: {e}"))?;
    let status = resp.status();
    let parsed: UploadResponse = resp
        .json()
        .await
        .map_err(|e| format!("upload response ({status}): {e}"))?;
    let is_file = parsed.kind == "file" || (parsed.id.is_empty() && !parsed.path.is_empty());
    if status >= 400 || (parsed.id.is_empty() && !is_file) {
        let msg = if parsed.error.is_empty() {
            format!("upload rejected ({status})")
        } else {
            parsed.error
        };
        return Err(msg);
    }
    let name = if parsed.name.is_empty() { name } else { parsed.name };
    if is_file {
        return Ok(Uploaded::File(FileCard {
            path: parsed.path,
            name,
            byte_size: parsed.bytes,
            media_type: parsed.media_type,
            origin: "attached".into(),
            caption: parsed.caption,
            url: String::new(),
        }));
    }
    Ok(Uploaded::Image(MediaCard {
        url: if parsed.url.is_empty() { format!("/api/media/{}", parsed.id) } else { parsed.url },
        id: parsed.id,
        name,
        width: parsed.width,
        height: parsed.height,
        byte_size: parsed.bytes,
        origin: "attached".into(),
        caption: String::new(),
    }))
}

/// Queue every file in `files` for upload: an image previews at once, a
/// text file shows as a chip; the stored card lands when the upload
/// returns. A file that is neither stays on the strip with the reason,
/// so nothing is dropped without a word. A certificate file is not an
/// attachment: once it is stored, its chip goes and the composer takes the
/// `/ca import` of it, which the operator sends (it shows the certificate
/// and writes nothing).
fn queue_files(
    files: Option<web_sys::FileList>,
    pending: RwSignal<Vec<PendingAttachment>>,
    session_name: RwSignal<String>,
    next_local_id: RwSignal<u32>,
    input: RwSignal<String>,
) {
    let Some(files) = files else { return };
    for i in 0..files.length() {
        let Some(file) = files.get(i) else { continue };
        let local_id = next_local_id.get_untracked();
        next_local_id.set(local_id + 1);
        // Asked before anything is sent: a video would go up whole to be
        // refused.
        let refused = if accepts_file(&file) { embra_tools_core::upload_too_large(file.size() as u64) } else { Some("not an image, a document or a text file".into()) };
        if refused.is_some() {
            pending.update(|p| p.push(PendingAttachment { local_id, name: file.name(), preview: String::new(), media: None, file: None, error: refused }));
            continue;
        }
        let preview = if file.type_().starts_with("image/") {
            web_sys::Url::create_object_url_with_blob(&file).unwrap_or_default()
        } else {
            String::new()
        };
        pending.update(|p| {
            p.push(PendingAttachment {
                local_id,
                name: file.name(),
                preview,
                media: None,
                file: None,
                error: None,
            })
        });
        let session = session_name.get_untracked();
        spawn_local(async move {
            let result = upload_file(file, session).await;
            if let Ok(Uploaded::File(card)) = &result
                && let Some(command) = crate::app::certificate_import_command(&card.name, &card.path)
            {
                pending.update(|p| p.retain(|a| a.local_id != local_id));
                input.set(command);
                return;
            }
            pending.update(|p| {
                if let Some(item) = p.iter_mut().find(|a| a.local_id == local_id) {
                    match result {
                        Ok(Uploaded::Image(card)) => item.media = Some(card),
                        Ok(Uploaded::File(card)) => item.file = Some(card),
                        Err(e) => item.error = Some(e),
                    }
                }
            });
        });
    }
}

/// Start a download of `url` as `name` through a same-origin anchor with
/// the `download` attribute, the way a click on the card's link would.
fn start_download(url: &str, name: &str) {
    let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
    let Ok(el) = document.create_element("a") else { return };
    let Ok(a) = el.dyn_into::<web_sys::HtmlAnchorElement>() else { return };
    a.set_href(url);
    a.set_download(name);
    // Appended and removed within the call: it is never seen.
    if let Some(body) = document.body() {
        let _ = body.append_child(&a);
        a.click();
        a.remove();
    }
}

fn revoke_previews(items: &[PendingAttachment]) {
    for a in items.iter().filter(|a| !a.preview.is_empty()) {
        let _ = web_sys::Url::revoke_object_url(&a.preview);
    }
}

/// The timeline: every bubble behind a shared handle, so a push clones
/// pointers and not the kilobytes of a tool card (#40). An `Arc` rather
/// than an `Rc`: `<For>` and the signals want `Send`, and on wasm32
/// without threads the atomic count costs nothing.
type Timeline = RwSignal<Vec<Arc<Bubble>>>;

/// What the timeline shows for an answer to a secret prompt (#20).
const SECRET_ECHO: &str = "••••••••";

#[derive(Debug, Clone)]
enum Bubble {
    /// Operator turn: text plus the images (thumbnails) and text files
    /// (chips) sent with it.
    User { text: String, images: Vec<MediaCard>, files: Vec<FileCard> },
    Assistant(String),
    /// An image that became visible mid-conversation — produced or viewed
    /// by a tool, attached via `/attach`, or replayed from history.
    Media(MediaCard),
    /// A file that became visible: a text file the operator attached, a
    /// file offered for download, or a replay of either.
    File(FileCard),
    /// `kind` ∈ info / warning / error / notification / reconnection /
    /// unspecified — colored accordingly. Mode transitions land here too.
    System { content: String, kind: String },
    Tool {
        name: String,
        is_error: bool,
        /// Raw JSON-as-string from the wire (tool input). Rendered
        /// pretty-printed when the card is expanded.
        input_json: String,
        result: String,
    },
    /// Inert history record of a wizard prompt — the interactive form
    /// lives in `current_setup` / [`SetupOverlay`] above the input bar.
    Setup { prompt: String },
}

/// In-flight wizard step. Set when a `ServerMsg::Setup` arrives and
/// cleared when the operator submits an answer or the brain emits a
/// new Mode / Error. Only the latest setup is interactive — past
/// prompts live in the timeline as `Bubble::Setup`.
#[derive(Clone, Debug)]
struct SetupData {
    /// "text" / "secret" / "selector" / "confirm" — mapped from
    /// `SetupFieldType`; a secret is text the overlay never shows (#20).
    field_type: String,
    prompt: String,
    /// Populated for `field_type == "selector"`.
    options: Vec<String>,
    /// Pre-populates the text input (no-op for selector / confirm).
    default_value: String,
}

// ── Helpers ──────────────────────────────────────────────────────────

/// Build the WS URL relative to the current document.
fn ws_url(seat: Seat) -> String {
    let win = match web_sys::window() {
        Some(w) => w,
        None => return format!("wss://localhost:3345{}", seat.path()),
    };
    let loc = win.location();
    let scheme = match loc.protocol().as_deref() {
        Ok("https:") => "wss",
        _ => "ws",
    };
    let host = loc.host().unwrap_or_default();
    format!("{}://{}{}", scheme, host, seat.path())
}

/// Split a slash line into `(command, args)`. Caller must have verified
/// the line starts with `/`.
fn parse_slash(line: &str) -> (String, String) {
    let (command, args) = embra_tools_core::split_command(line);
    (command.to_string(), args.trim().to_string())
}

/// DOM-find + focus the chat input textarea. Used after closing a
/// sheet that inserted text — keeps the soft keyboard in place and the
/// cursor positioned for follow-up typing.
fn focus_chat_textarea() {
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector(".ci-textarea").ok().flatten())
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
    {
        let _ = el.focus();
    }
}

/// Curated slash-command catalogue for the picker sheet.
///
/// Mirrors the desktop sidebar's `GROUPS` (`app.rs`) — the same eight
/// titles in the same order — minus the four console-local rows: `/ml`
/// and `/guardian-define` open the desktop's multi-line editor (the
/// composer here IS multi-line), and `/media` drives the TUI media pane
/// (the chat UI renders images inline), and `/show-tools` picks how the TUI
/// draws a tool call (the chat UI has its own tool cards). Multi-step wizards such as
/// `/provider --setup` ARE listed: their one-answer-at-a-time prompts
/// render through `SetupOverlay`. Tapping a row types `"{cmd} "` into the
/// composer; the operator appends any argument and sends.
///
/// Pinned by embra-brain's `slash_catalogue_tests`: every dispatcher arm
/// has a row here and every row is an arm; the four console-local commands
/// stay out; the titles follow the sidebar.
const SLASH_GROUPS: &[(&str, &[(&str, &str)])] = &[
    ("Session", &[
        ("/sessions", "list sessions"),
        ("/new", "new session (needs name)"),
        ("/switch", "switch session (needs name)"),
        ("/close", "close current session"),
        ("/sessions delete", "guided delete (needs name)"),
        ("/sessions restore", "restore deleted (needs name)"),
    ]),
    ("Turn", &[
        ("/stop", "stop a stuck turn (use the \u{25a0} button mid-turn)"),
        ("/continue", "send a cut turn's last call once more, with everything it held"),
        ("/iter-cap", "show / set tool iteration cap"),
        ("/show-reasoning", "toggle reasoning panel"),
    ]),
    ("Model", &[
        ("/provider", "show or switch provider"),
        ("/provider --setup", "guided key, model or endpoint setup (needs provider)"),
        ("/model", "show / switch the model"),
        ("/effort", "show / set the active provider's effort"),
        ("/model-wait", "local models: show / set how long a silent server is waited for"),
        ("/native", "native models (experimental): show / install <model> / import / use <model> [<tokens>] / off / context <tokens> / terms [<model>] / accept <model> / remove <model> / cancel"),
        ("/local-ai-gateway", "provider gateway: show / <url> / on / off / reset"),
        ("/embeddings", "semantic similarity: status / on / off"),
        ("/embeddings backfill", "embed nodes that need it"),
    ]),
    ("Media", &[
        ("/attach", "attach a workspace image, document or text file to your next message (needs id or path)"),
        ("/attach list", "show the attachments staged for your next message"),
        ("/attach clear", "drop the staged attachments"),
        ("/download", "download a workspace file to this device (needs path)"),
        ("/image-provider", "image-generation backend: status / gemini / higgsfield / clear"),
        ("/image-provider model", "pick the image model (needs id)"),
        ("/image-provider key", "set / show the image-generation key"),
    ]),
    ("Git & SSH", &[
        ("/git-setup", "show git identity"),
        ("/github-token", "set / show / remove GitHub token"),
        ("/git-token", "set token for a self-hosted git server"),
        ("/ssh-keygen", "SSH key: generate or show / remove / rotate"),
        ("/ssh-copy-id", "the line that lets the SSH key in on a host"),
    ]),
    ("Guardian", &[
        ("/guardian list", "list dynamic tools"),
        ("/guardian status", "tool build status (needs name)"),
        ("/guardian show", "show tool source (needs name)"),
        ("/guardian approve", "approve a proposed tool (needs name)"),
        ("/guardian reject", "reject a proposed tool (needs name)"),
        ("/guardian rebuild", "rebuild unloaded or failed tools (needs name or --all)"),
        ("/guardian delete", "remove tool (needs name)"),
        ("/guardian key brave", "set / remove the Brave Search API key; blank says whether one is set"),
        ("/guardian secret", "a credential the host adds to http_request calls and websocket handshakes to a host (needs host, header, value)"),
        ("/guardian egress", "private hosts the tools may reach: allow / deny <host>, blank lists"),
        ("/guardian connections", "WebSocket connections the tools hold open: blank lists, close <id> | all"),
    ]),
    ("Identity", &[
        ("/soul", "show soul document"),
        ("/identity", "show identity document"),
        ("/mode", "show operating mode + seal status"),
    ]),
    ("System", &[
        ("/status", "system overview"),
        ("/help", "show command help"),
        ("/reboot", "reboot embraOS (/reboot now) or power the machine off (/reboot halt)"),
        ("/backup", "snapshots of STATE and DATA: create, list, restore, delete, upload, status"),
        ("/ca", "certificate authorities: list, import <url|uploads/file> [sha256:…], remove"),
        ("/network", "network cards, the machine's name, the clock and Wi-Fi: static <card> <address>/<prefix> [gateway], dhcp <card>, hostname <name>, time <server>, wifi [join <name> --key <passphrase>], mdns on|off"),
        ("/swarm", "embraOS-Epoch-Swarm (experimental): where the swarm stands; on, off, peers, forget <machine>, open, bound <n>, invite <machine>…|clear, order <machine>…, form <name> <goal>, code confirm|reject, charter, frame, accept [confirm|unjudged], decline, start, pause, resume, leave, promote, expel <member>, void, dismiss, ledger, ledger grant <machine> [<epoch>], ledger fetch <machine> <epoch>, tools, enrich, judge, roll <turns>|auto [<share>]|off|now"),
        ("/qnm", "embraOS-QNM (experimental): what is switched on and how the QNM service stands; on, off; readout|foresight|gate|upkeep on|off switches one of its four parts"),
        ("/update", "check the published release; apply, status, rollback, source, auto"),
        ("/web-token", "the web console's access token (/web-token rotate makes a new one and signs every browser out)"),
        ("/theme", "the look of the web console, this page and the display: pick one for the whole machine"),
        ("/font", "the font and the size of the text of the web console, this page and the display: pick them for the whole machine"),
        ("/license", "the embraOS license: how it stands on this machine, and its whole text"),
        ("/login", "the console login: whether a passphrase is set; set, passphrase or off (the passphrase is asked for)"),
        ("/lock", "lock every console now; after <minutes>|never sets when a console locks itself"),
        ("/feedback-loop", "trigger the feedback loop (experimental)"),
    ]),
];

// `state`, `last_active`, `has_summary` arrive in the JSON but the sheet
// renders `name`, `turn_count` and `provider`. Phase 3 polish will add an
// "active session" highlight (state) and a relative last-active label.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
struct Session {
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    turn_count: u32,
    #[serde(default)]
    last_active: String,
    #[serde(default)]
    has_summary: bool,
    /// The provider the session is pinned to, as `/provider` takes it.
    /// Empty from an embra-web that predates the field.
    #[serde(default)]
    provider: String,
}

/// The operator's name for a provider: the brain's `ProviderKind::label`.
/// A string that is no provider is shown as it came.
fn provider_label(kind: &str) -> &str {
    match kind {
        "anthropic" => "Anthropic",
        "gemini" => "Gemini",
        "openai" => "OpenAI",
        "ollama" => "Ollama",
        "lm_studio" => "LM Studio",
        "native" => "Native (experimental)",
        other => other,
    }
}

#[derive(Debug, Default, Deserialize)]
struct SessionsResp {
    #[serde(default)]
    sessions: Vec<Session>,
    #[serde(default)]
    error: String,
}

/// Fetch `/api/sessions`. Returns the parsed session list or a
/// human-readable error string for the sheet to render.
async fn fetch_sessions() -> Result<Vec<Session>, String> {
    let resp = gloo_net::http::Request::get("/api/sessions")
        .send()
        .await
        .map_err(|e| format!("network: {e}"))?;
    let parsed: SessionsResp = resp
        .json()
        .await
        .map_err(|e| format!("decode: {e}"))?;
    if !parsed.error.is_empty() {
        return Err(parsed.error);
    }
    Ok(parsed.sessions)
}

/// What the top bar says while the model works: the tool that runs, or that
/// the model is thinking, with the minutes it has been waited for once one
/// has passed. A local model can read a long prompt for many minutes, and
/// the label read the same at one minute and at ninety.
fn thinking_text(tool: &str, waited_ms: Option<f64>) -> String {
    if !tool.is_empty() {
        return format!("{tool}…");
    }
    match waited_ms.map(|ms| (ms / 60_000.0).floor()) {
        Some(minutes) if minutes >= 1.0 => format!("thinking… {minutes:.0} min"),
        _ => "thinking…".to_string(),
    }
}

/// What the health chip's class says in words, for a reader who does not
/// see its dot.
fn health_words(class: &str) -> &'static str {
    match class {
        "ct-health up" => "all up",
        "ct-health warn" => "some are down, or their state is not known yet",
        _ => "all are down, or the page is not connected",
    }
}

/// The mark the health chip carries beside its dot: none while all is up,
/// so that a fault is not told by the dot's colour alone.
fn health_mark(class: &str) -> &'static str {
    match class {
        "ct-health up" => "",
        "ct-health warn" => "!",
        _ => "×",
    }
}

/// The word in front of a system bubble: an error and a warning are told
/// by their colour, and by this word as well. A message that already
/// begins by saying what it is ("Brain error: …") gets none.
fn system_kind_word(kind: &str, content: &str) -> &'static str {
    let head: String = content.chars().take(24).collect::<String>().to_ascii_lowercase();
    match kind {
        "error" if !head.contains("error") => "Error: ",
        "warning" if !head.contains("warning") => "Warning: ",
        _ => "",
    }
}

/// Aggregate health from a [`StatusData`] snapshot. Returns one of
/// "up" / "warn" / "down" — drives the topbar health-chip color.
fn services_health(s: &StatusData) -> &'static str {
    if s.services.is_empty() {
        return "warn"; // pre-first-poll
    }
    // `off` is a service the operator switched off on purpose (the provider
    // gateway); it counts against nothing.
    let down = s.services.iter().filter(|svc| matches!(svc.state.as_str(), "down" | "fault")).count();
    match down {
        0 => "up",
        n if n < s.services.len() => "warn",
        _ => "down",
    }
}

// ── One writer ───────────────────────────────────────────────────────

/// What a send does by the page's role: the writer's goes out at once; an
/// observer's waits for the operator to take control (the desktop's two
/// steps: the send, then "Take control").
#[derive(Debug, PartialEq, Eq)]
enum SendStep {
    Send,
    AskForControl,
}

/// Whether a text in the composer is the answer to a masked question: the
/// brain takes the page's next text for it, wherever it was typed. A command
/// is one there too.
fn answers_a_mask(asked: Option<&SetupData>, text: &str) -> bool {
    asked.is_some_and(|asked| asked.field_type == "secret") && !text.is_empty() && !text.starts_with('/')
}

/// The command that was typed into a question's own field, where it is one as in
/// the message box. What is typed under a mask is never one, since a passphrase
/// can begin with a slash, and the buttons of a list are not asked: a model
/// server can name a model by its path.
fn command_in_a_form(text: &str, secret: bool) -> Option<(String, String)> {
    (!secret && text.starts_with('/')).then(|| parse_slash(text))
}

fn send_step(writes: bool) -> SendStep {
    if writes { SendStep::Send } else { SendStep::AskForControl }
}

/// A send that waits for the takeover: what the operator asked for.
#[derive(Clone)]
enum Held {
    /// The composer's text and attachments, as they stand.
    Composer,
    /// A command from a sheet.
    Slash(String, String),
    /// A question's answer, and whether it is a secret.
    Answer(String, bool),
}

// ── One conversation ─────────────────────────────────────────────────

/// One conversation on a page: what it shows, what is being typed into
/// it, and the socket it runs on. Every part is a signal, so the value is
/// `Copy` and the closures of a view take it whole.
#[derive(Clone, Copy)]
pub struct Chat {
    messages: Timeline,
    /// Live-streaming assistant text — flushed to a Bubble::Assistant
    /// on Done. Cleared on each new turn.
    streaming: RwSignal<String>,
    connected: RwSignal<bool>,
    thinking: RwSignal<bool>,
    thinking_tool: RwSignal<String>,
    session_name: RwSignal<String>,
    input: RwSignal<String>,
    /// Phase 3b — live reasoning shard accumulator. Cleared on Done /
    /// Error / Mode / user submit / reconnect (matches the TUI
    /// expression-panel contract; never persisted client-side per
    /// REASONING-STREAM-01).
    reasoning: RwSignal<String>,
    /// Phase 3c — interactive wizard prompt overlay state.
    current_setup: RwSignal<Option<SetupData>>,
    /// Whether this page writes (`ServerMsg::Role`); until the first role
    /// frame it is taken to, and embra-web refuses an observer's send anyway.
    writes: RwSignal<bool>,
    /// The send that waits for the operator to take control, and its sheet.
    held: RwSignal<Option<Held>>,
    takeover_open: RwSignal<bool>,
    /// Media wave: images picked/pasted/dropped into the composer.
    pending: RwSignal<Vec<PendingAttachment>>,
    next_local_id: RwSignal<u32>,
    /// Outbound sender — replaced on each WS reconnect cycle. A signal
    /// (rather than Rc<RefCell<...>>) so the value stays `Copy`.
    /// `UnboundedSender<ClientMsg>` is Send+Sync+'static which is the
    /// storage requirement here.
    outbound: RwSignal<Option<mpsc::UnboundedSender<ClientMsg>>>,
    /// What the timeline holds of its session, across reconnects. Nothing
    /// is drawn from it.
    catchup: StoredValue<Catchup>,
    /// The mode the brain last named to this connection (`ServerMsg::Mode`'s
    /// `to`), empty before the first: a move into another mode ends the
    /// setup's question, a status line in the same mode does not.
    mode: StoredValue<String>,
}

/// Whether a mode frame moves the page into another mode than `was`. A
/// move ends the question of the mode before (the first boot's setup
/// another console finished); a status line in the same mode keeps a
/// question this page was asked (`/provider --setup`'s steps), which the
/// brain answers with this page's next message alone.
fn moves_the_mode(was: &str, to: &str) -> bool {
    was != to
}

/// Ends a conversation's socket task when the view that started it is
/// gone. The phone's page never is; a pane comes and goes with the view it
/// is in, and its signals go with it: the task reads none of them after
/// this says so.
struct Stop {
    stopped: Arc<AtomicBool>,
    woken: mpsc::UnboundedReceiver<()>,
}

impl Stop {
    fn is_set(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

impl Chat {
    /// A conversation of which nothing is known yet, on a page that writes
    /// or only reads.
    fn new(writes: bool) -> Chat {
        Chat {
            messages: RwSignal::new(Vec::new()),
            streaming: RwSignal::new(String::new()),
            connected: RwSignal::new(false),
            thinking: RwSignal::new(false),
            thinking_tool: RwSignal::new(String::new()),
            session_name: RwSignal::new(String::new()),
            input: RwSignal::new(String::new()),
            reasoning: RwSignal::new(String::new()),
            current_setup: RwSignal::new(None::<SetupData>),
            writes: RwSignal::new(writes),
            held: RwSignal::new(None::<Held>),
            takeover_open: RwSignal::new(false),
            pending: RwSignal::new(Vec::<PendingAttachment>::new()),
            next_local_id: RwSignal::new(0u32),
            outbound: RwSignal::new(None::<mpsc::UnboundedSender<ClientMsg>>),
            catchup: StoredValue::new(Catchup::default()),
            mode: StoredValue::new(String::new()),
        }
    }

    /// A conversation's state, and its socket in `seat`: opened once the
    /// view that calls this is on the page, kept open across reconnects,
    /// and closed when that view is gone.
    fn start(seat: Seat) -> Chat {
        // A reading seat never writes, and is told of no role.
        let chat = Chat::new(!seat.reading);
        let stopped = Arc::new(AtomicBool::new(false));
        let (wake, woken) = mpsc::unbounded::<()>();
        let mut stop = Some(Stop { stopped: stopped.clone(), woken });
        Effect::new(move |_| {
            if let Some(stop) = stop.take() {
                spawn_local(run_ws_forever(chat, seat, stop));
            }
        });
        on_cleanup(move || {
            stopped.store(true, Ordering::SeqCst);
            let _ = wake.unbounded_send(());
        });
        chat
    }

    /// The composer's text and what was picked for it, sent: a message, or
    /// a command when it starts with a slash. While this page observes it
    /// first asks for control.
    fn send_msg(self) {
        let Chat { messages, input, reasoning, current_setup, writes, held, takeover_open, pending, outbound, catchup, .. } = self;
        if send_step(writes.get_untracked()) == SendStep::AskForControl {
            held.set(Some(Held::Composer));
            takeover_open.set(true);
            return;
        }
        let text = input.get();
        let trimmed = text.trim();
        // A key or a passphrase is marked on the wire and masked in the
        // timeline whether the form or the composer sends it. What was
        // picked waits for the next message.
        if current_setup.with_untracked(|asked| answers_a_mask(asked.as_ref(), trimmed)) {
            input.set(String::new());
            self.send_text(trimmed.to_string(), true);
            return;
        }
        // Uploaded images and text files ride with this message; a failed
        // or still-uploading pick blocks the send until removed/finished.
        let ready: Vec<MediaCard> = pending.with_untracked(|p| {
            p.iter().filter_map(|a| a.media.clone()).collect()
        });
        let ready_files: Vec<FileCard> = pending.with_untracked(|p| {
            p.iter().filter_map(|a| a.file.clone()).collect()
        });
        let blocked = pending.with_untracked(|p| p.iter().any(|a| a.media.is_none() && a.file.is_none()));
        if blocked || (trimmed.is_empty() && ready.is_empty() && ready_files.is_empty()) {
            return;
        }
        let is_slash = trimmed.starts_with('/');
        let sent_images: Vec<MediaCard> = if is_slash { Vec::new() } else { ready };
        let sent_files: Vec<FileCard> = if is_slash { Vec::new() } else { ready_files };
        let msg = if let Some(rest) = trimmed.strip_prefix('/') {
            let (cmd, args) = parse_slash(&format!("/{rest}"));
            ClientMsg::Slash { command: cmd, args }
        } else {
            ClientMsg::Msg {
                text: trimmed.to_string(),
                attachment_ids: sent_images.iter().map(|c| c.id.clone()).collect(),
                file_paths: sent_files.iter().map(|f| f.path.clone()).collect(),
                secret: false,
            }
        };
        if !is_slash {
            pending.update(|p| {
                revoke_previews(p);
                p.clear();
            });
        }
        // Local echo for user text + slashes — server doesn't reflect
        // the user turn back on the Converse stream, so the timeline
        // would otherwise skip what the operator typed.
        if let ClientMsg::Msg { text, .. } = &msg {
            messages.update(|m| m.push(Arc::new(Bubble::User { text: text.clone(), images: sent_images.clone(), files: sent_files.clone() })));
            catchup.update_value(|c| c.drawn_live(text));
        } else if let ClientMsg::Slash { command, args } = &msg {
            let display = if args.is_empty() {
                command.clone()
            } else {
                format!("{command} {args}")
            };
            // A token or a key on the command line is echoed masked (#20).
            let display = embra_tools_core::mask_secret_argument(&display);
            messages.update(|m| m.push(Arc::new(Bubble::User { text: display, images: Vec::new(), files: Vec::new() })));
        }
        if let Some(tx) = outbound.get_untracked() {
            let _ = tx.unbounded_send(msg);
        }
        input.set(String::new());
        // New turn → any in-flight reasoning shard from the previous
        // turn is stale. Mirror what the brain will do server-side.
        reasoning.set(String::new());
    }

    /// A command from a sheet. Mirrors `send_msg`'s local echo and send,
    /// with the command and its arguments given.
    fn dispatch_slash(self, command: String, args: String) {
        let Chat { messages, reasoning, writes, held, takeover_open, outbound, .. } = self;
        if send_step(writes.get_untracked()) == SendStep::AskForControl {
            held.set(Some(Held::Slash(command, args)));
            takeover_open.set(true);
            return;
        }
        let display = if args.is_empty() {
            command.clone()
        } else {
            format!("{command} {args}")
        };
        let display = embra_tools_core::mask_secret_argument(&display);
        messages.update(|m| m.push(Arc::new(Bubble::User { text: display, images: Vec::new(), files: Vec::new() })));
        if let Some(tx) = outbound.get_untracked() {
            let _ = tx.unbounded_send(ClientMsg::Slash { command, args });
        }
        reasoning.set(String::new());
    }

    /// A wizard's answer: a plain message on the wire, as if it had been
    /// typed into the composer. Echoed beside the wizard's prompt, a secret
    /// as its mask, and marked as one on the wire. The form goes with the
    /// answer: one that is held back leaves it, since the question stands.
    fn send_text(self, text: String, secret: bool) {
        let Chat { messages, reasoning, writes, held, takeover_open, outbound, .. } = self;
        if text.is_empty() {
            return;
        }
        if send_step(writes.get_untracked()) == SendStep::AskForControl {
            held.set(Some(Held::Answer(text, secret)));
            takeover_open.set(true);
            return;
        }
        // A secret's echo is the mask: the value never enters the timeline.
        let shown = if secret { SECRET_ECHO.to_string() } else { text.clone() };
        messages.update(|m| m.push(Arc::new(Bubble::User { text: shown, images: Vec::new(), files: Vec::new() })));
        if let Some(tx) = outbound.get_untracked() {
            let _ = tx.unbounded_send(ClientMsg::Msg { text, attachment_ids: Vec::new(), file_paths: Vec::new(), secret });
        }
        reasoning.set(String::new());
        self.end_question();
    }

    /// The question this page was asked is over, or was answered by its
    /// form. What stands in the composer under its mask goes with it, as at
    /// the terminal: the next Send would carry it as a message, in clear.
    fn end_question(self) {
        let Chat { input, current_setup, .. } = self;
        if current_setup.with_untracked(|asked| input.with_untracked(|text| answers_a_mask(asked.as_ref(), text.trim()))) {
            input.set(String::new());
        }
        current_setup.set(None);
    }

    /// "Take control": the takeover goes out first, then what was held, in
    /// that order on the one socket, so the message reaches the brain from
    /// the writer. The role frame that follows confirms the role.
    fn take_control(self) {
        let Chat { writes, held, takeover_open, outbound, .. } = self;
        if let Some(tx) = outbound.get_untracked() {
            let _ = tx.unbounded_send(ClientMsg::Takeover);
        }
        writes.set(true);
        takeover_open.set(false);
        match held.get_untracked() {
            Some(Held::Composer) => self.send_msg(),
            Some(Held::Slash(command, args)) => self.dispatch_slash(command, args),
            Some(Held::Answer(text, secret)) => self.send_text(text, secret),
            None => {}
        }
        held.set(None);
    }

    fn keep_observing(self) {
        let Chat { held, takeover_open, .. } = self;
        held.set(None);
        takeover_open.set(false);
    }
}

// ── ChatApp root ─────────────────────────────────────────────────────

#[component]
pub fn ChatApp() -> impl IntoView {
    let chat = Chat::start(Seat::CONSOLE);
    let Chat { messages, streaming, connected, thinking, thinking_tool, session_name, input, reasoning, current_setup, writes, takeover_open, pending, next_local_id, .. } = chat;
    // Phase 2 bottom sheets — only one open at a time.
    let sessions_open = RwSignal::new(false);
    let slashes_open = RwSignal::new(false);
    let services_open = RwSignal::new(false);
    let theme_open = RwSignal::new(false);
    let font_open = RwSignal::new(false);
    let reasoning_open = RwSignal::new(false);
    // Service-health snapshot (5 s poll loop shared with the desktop UI).
    let status = use_status();
    // The full-screen viewer. The lightbox signal rides Leptos context so
    // media bubbles deep in the keyed list can open it.
    let lightbox = RwSignal::new(None::<MediaCard>);
    provide_context(lightbox);

    let send_msg = move || chat.send_msg();
    let dispatch_slash = move |command: String, args: String| chat.dispatch_slash(command, args);
    let send_text = move |text: String, secret: bool| chat.send_text(text, secret);
    let take_control = move || chat.take_control();
    let keep_observing = move || chat.keep_observing();

    let on_dragover = move |e: leptos::ev::DragEvent| {
        e.prevent_default();
    };
    let on_drop = move |e: leptos::ev::DragEvent| {
        e.prevent_default();
        let files = e.data_transfer().and_then(|dt| dt.files());
        queue_files(files, pending, session_name, next_local_id, input);
    };

    view! {
        <div class="chat-app" on:dragover=on_dragover on:drop=on_drop>
            <ChatTopBar
                connected
                writes
                takeover_open
                thinking
                thinking_tool
                session_name
                status
                sessions_open
                services_open
                reasoning
                reasoning_open
            />
            <ChatScroll messages streaming />
            <SetupOverlay current_setup on_submit=send_text on_command=dispatch_slash />
            <ChatInput input connected slashes_open pending next_local_id session_name messages
                busy=Signal::derive(move || !streaming.with(|s| s.is_empty()) || thinking.get())
                on_send=send_msg />

            // ── Lightbox (full-size image viewer) ─────────────────
            {move || lightbox.get().map(|card| {
                let url = card.url.clone();
                let caption = format!("{} · {}×{} · {} KB", card.name, card.width, card.height, card.byte_size / 1024);
                view! {
                    <div class="lightbox" on:click=move |_| lightbox.set(None)>
                        <img class="lightbox-img" src=url alt=card.name.clone() />
                        <div class="lightbox-cap">{caption}" — tap to close"</div>
                    </div>
                }
            })}

            // ── Sessions sheet ─────────────────────────────────────
            {move || sessions_open.get().then(|| {
                // Per-render local state (fresh each open → re-fetches).
                let sessions = RwSignal::new(Vec::<Session>::new());
                let loading = RwSignal::new(true);
                let error = RwSignal::new(String::new());
                let new_name = RwSignal::new(String::new());

                spawn_local(async move {
                    match fetch_sessions().await {
                        Ok(s) => sessions.set(s),
                        Err(e) => error.set(e),
                    }
                    loading.set(false);
                });

                let create = move || {
                    let name = new_name.get();
                    let trimmed = name.trim();
                    if trimmed.is_empty() {
                        return;
                    }
                    dispatch_slash("/new".to_string(), trimmed.to_string());
                    new_name.set(String::new());
                    sessions_open.set(false);
                };

                view! {
                    <div class="sheet-bg" on:click=move |_| sessions_open.set(false)>
                        <div class="sheet" on:click=move |e: MouseEvent| e.stop_propagation()>
                            <div class="sheet-head">
                                <span class="sheet-title">"Sessions"</span>
                                <button class="sheet-close"
                                    on:click=move |_| sessions_open.set(false)>"×"</button>
                            </div>
                            <div class="sheet-body">
                                <div class="sheet-newrow">
                                    <input class="sheet-input" type="text"
                                        placeholder="new session name…"
                                        prop:value=move || new_name.get()
                                        on:input=move |e| new_name.set(event_target_value(&e))
                                        on:keydown=move |e: KeyboardEvent| {
                                            if e.key() == "Enter" {
                                                e.prevent_default();
                                                create();
                                            }
                                        } />
                                    <button class="sheet-action"
                                        on:click=move |_| create()>"+ Create"</button>
                                </div>
                                <div class="sheet-section">"Existing"</div>
                                {move || {
                                    if loading.get() {
                                        view! { <div class="sheet-empty">"Loading…"</div> }.into_any()
                                    } else if !error.get().is_empty() {
                                        view! { <div class="sheet-empty err">{error.get()}</div> }.into_any()
                                    } else if sessions.get().is_empty() {
                                        view! { <div class="sheet-empty">"No sessions yet."</div> }.into_any()
                                    } else {
                                        view! {
                                            <>
                                                {sessions.get().into_iter().map(|s| {
                                                    let name = s.name.clone();
                                                    let display_name = s.name.clone();
                                                    let provider = if s.provider.is_empty() {
                                                        String::new()
                                                    } else {
                                                        format!(" · {}", provider_label(&s.provider))
                                                    };
                                                    let meta = format!(
                                                        "{} turn{}{}",
                                                        s.turn_count,
                                                        if s.turn_count == 1 { "" } else { "s" },
                                                        provider,
                                                    );
                                                    // Highlight the row that matches the current
                                                    // session_name (set by the frame that heads a
                                                    // replay of the session's history). Empty
                                                    // session_name → no highlight on any row.
                                                    let current = session_name.get_untracked();
                                                    let row_class = if !current.is_empty() && current == s.name {
                                                        "sheet-row session active"
                                                    } else {
                                                        "sheet-row session"
                                                    };
                                                    view! {
                                                        <div class=row_class
                                                            on:click=move |_| {
                                                                dispatch_slash(
                                                                    "/switch".to_string(),
                                                                    name.clone(),
                                                                );
                                                                sessions_open.set(false);
                                                            }>
                                                            <span class="row-name">{display_name}</span>
                                                            <span class="row-meta">{meta}</span>
                                                        </div>
                                                    }
                                                }).collect_view()}
                                            </>
                                        }.into_any()
                                    }
                                }}
                            </div>
                        </div>
                    </div>
                }
            })}

            // ── Slash picker sheet ─────────────────────────────────
            {move || slashes_open.get().then(|| view! {
                <div class="sheet-bg" on:click=move |_| slashes_open.set(false)>
                    <div class="sheet" on:click=move |e: MouseEvent| e.stop_propagation()>
                        <div class="sheet-head">
                            <span class="sheet-title">"Slash commands"</span>
                            <button class="sheet-close"
                                on:click=move |_| slashes_open.set(false)>"×"</button>
                        </div>
                        <div class="sheet-body">
                            // The swarm page (embraOS-Epoch-Swarm, experimental),
                            // on its own port of this machine.
                            {move || status.with(crate::swarm::url_from_console).map(|url| view! {
                                <a class="sheet-row to-swarm" href=url>
                                    <span class="row-cmd">"Epoch Swarm"</span>
                                    <span class="row-hint">"The swarm page (experimental), on its own port"</span>
                                </a>
                            })}
                            {SLASH_GROUPS.iter().map(|(title, cmds)| view! {
                                <>
                                    <div class="sheet-section">{*title}</div>
                                    {cmds.iter().map(|(cmd, hint)| {
                                        let cmd = *cmd;
                                        let hint = *hint;
                                        view! {
                                            <div class="sheet-row slash"
                                                on:click=move |_| {
                                                    slashes_open.set(false);
                                                    // The theme and the font each have a picker
                                                    // of their own, which types nothing.
                                                    if cmd == "/theme" {
                                                        theme_open.set(true);
                                                        return;
                                                    }
                                                    if cmd == "/font" {
                                                        font_open.set(true);
                                                        return;
                                                    }
                                                    input.set(format!("{cmd} "));
                                                    focus_chat_textarea();
                                                }>
                                                <span class="row-cmd">{cmd}</span>
                                                <span class="row-hint">{hint}</span>
                                            </div>
                                        }
                                    }).collect_view()}
                                </>
                            }).collect_view()}
                        </div>
                    </div>
                </div>
            })}

            // ── Takeover sheet: the desktop's two steps ───────────
            {move || takeover_open.get().then(|| view! {
                <div class="sheet-bg" on:click=move |_| keep_observing()>
                    <div class="sheet" on:click=move |e: MouseEvent| e.stop_propagation()>
                        <div class="sheet-head">
                            <span class="sheet-title">"Take control of the console?"</span>
                            <button class="sheet-close"
                                on:click=move |_| keep_observing()>"×"</button>
                        </div>
                        <div class="sheet-body">
                            <div class="sheet-empty">
                                "Another console writes now. It becomes read-only, and this one sends."
                            </div>
                            <div class="sheet-newrow">
                                <button class="sheet-action"
                                    on:click=move |_| keep_observing()>"Cancel"</button>
                                <button class="sheet-action"
                                    on:click=move |_| take_control()>"Take control"</button>
                            </div>
                        </div>
                    </div>
                </div>
            })}

            // ── Theme sheet ────────────────────────────────────────
            {move || theme_open.get().then(|| view! { <crate::theme::ThemePicker open=theme_open sheet=true /> })}
            {move || font_open.get().then(|| view! { <crate::font::FontPicker open=font_open sheet=true /> })}

            // ── Services sheet ─────────────────────────────────────
            {move || services_open.get().then(|| view! {
                <div class="sheet-bg" on:click=move |_| services_open.set(false)>
                    <div class="sheet" on:click=move |e: MouseEvent| e.stop_propagation()>
                        <div class="sheet-head">
                            <span class="sheet-title">"Services"</span>
                            <button class="sheet-close"
                                on:click=move |_| services_open.set(false)>"×"</button>
                        </div>
                        <div class="sheet-body">
                            <div class="sheet-row svc connection">
                                <span class="row-cmd">"WebSocket /ws/chat"</span>
                                {move || if connected.get() {
                                    view! { <span class="row-state up">"connected"</span> }.into_any()
                                } else {
                                    view! { <span class="row-state down">"disconnected"</span> }.into_any()
                                }}
                            </div>
                            {use_context::<crate::login::LoginSet>().is_some_and(|s| s.0).then(|| view! {
                                <div class="sheet-row svc login">
                                    <span class="row-cmd">"Console login: a passphrase is set"</span>
                                    <button class="sheet-action"
                                        on:click=move |_| crate::login::lock_now()>"Lock"</button>
                                </div>
                            })}
                            <div class="sheet-row svc role">
                                {move || if writes.get() {
                                    view! { <span class="row-cmd">"This console writes"</span> }.into_any()
                                } else {
                                    view! {
                                        <span class="row-cmd">"This console observes: another one writes"</span>
                                        <button class="sheet-action"
                                            on:click=move |_| {
                                                services_open.set(false);
                                                takeover_open.set(true);
                                            }>"Take control"</button>
                                    }.into_any()
                                }}
                            </div>
                            <div class="sheet-section">"Backend services"</div>
                            {move || {
                                let svcs = status.get().services;
                                if svcs.is_empty() {
                                    view! { <div class="sheet-empty">"Loading…"</div> }.into_any()
                                } else {
                                    view! {
                                        <>
                                            {svcs.into_iter().map(|s| {
                                                let state_class = match s.state.as_str() {
                                                    "up" => "row-state up",
                                                    "off" => "row-state off",
                                                    _ => "row-state down",
                                                };
                                                view! {
                                                    <div class="sheet-row svc"
                                                        title=s.detail.clone()>
                                                        <span class="row-cmd">{s.name}</span>
                                                        <span class=state_class>{s.state}</span>
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </>
                                    }.into_any()
                                }
                            }}
                        </div>
                    </div>
                </div>
            })}

            // ── Reasoning sheet ────────────────────────────────────
            {move || reasoning_open.get().then(|| view! {
                <div class="sheet-bg" on:click=move |_| reasoning_open.set(false)>
                    <div class="sheet reasoning-sheet"
                        on:click=move |e: MouseEvent| e.stop_propagation()>
                        <div class="sheet-head">
                            <span class="sheet-title">"Live reasoning"</span>
                            <button class="sheet-close"
                                on:click=move |_| reasoning_open.set(false)>"×"</button>
                        </div>
                        <div class="sheet-body">
                            <pre class="reasoning-text">{move || {
                                let r = reasoning.get();
                                if r.is_empty() { "(no reasoning to show)".to_string() } else { r }
                            }}</pre>
                        </div>
                    </div>
                </div>
            })}
        </div>
    }
}

// ── The pane ─────────────────────────────────────────────────────────

/// What the pane says in the reading seat, in place of a composer.
const READING_LINE: &str = "This instance is a member of the epoch: its conversation is the epoch's, and the swarm's turns are written into it. It is shown here, and nothing is typed into it. The commands of the console still run there: /swarm pause holds this instance's swarm turns, /swarm leave leaves the epoch.";

/// The conversation inside another page: the swarm page's pane
/// (embraOS-Epoch-Swarm, experimental). `reading` is whether the
/// conversation is read here and not written, which is so on an instance
/// that is a member of an epoch. It is a signal: an instance that takes
/// the lead writes, and the pane takes its other seat on a new socket.
#[component]
pub fn ChatPane(#[prop(into)] reading: Signal<bool>) -> impl IntoView {
    // The seat is fixed for a socket's life: another seat is another pane.
    let seat = Memo::new(move |_| reading.get());
    view! {
        {move || {
            let reading = seat.get();
            view! { <PaneBody reading /> }
        }}
    }
}

/// One seat's pane: a slim head, the timeline, and for a console's seat
/// the composer. No top bar and no sheet of its own: the page it is in
/// has the theme, the font and the lock.
#[component]
fn PaneBody(reading: bool) -> impl IntoView {
    let chat = Chat::start(if reading { Seat::READING } else { Seat::CONSOLE });
    let Chat { messages, streaming, connected, thinking, thinking_tool, session_name, input, current_setup, writes, takeover_open, pending, next_local_id, .. } = chat;
    let lightbox = RwSignal::new(None::<MediaCard>);
    provide_context(lightbox);
    // The composer's slash button opens the phone page's sheet, which a
    // pane does not have: the stylesheet takes the button away, and a
    // command is typed.
    let slashes_open = RwSignal::new(false);
    let state = move || {
        if !connected.get() {
            "not connected".to_string()
        } else if thinking.get() {
            thinking_text(&thinking_tool.get(), None)
        } else {
            String::new()
        }
    };
    view! {
        <div class="chat-app pane" class:reading=reading>
            <div class="pane-head">
                <b class="pane-title">"Conversation"</b>
                <span class="pane-session">{move || session_name.get()}</span>
                <span class="pane-state" class:down=move || !connected.get() role="status">{state}</span>
                // While another console writes: said in words, with the two steps to take control.
                {(!reading).then(|| view! {
                    {move || (connected.get() && !writes.get() && !takeover_open.get()).then(|| view! {
                        <button type="button" class="ct-observing" title="Another console writes; press to take control"
                            on:click=move |_| takeover_open.set(true)>"observing"</button>
                    })}
                })}
            </div>
            <ChatScroll messages streaming />
            {if reading {
                view! { <p class="pane-reading">{READING_LINE}</p> }.into_any()
            } else {
                view! {
                    {move || takeover_open.get().then(|| view! {
                        <div class="pane-takeover" role="alertdialog" aria-label="Take control">
                            <span>"Another console writes this conversation. Taking control here makes that one observe."</span>
                            <button type="button" class="btn" on:click=move |_| chat.take_control()>"Take control"</button>
                            <button type="button" class="btn ghost" on:click=move |_| chat.keep_observing()>"Not now"</button>
                        </div>
                    })}
                    <SetupOverlay current_setup on_submit=move |text: String, secret: bool| chat.send_text(text, secret)
                        on_command=move |command: String, args: String| chat.dispatch_slash(command, args) />
                    <ChatInput input connected slashes_open pending next_local_id session_name messages
                        busy=Signal::derive(move || !streaming.with(|s| s.is_empty()) || thinking.get())
                        on_send=move || chat.send_msg()
                        pane=true />
                }.into_any()
            }}
            {move || lightbox.get().map(|card| {
                let url = card.url.clone();
                let caption = format!("{} · {}×{} · {} KB", card.name, card.width, card.height, card.byte_size / 1024);
                view! {
                    <div class="lightbox" on:click=move |_| lightbox.set(None)>
                        <img class="lightbox-img" src=url alt=card.name.clone() />
                        <div class="lightbox-cap">{caption}" — press to close"</div>
                    </div>
                }
            })}
        </div>
    }
}

// ── WS task ──────────────────────────────────────────────────────────

/// The socket of one conversation, for as long as its view is on the
/// page. The reasoning text stays its own signal so it can never reach the
/// timeline.
async fn run_ws_forever(chat: Chat, seat: Seat, mut stop: Stop) {
    let Chat { outbound, connected, thinking, streaming, reasoning, mode, .. } = chat;
    let mut backoff_ms: u32 = 1000;
    loop {
        if stop.is_set() {
            return;
        }
        let (tx, rx) = mpsc::unbounded::<ClientMsg>();
        outbound.set(Some(tx));

        let exit = run_ws_once(rx, chat, seat, &mut stop).await;
        // The view is gone, and its signals with it: nothing more is read
        // or told. The socket closed when its two halves were dropped.
        if matches!(exit, ExitReason::Stopped) || stop.is_set() {
            return;
        }

        outbound.set(None);
        connected.set(false);
        thinking.set(false);
        // The reasoning and the partial text of the turn that was running
        // went with the connection as well: the turn's reply comes whole
        // with its end (the mirror), or with the replay of the next attach.
        reasoning.set(String::new());
        streaming.set(String::new());
        // A stale in-flight wizard step belongs to the dead connection, and
        // so does the mode it named: the next connection names its own.
        chat.end_question();
        mode.set_value(String::new());

        match exit {
            ExitReason::Ok => {
                backoff_ms = 1000;
            }
            ExitReason::Err(e) => {
                web_sys::console::warn_1(
                    &format!("/ws/chat connection ended: {e}").into(),
                );
            }
            ExitReason::Stopped => return,
        }

        // A handshake the login refused ends with no close code of its
        // own: whether the console is locked is asked before the next try.
        if crate::login::fetch_state().await.is_some_and(|s| !s.open) {
            crate::login::reload();
            return;
        }
        TimeoutFuture::new(backoff_ms).await;
        backoff_ms = (backoff_ms * 2).min(10_000);
    }
}

enum ExitReason {
    Ok,
    Err(String),
    /// The view that held the conversation is gone.
    Stopped,
}

async fn run_ws_once(mut rx: mpsc::UnboundedReceiver<ClientMsg>, chat: Chat, seat: Seat, stop: &mut Stop) -> ExitReason {
    let Chat { connected, writes, .. } = chat;
    let ws = match WebSocket::open(&ws_url(seat)) {
        Ok(ws) => ws,
        Err(e) => return ExitReason::Err(format!("open: {e:?}")),
    };
    connected.set(true);

    // On attach the brain replays the whole session history as a series
    // of `kind:"reconnection"` System frames; what of it is drawn is the
    // catch-up's to say (`Catchup`), across every connection of the page.

    let (mut sink, mut stream) = ws.split();

    // Attach on connect — empty session = restore most recent active.
    // On EVERY open, a reconnect included, and that stays: after a brain
    // restart the session has to be found again, and a reloaded tab needs
    // its history. A resume briefing that fires too often is held back in
    // the brain, which knows when the last one was; not here.
    let attach_json =
        serde_json::to_string(&ClientMsg::Attach {
            session: String::new(),
            mirror: true,
        })
        .expect("ClientMsg always serializes");
    if let Err(e) = sink.send(WsMessage::Text(attach_json)).await {
        return ExitReason::Err(format!("attach: {e:?}"));
    }

    // Outbound pump (rx → sink) lives as long as `rx` does. When the
    // outer loop drops the `tx` half (on reconnect or component drop),
    // `rx.next()` returns None and this task exits cleanly.
    spawn_local(async move {
        while let Some(msg) = rx.next().await {
            let Ok(json) = serde_json::to_string(&msg) else {
                continue;
            };
            if sink.send(WsMessage::Text(json)).await.is_err() {
                break;
            }
        }
    });

    // Inbound: stream → signals, until the socket ends or the view that
    // holds the conversation is gone.
    loop {
        let msg = match futures::future::select(stream.next(), stop.woken.next()).await {
            futures::future::Either::Left((Some(msg), _)) => msg,
            futures::future::Either::Left((None, _)) => break,
            futures::future::Either::Right(_) => return ExitReason::Stopped,
        };
        // A frame that arrived with the view's end is for nobody.
        if stop.is_set() {
            return ExitReason::Stopped;
        }
        match msg {
            Ok(WsMessage::Text(t)) => {
                let Ok(srv) = serde_json::from_str::<ServerMsg>(&t) else {
                    web_sys::console::warn_1(
                        &format!("bad server msg JSON: {t}").into(),
                    );
                    continue;
                };
                // The page's role: nothing of the timeline.
                if let ServerMsg::Role { role, .. } = &srv {
                    writes.set(role == "writer");
                    continue;
                }
                handle_server_msg(srv, chat);
            }
            Ok(WsMessage::Bytes(_)) => {
                // /ws/chat is text-only; ignore stray binary.
            }
            // The console login ended this browser's session.
            Err(gloo_net::websocket::WebSocketError::ConnectionClose(close)) if close.code == crate::login::LOCK_CLOSE_CODE => {
                crate::login::reload();
                return ExitReason::Ok;
            }
            Err(e) => return ExitReason::Err(format!("recv: {e:?}")),
        }
    }
    ExitReason::Ok
}

/// Whether an offered file's download starts by itself on this page: where
/// its operator writes, and never on the machine's own display, where a
/// file has nowhere to go. It is the terminal page's rule (the writer tab
/// fetches it, the others keep the link). A page that reads, as a member's
/// pane reads its swarm turns, keeps the card with its link: every browser
/// that showed the pane saved the file by itself before.
fn offer_downloads_by_itself(writes: bool, kiosk: bool) -> bool {
    writes && !kiosk
}

fn handle_server_msg(srv: ServerMsg, chat: Chat) {
    let Chat { messages, streaming, thinking, thinking_tool, session_name, reasoning, current_setup, writes, catchup, mode, .. } = chat;
    // The transcript-reset frame heads every history replay (an attach, a
    // /switch, a /new, a move of every console) and names the session.
    // Another session than the one shown: the timeline starts over and the
    // replay that follows renders. The same session (a reconnect): the
    // timeline stays, and the replay draws only the rows it lacks.
    if let ServerMsg::System { kind, content } = &srv
        && kind == "reset"
    {
        let empty = messages.with_untracked(|m| m.is_empty());
        if catchup.try_update_value(|c| c.reset(content, empty)).unwrap_or(true) {
            messages.set(Vec::new());
            streaming.set(String::new());
        }
        session_name.set(content.clone());
        return;
    }
    // How many messages the history holds: no bubble.
    if let ServerMsg::System { kind, content } = &srv
        && kind == "history_length"
    {
        catchup.update_value(|c| c.length(content));
        return;
    }
    // A replayed row is drawn when the timeline lacks it; the attach's
    // notice, unless the replay was a reconnect's (`Catchup`).
    if let ServerMsg::System { kind, content } = &srv
        && kind == "reconnection"
    {
        let user = content.strip_prefix("[user] ");
        let draw = if user.is_some() || content.starts_with("[assistant] ") {
            catchup.try_update_value(|c| c.row(user)).unwrap_or(true)
        } else {
            catchup.with_value(|c| c.notice())
        };
        if !draw {
            return;
        }
    }
    match srv {
        ServerMsg::Token { text } => {
            streaming.update(|s| s.push_str(&text));
        }
        ServerMsg::Done { text } => {
            // Prefer the brain's full_response when non-empty (canonical
            // assembled answer); fall back to the streaming accumulator
            // for resilience against an empty `done.text`.
            let final_text = if !text.is_empty() {
                text
            } else {
                streaming.get_untracked()
            };
            // Trim-guard, not just is_empty: a turn that ends with only a
            // tool call (no prose) can yield a whitespace-only response,
            // which would otherwise render as a visible empty assistant
            // bubble. Push the untrimmed text to preserve intentional
            // formatting; gate only on whether anything is visible.
            if !final_text.trim().is_empty() {
                messages.update(|m| m.push(Arc::new(Bubble::Assistant(final_text))));
            }
            streaming.set(String::new());
            thinking.set(false);
            thinking_tool.set(String::new());
            // Per REASONING-STREAM-01: reasoning is per-turn, cleared on
            // response completion (same as TUI expression-panel).
            reasoning.set(String::new());
        }
        ServerMsg::System { content, kind } => {
            // Reconnection briefings can be long — keep them but render
            // visually muted. No text of a system row names the session:
            // the reset frame does, and a job's report or a command's
            // answer can hold a line of a log that names another one.
            //
            // Errors terminate the turn just like Done; clear reasoning
            // so a stale shard doesn't outlive its turn.
            if kind == "error" {
                reasoning.set(String::new());
            }
            // Defensive: skip a System frame with no visible text so it
            // can't render as a stray empty bubble. The reasoning clear
            // above still ran.
            if content.trim().is_empty() {
                return;
            }
            // A replayed turn renders as its speaker's bubble; its
            // attachments arrive as `replay:true` media and file frames
            // and are cards already. The attach notice and every other
            // system row stay muted system bubbles. A turn another console
            // started and this page is shown as it runs (`mirror_begin`)
            // opens with its row, written as a replayed one is.
            let bubble = if (kind == "reconnection" || kind == "mirror_begin")
                && let Some(text) = content.strip_prefix("[user] ")
            {
                if kind == "mirror_begin" {
                    catchup.update_value(|c| c.drawn_live(text));
                }
                Bubble::User { text: text.to_string(), images: Vec::new(), files: Vec::new() }
            } else if kind == "reconnection"
                && let Some(text) = content.strip_prefix("[assistant] ")
            {
                Bubble::Assistant(text.to_string())
            } else {
                Bubble::System { content, kind }
            };
            messages.update(|m| m.push(Arc::new(bubble)));
        }
        ServerMsg::Tool {
            name,
            is_error,
            input_json,
            result,
            ..
        } => {
            messages.update(|m| {
                m.push(Arc::new(Bubble::Tool {
                    name,
                    is_error,
                    input_json,
                    result,
                }));
            });
        }
        ServerMsg::Thinking {
            is_thinking,
            current_tool,
            ..
        } => {
            thinking.set(is_thinking);
            thinking_tool.set(current_tool);
        }
        ServerMsg::Mode { from, to, message } => {
            // Treat as an info system message so it joins the timeline.
            let content = if message.is_empty() {
                format!("Mode: {from} → {to}")
            } else {
                format!("Mode: {from} → {to} — {message}")
            };
            // Mode transitions end any in-flight reasoning shards, and a
            // move into another mode the setup's question (the first boot's
            // setup another console finished). A status line in the same
            // mode keeps a question this page was asked: the brain reads
            // the page's next message as its answer.
            reasoning.set(String::new());
            if mode.with_value(|was| moves_the_mode(was, &to)) {
                chat.end_question();
            }
            mode.set_value(to);
            messages.update(|m| {
                m.push(Arc::new(Bubble::System {
                    content,
                    kind: "info".into(),
                }));
            });
        }
        ServerMsg::Setup {
            field_type,
            prompt,
            options,
            default_value,
        } => {
            // What was typed for a masked question is no answer to an open
            // one that takes its place.
            if field_type != "secret" {
                chat.end_question();
            }
            current_setup.set(Some(SetupData {
                field_type,
                prompt: prompt.clone(),
                options,
                default_value,
            }));
            messages.update(|m| m.push(Arc::new(Bubble::Setup { prompt })));
        }
        ServerMsg::SetupEnded => chat.end_question(),
        // Into its own signal, for the side sheet. Never a `Bubble` in
        // `messages`, and never sent back over the socket.
        ServerMsg::Reasoning { text } => {
            reasoning.update(|s| s.push_str(&text));
        }
        ServerMsg::Media { id, width, height, byte_size, name, origin, caption, replay, url, .. } => {
            // A replay's card (`replay:true`) follows its row: drawn when
            // the row was (`Catchup::card`). The cards of the operator's
            // attachments under a turn another console started come so too.
            if replay && !catchup.with_value(|c| c.card()) {
                return;
            }
            messages.update(|m| {
                m.push(Arc::new(Bubble::Media(MediaCard { id, url, name, width, height, byte_size, origin, caption })));
            });
        }
        ServerMsg::File { path, name, byte_size, media_type, origin, caption, replay, url, .. } => {
            // Same replay rule as the media card.
            if replay && !catchup.with_value(|c| c.card()) {
                return;
            }
            // A live offer starts its download by itself where the page's
            // operator writes; the card keeps the link for fetching it
            // again, and is all a reading page gets. A replay never does.
            if !replay && origin == "offered" && !url.is_empty() && offer_downloads_by_itself(writes.get_untracked(), crate::kiosk()) {
                start_download(&url, &name);
            }
            messages.update(|m| {
                m.push(Arc::new(Bubble::File(FileCard { path, name, byte_size, media_type, origin, caption, url })));
            });
        }
        // Taken by the socket loop before this function: the page's role.
        ServerMsg::Role { .. } => {}
        ServerMsg::Error { message } => {
            messages.update(|m| {
                m.push(Arc::new(Bubble::System {
                    content: format!("bridge error: {message}"),
                    kind: "error".into(),
                }));
            });
        }
    }
}

// ── Topbar ───────────────────────────────────────────────────────────

#[component]
fn ChatTopBar(
    connected: RwSignal<bool>,
    writes: RwSignal<bool>,
    takeover_open: RwSignal<bool>,
    thinking: RwSignal<bool>,
    thinking_tool: RwSignal<String>,
    session_name: RwSignal<String>,
    status: RwSignal<StatusData>,
    sessions_open: RwSignal<bool>,
    services_open: RwSignal<bool>,
    reasoning: RwSignal<String>,
    reasoning_open: RwSignal<bool>,
) -> impl IntoView {
    let switch_to_desktop = move |_: MouseEvent| {
        if let Some(win) = web_sys::window() {
            if let Ok(Some(ls)) = win.local_storage() {
                let _ = ls.set_item("embra-mode", "desktop");
            }
            let _ = win.location().reload();
        }
    };

    // How long the model has been waited for: from each announcement of a
    // model call (a Thinking frame that names no tool) and from the end of
    // a tool. The label below reads the clock again every ten seconds.
    let waiting_since = RwSignal::new(None::<f64>);
    Effect::new(move |_| {
        let on = thinking.get();
        let names_tool = !thinking_tool.get().is_empty();
        if !on {
            waiting_since.set(None);
        } else if !names_tool {
            waiting_since.set(Some(js_sys::Date::now()));
        }
    });
    let tick = RwSignal::new(0u32);
    spawn_local(async move {
        loop {
            TimeoutFuture::new(10_000).await;
            tick.update(|t| *t = t.wrapping_add(1));
        }
    });

    // Health summary: WS disconnect overrides services (red); otherwise
    // the services aggregate (up / warn / down) drives the dot color.
    let health_class = move || {
        if !connected.get() {
            "ct-health down"
        } else {
            match services_health(&status.get()) {
                "up" => "ct-health up",
                "warn" => "ct-health warn",
                _ => "ct-health down",
            }
        }
    };

    view! {
        <div class="chat-topbar">
            <div class="ct-brand">
                <img class="ct-logo" src="/assets/embra-logo.png" alt="embraOS" />
                <span class="ct-name">"embraOS"</span>
            </div>
            <button class=health_class
                title="Tap for service detail"
                aria-label=move || format!("Services: {}", health_words(health_class()))
                on:click=move |_| services_open.set(true)>
                <span class="ct-dot"></span>
                // A mark beside the dot, so that its colour is not all that
                // tells a fault.
                <span class="ct-mark" aria-hidden="true">{move || health_mark(health_class())}</span>
            </button>
            // While another console writes: said in words, and a tap asks
            // to take control.
            {move || (connected.get() && !writes.get()).then(|| view! {
                <button class="ct-observing"
                    title="Another console writes; tap to take control"
                    on:click=move |_| takeover_open.set(true)>"observing"</button>
            })}
            {move || {
                if reasoning.with(|r| r.is_empty()) {
                    view! { <span></span> }.into_any()
                } else {
                    view! {
                        <button class="ct-reasoning"
                            title="Tap to read live reasoning"
                            on:click=move |_| reasoning_open.set(true)>"💭"</button>
                    }.into_any()
                }
            }}
            <div class="ct-thinking">
                {move || if thinking.get() {
                    let _ = tick.get();
                    let waited = waiting_since.get().map(|since| js_sys::Date::now() - since);
                    let label = thinking_text(&thinking_tool.get(), waited);
                    view! { <span class="ct-state">{label}</span> }.into_any()
                } else if !connected.get() {
                    view! { <span class="ct-state down">"reconnecting…"</span> }.into_any()
                } else {
                    view! { <span></span> }.into_any()
                }}
            </div>
            <button class="ct-session-btn"
                title="Tap for sessions"
                on:click=move |_| sessions_open.set(true)>
                {move || {
                    let s = session_name.get();
                    if s.is_empty() { "session ⋯".to_string() } else { s }
                }}
            </button>
            <button class="ct-toggle" title="Switch to desktop view"
                on:click=switch_to_desktop>"↗"</button>
        </div>
    }
}

// ── Scroll area ──────────────────────────────────────────────────────

#[component]
fn ChatScroll(
    messages: Timeline,
    streaming: RwSignal<String>,
) -> impl IntoView {
    let scroll_ref = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        // Subscribe to both signals so the scroll fires on any change.
        let _ = messages.with(|m| m.len());
        let _ = streaming.with(|s| s.len());
        // Defer to next tick so the new bubble is painted before we measure.
        if let Some(el) = scroll_ref.get() {
            let h = el.scroll_height();
            el.set_scroll_top(h);
        }
    });

    // Keyed list: each bubble's view (and a tool card's inner `expanded`
    // signal) is created ONCE and preserved across new messages. The previous
    // `collect_view()` re-ran on every push, re-creating every BubbleView —
    // which disposed the tool cards' freshly-made signals and left them
    // rendering blank ("worked once, then blank"). Bubbles are append-only, so
    // the index is a stable key. `bubbles` is bound outside `view!` so the
    // macro doesn't trip over the inline `move ||` closure.
    let bubbles = move || {
        messages
            .get()
            .into_iter()
            .enumerate()
            .collect::<Vec<(usize, Arc<Bubble>)>>()
    };

    view! {
        <div node_ref=scroll_ref class="chat-scroll">
            <For each=bubbles key={|t: &(usize, Arc<Bubble>)| t.0} let:item>
                <BubbleView idx={item.0} bubble={item.1} />
            </For>
            // The streaming bubble is always in the DOM: its text is one
            // reactive text node and its visibility one reactive class, so a
            // token patches the node instead of tearing the bubble down and
            // building it again (#40).
            <div class="bubble assistant streaming" class:idle=move || streaming.with(|s| s.is_empty())>
                {move || streaming.get()}
                <span class="cursor"></span>
            </div>
        </div>
    }
}

#[component]
fn BubbleView(idx: usize, bubble: Arc<Bubble>) -> impl IntoView {
    let _ = idx;
    let lightbox = use_context::<RwSignal<Option<MediaCard>>>();
    // The timeline keeps its handle, so this is the one clone of the
    // bubble's strings, made when its view is created and never again.
    match Arc::unwrap_or_clone(bubble) {
        Bubble::User { text, images, files } => {
            if images.is_empty() && files.is_empty() {
                view! { <div class="bubble user">{text}</div> }.into_any()
            } else if images.is_empty() {
                let chips = files
                    .into_iter()
                    .map(|f| {
                        view! {
                            <span class="user-file" title=f.path.clone()>
                                <span class="emoji">"📄 "</span>{format!("{} ({} KB)", f.name, f.byte_size / 1024)}
                            </span>
                        }
                    })
                    .collect::<Vec<_>>();
                view! {
                    <div class="bubble user has-files">
                        {(!text.is_empty()).then(|| view! { <div class="user-text">{text}</div> })}
                        <div class="user-files">{chips}</div>
                    </div>
                }
                .into_any()
            } else {
                let thumbs = images
                    .into_iter()
                    .map(|card| {
                        let open = card.clone();
                        view! {
                            <img class="user-thumb" src=card.url.clone() alt=card.name.clone()
                                on:click=move |_| { if let Some(lb) = lightbox { lb.set(Some(open.clone())); } } />
                        }
                    })
                    .collect::<Vec<_>>();
                let chips = files
                    .into_iter()
                    .map(|f| {
                        view! {
                            <span class="user-file" title=f.path.clone()>
                                <span class="emoji">"📄 "</span>{format!("{} ({} KB)", f.name, f.byte_size / 1024)}
                            </span>
                        }
                    })
                    .collect::<Vec<_>>();
                view! {
                    <div class="bubble user has-images">
                        <div class="user-images">{thumbs}</div>
                        {(!chips.is_empty()).then(|| view! { <div class="user-files">{chips}</div> })}
                        {(!text.is_empty()).then(|| view! { <div class="user-text">{text}</div> })}
                    </div>
                }
                .into_any()
            }
        }
        Bubble::File(card) => {
            let meta = format!("{} · {} · {} KB", card.origin, card.media_type, card.byte_size / 1024);
            let caption = card.caption.clone();
            let link = (!card.url.is_empty()).then(|| {
                view! { <a class="file-link" href=card.url.clone() download=card.name.clone()>"Download"</a> }
            });
            view! {
                <div class="bubble file" title=card.path.clone()>
                    <div class="f-row">
                        <span class="f-icon emoji">"📄"</span>
                        <span class="f-name">{card.name.clone()}</span>
                        <span class="f-meta">{meta}</span>
                    </div>
                    {link}
                    {(!caption.is_empty()).then(|| view! { <div class="file-caption">{caption}</div> })}
                </div>
            }
            .into_any()
        }
        Bubble::Media(card) => {
            let open = card.clone();
            let meta = format!("{} · {}×{} · {} KB", card.origin, card.width, card.height, card.byte_size / 1024);
            let caption = card.caption.clone();
            view! {
                <div class="bubble media">
                    <img class="media-img" src=card.url.clone() alt=card.name.clone() loading="lazy"
                        on:click=move |_| { if let Some(lb) = lightbox { lb.set(Some(open.clone())); } } />
                    <div class="media-cap">
                        <span class="m-name">{card.name.clone()}</span>
                        <span class="m-meta">{meta}</span>
                    </div>
                    {(!caption.is_empty()).then(|| view! { <div class="media-caption">{caption}</div> })}
                </div>
            }
            .into_any()
        }
        Bubble::Assistant(t) => view! { <div class="bubble assistant">{t}</div> }.into_any(),
        Bubble::System { content, kind } => {
            let cls = format!("bubble system {kind}");
            // An error and a warning are coloured, and say what they are.
            let word = system_kind_word(&kind, &content);
            view! { <div class=cls><span class="sys-kind">{word}</span>{content}</div> }.into_any()
        }
        Bubble::Tool {
            name,
            is_error,
            input_json,
            result,
        } => {
            let display_name = if name.is_empty() {
                "(tool)".to_string()
            } else {
                name
            };
            let detail_input = if input_json.trim().is_empty() || input_json.trim() == "{}" {
                "(no input)".to_string()
            } else {
                pretty_json_capped(&input_json, 4096)
            };
            let detail_result = if result.trim().is_empty() {
                "(no output)".to_string()
            } else {
                truncate(result.trim(), 8192)
            };
            // The head's one-line summary: the result's first line, or what
            // is missing; an error says so first.
            let first_line = result.trim().lines().next().unwrap_or("").trim();
            let mut summary = if first_line.is_empty() {
                "(no output)".to_string()
            } else {
                truncate(first_line, 100)
            };
            if is_error {
                summary = format!("ERR {summary}");
            }
            // One line per call, tap to expand: the signal is the card's own
            // and lives as long as the card (the keyed list below never
            // re-creates a card). The earlier blanks were a CSS
            // flex-collapse of `.bubble.tool` (fixed via `flex-shrink: 0` on
            // `.bubble`). `class:error` is the documented reactive-toggle
            // form (a bare `class=variable` is unsupported in Leptos 0.7).
            let expanded = RwSignal::new(false);
            view! {
                <div class="bubble tool" class:error=is_error>
                    <div class="tool-head" on:click=move |_| expanded.update(|b| *b = !*b)>
                        <span class="t-name">{display_name}</span>
                        <span class="t-sep">"→"</span>
                        <span class="t-result">{summary}</span>
                        <span class="t-toggle">{move || if expanded.get() { "▾" } else { "▸" }}</span>
                    </div>
                    {move || expanded.get().then(|| view! {
                        <div class="tool-detail">
                            <div class="t-section">"input"</div>
                            <pre class="t-pre">{json_pre(&detail_input)}</pre>
                            <div class="t-section">"result"</div>
                            <pre class="t-pre">{json_pre(&detail_result)}</pre>
                        </div>
                    })}
                </div>
            }
            .into_any()
        }
        Bubble::Setup { prompt } => view! {
            <div class="bubble setup-history">
                <span class="s-hint"><span class="emoji">"⚙ "</span>"asked: "</span>
                <span class="s-text">{prompt}</span>
            </div>
        }
        .into_any(),
    }
}

// ── Setup overlay (wizard step inline form) ─────────────────────────

/// `on_submit` takes the form away once the answer went out
/// (`Chat::send_text`).
#[component]
fn SetupOverlay<F, G>(
    current_setup: RwSignal<Option<SetupData>>,
    on_submit: F,
    on_command: G,
) -> impl IntoView
where
    F: Fn(String, bool) + 'static + Copy + Send + Sync,
    G: Fn(String, String) + 'static + Copy + Send + Sync,
{
    view! {
        {move || current_setup.get().map(|setup| {
            // Destructure into owned locals so each branch can move
            // freely without re-cloning the parent struct.
            let SetupData { field_type, prompt, options, default_value } = setup;
            // A secret (an API key, a bearer) is typed into a password
            // field and echoed as a mask (#20).
            let secret = field_type == "secret";

            let body: leptos::tachys::view::any_view::AnyView = match field_type.as_str() {
                "selector" => {
                    view! {
                        <div class="setup-options">
                            {options.into_iter().map(|opt| {
                                let opt_value = opt.clone();
                                view! {
                                    <button class="setup-opt"
                                        on:click=move |_| on_submit(opt_value.clone(), false)>{opt}</button>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }
                "confirm" => {
                    view! {
                        <div class="setup-options">
                            <button class="setup-opt yes"
                                on:click=move |_| on_submit("yes".to_string(), false)>"Yes"</button>
                            <button class="setup-opt no"
                                on:click=move |_| on_submit("no".to_string(), false)>"No"</button>
                        </div>
                    }.into_any()
                }
                _ => {
                    let answer = RwSignal::new(default_value);
                    let submit = move || {
                        let val = answer.get().trim().to_string();
                        if val.is_empty() {
                            return;
                        }
                        match command_in_a_form(&val, secret) {
                            Some((command, args)) => on_command(command, args),
                            None => on_submit(val, secret),
                        }
                    };
                    let input_type = if secret { "password" } else { "text" };
                    view! {
                        <div class="setup-text-row">
                            <input class="setup-input"
                                type=input_type
                                autocomplete="off"
                                prop:value=move || answer.get()
                                on:input=move |e| answer.set(event_target_value(&e))
                                on:keydown=move |e: KeyboardEvent| {
                                    if e.key() == "Enter" {
                                        e.prevent_default();
                                        submit();
                                    }
                                } />
                            <button class="setup-submit"
                                on:click=move |_| submit()>"Submit"</button>
                        </div>
                    }.into_any()
                }
            };

            view! {
                <div class="setup-overlay">
                    <div class="setup-prompt"><span class="emoji">"⚙ "</span>{prompt}</div>
                    {body}
                </div>
            }
        })}
    }
}

// ── Input bar ────────────────────────────────────────────────────────

#[component]
fn ChatInput<F>(
    input: RwSignal<String>,
    connected: RwSignal<bool>,
    slashes_open: RwSignal<bool>,
    pending: RwSignal<Vec<PendingAttachment>>,
    next_local_id: RwSignal<u32>,
    session_name: RwSignal<String>,
    /// The timeline, for the one message the composer adds itself: a stop
    /// that failed.
    messages: Timeline,
    busy: Signal<bool>,
    on_send: F,
    /// The composer is part of a pane: it does not take the focus when it
    /// appears. On the phone's page it is the page, and does.
    #[prop(optional)]
    pane: bool,
) -> impl IntoView
where
    F: Fn() + 'static + Copy,
{
    let textarea_ref = NodeRef::<leptos::html::Textarea>::new();
    textarea_ref.on_load(move |el| {
        if !pane {
            let _ = el.focus();
        }
    });
    let file_ref = NodeRef::<leptos::html::Input>::new();

    let send_click = move |_: MouseEvent| on_send();

    // 📎 → the hidden file input (iOS offers camera / photo library).
    let open_picker = move |_: MouseEvent| {
        if let Some(el) = file_ref.get() {
            el.click();
        }
    };
    let on_files = move |_| {
        if let Some(el) = file_ref.get() {
            let input_el: &web_sys::HtmlInputElement = &el;
            queue_files(input_el.files(), pending, session_name, next_local_id, input);
            input_el.set_value("");
        }
    };
    // Paste with files (screenshots, a file from a file manager) attaches
    // instead of inserting text; plain-text pastes fall through to the
    // textarea.
    let on_paste = move |e: web_sys::ClipboardEvent| {
        // leptos 0.8 types `paste` as the clipboard event itself.
        if let Some(dt) = e.clipboard_data()
            && let Some(files) = dt.files()
            && files.length() > 0
        {
            e.prevent_default();
            queue_files(Some(files), pending, session_name, next_local_id, input);
        }
    };
    let remove_pending = move |local_id: u32| {
        pending.update(|p| {
            if let Some(pos) = p.iter().position(|a| a.local_id == local_id) {
                let _ = web_sys::Url::revoke_object_url(&p[pos].preview);
                p.remove(pos);
            }
        });
    };
    let has_ready = move || pending.with(|p| p.iter().any(|a| a.media.is_some() || a.file.is_some()));
    let has_blocking = move || pending.with(|p| p.iter().any(|a| a.media.is_none() && a.file.is_none()));

    let keydown = move |e: KeyboardEvent| {
        // On mobile, Enter = newline (soft keyboard convention); Send
        // button is the explicit submit. On desktop, Cmd/Ctrl+Enter
        // submits.
        if e.key() == "Enter" && (e.ctrl_key() || e.meta_key()) {
            e.prevent_default();
            on_send();
        }
    };

    // iOS keyboard auto-scroll: when the textarea gains focus, the soft
    // keyboard animates in (~250 ms) and shrinks the visual viewport.
    // Without nudging the chat scroll, the most recent messages can end
    // up above where the user is looking. Wait one animation cycle, then
    // pin the chat-scroll back to the bottom.
    let on_focus = move |_| {
        spawn_local(async {
            TimeoutFuture::new(300).await;
            if let Some(el) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.query_selector(".chat-scroll").ok().flatten())
                .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
            {
                el.set_scroll_top(el.scroll_height());
            }
        });
    };

    view! {
        <div class="chat-input-wrap">
            // Pending-attachment strip: thumbnail + state per pick.
            {move || {
                let items = pending.get();
                if items.is_empty() {
                    view! { <span></span> }.into_any()
                } else {
                    let thumbs = items.into_iter().map(|a| {
                        let id = a.local_id;
                        let ready = a.media.is_some() || a.file.is_some();
                        let state_cls = if a.error.is_some() { "failed" } else if ready { "ready" } else { "uploading" };
                        let title = match (&a.error, &a.media, &a.file) {
                            (Some(e), _, _) => format!("{}: {}", a.name, e),
                            (None, Some(m), _) => format!("{} · {}×{} · {} KB", m.name, m.width, m.height, m.byte_size / 1024),
                            (None, None, Some(f)) => format!("{} · {} · {} KB", f.name, f.media_type, f.byte_size / 1024),
                            _ => format!("{} · uploading…", a.name),
                        };
                        // An image previews; anything else is a chip with its name.
                        let is_file = a.preview.is_empty();
                        let face = if is_file {
                            view! {
                                <div class="pt-file">
                                    <span class="pt-icon emoji">"📄"</span>
                                    <span class="pt-name">{a.name.clone()}</span>
                                </div>
                            }
                            .into_any()
                        } else {
                            view! { <img src=a.preview.clone() alt=a.name.clone() /> }.into_any()
                        };
                        let cls = if is_file { format!("pending-thumb pending-file {state_cls}") } else { format!("pending-thumb {state_cls}") };
                        view! {
                            <div class=cls title=title.clone()>
                                {face}
                                <button class="pt-remove" title="Remove" on:click=move |_| remove_pending(id)>"×"</button>
                                {a.error.map(|e| view! { <div class="pt-err">{e}</div> })}
                            </div>
                        }
                    }).collect::<Vec<_>>();
                    view! { <div class="pending-strip">{thumbs}</div> }.into_any()
                }
            }}
        <div class="chat-input-bar">
            <button class="ci-slash"
                title="Slash commands"
                on:click=move |_| slashes_open.set(true)>"/"</button>
            <button class="ci-attach"
                title="Attach an image, a document or a text file"
                disabled=move || !connected.get()
                on:click=open_picker><span class="emoji">"📎"</span></button>
            <input node_ref=file_ref type="file" accept=crate::app::ACCEPT multiple class="ci-file" on:change=on_files />
            <textarea
                node_ref=textarea_ref
                class="ci-textarea"
                placeholder="Type a message — / for a command…"
                prop:value=move || input.get()
                on:input=move |e| input.set(event_target_value(&e))
                on:keydown=keydown
                on:paste=on_paste
                on:focus=on_focus
                rows="1" />
            // Dual-role button: ▶ send when idle, ■ stop while a turn is
            // busy. The stop fires POST /api/stop — deliberately NOT the
            // WS slash path, which parks behind the running turn. One
            // button (branching inside the handler) rather than <Show>:
            // Show's children are Send-bounded and `on_send` isn't.
            <button class="ci-send"
                class:ci-stop=move || busy.get()
                title=move || if busy.get() { "Stop the current turn" } else { "Send" }
                disabled=move || {
                    !busy.get()
                        && (!connected.get()
                            || has_blocking()
                            || (input.with(|s| s.trim().is_empty()) && !has_ready()))
                }
                on:click=move |e| {
                    if busy.get_untracked() {
                        // A stop that failed is said (#62): the route answers
                        // 200 with `error` set when the gateway did not take
                        // it, a transport failure never reaches the route, and
                        // any other status (a gate's 401 or 403, a proxy's
                        // 502) is a failure too, never read as success.
                        spawn_local(async move {
                            let failed = match gloo_net::http::Request::post("/api/stop").send().await {
                                Ok(resp) if !resp.ok() => Some(format!("HTTP {}", resp.status())),
                                Ok(resp) => resp
                                    .json::<serde_json::Value>()
                                    .await
                                    .ok()
                                    .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                                    .filter(|e| !e.is_empty()),
                                Err(e) => Some(e.to_string()),
                            };
                            if let Some(reason) = failed {
                                messages.update(|m| {
                                    m.push(Arc::new(Bubble::System { content: format!("stop failed: {reason}"), kind: "error".into() }));
                                });
                            }
                        });
                    } else {
                        send_click(e);
                    }
                }>
                {move || if busy.get() { "■" } else { "▶" }}
            </button>
        </div>
        </div>
    }
}

#[cfg(test)]
mod seat_tests {
    use super::*;

    /// Every page asks to be shown every turn, whichever console started
    /// it (the terminal, another page); the reading seat is its own path on
    /// the socket. The frames are the ones embra-web's
    /// `chat_bridge::ClientMsg` reads, and the attach is the one the page
    /// sends at every connection.
    #[test]
    fn every_page_asks_for_every_turn_and_the_reading_seat_has_its_path() {
        let attach = serde_json::to_string(&ClientMsg::Attach { session: String::new(), mirror: true }).unwrap();
        assert_eq!(attach, r#"{"t":"attach","session":"","mirror":true}"#);
        let source = include_str!("chat.rs");
        let sent = source.split("let attach_json =").nth(1).and_then(|rest| rest.split(".expect(").next()).expect("the attach the socket sends");
        assert!(sent.contains("mirror: true,"), "{sent}");
        assert_eq!((Seat::CONSOLE.path(), Seat::READING.path()), ("/ws/chat", "/ws/chat?read=1"));
        assert_eq!([Seat::CONSOLE, Seat::READING].map(|seat| seat.reading), [false, true]);
    }

    /// An offered file is fetched by itself where the page's operator
    /// writes, and nowhere else: a page that reads keeps the card's link,
    /// and so does the machine's own display. Every page that showed a
    /// turn saved its file before: a member's reading pane a swarm turn's,
    /// in each browser that had it open (the second look at the swarm,
    /// 2026-12-17).
    #[test]
    fn an_offered_file_is_fetched_by_itself_only_where_the_operator_writes() {
        assert!(offer_downloads_by_itself(true, false), "the page that writes");
        assert!(!offer_downloads_by_itself(false, false), "a page that reads, or observes");
        assert!(!offer_downloads_by_itself(true, true) && !offer_downloads_by_itself(false, true), "the display console");
        // The one place a download is started by itself asks.
        let source = include_str!("chat.rs");
        let arm = source.split("ServerMsg::File { path, name, byte_size, media_type, origin, caption, replay, url, .. } => {").nth(1).and_then(|rest| rest.split("messages.update").next()).expect("the file frame's arm");
        assert!(arm.contains("&& offer_downloads_by_itself(writes.get_untracked(), crate::kiosk()) {"), "{arm}");
        let call = ["start_download", "(&"].concat();
        assert_eq!(source.matches(&call).count(), 1, "and no other place starts one");
    }
}

#[cfg(test)]
mod secret_tests {
    use super::*;

    /// A form that masks its answer sends it marked, as embra-web's
    /// `chat_bridge::ClientMsg` reads it; the composer's message is not. The
    /// brain's word that a question is over is a frame of its own.
    #[test]
    fn a_masked_answer_is_marked_on_the_wire_and_an_ended_question_is_read() {
        let msg = |secret| serde_json::to_string(&ClientMsg::Msg { text: "x".into(), attachment_ids: vec![], file_paths: vec![], secret }).unwrap();
        assert_eq!(msg(true), r#"{"t":"msg","text":"x","attachment_ids":[],"file_paths":[],"secret":true}"#);
        assert_eq!(msg(false), r#"{"t":"msg","text":"x","attachment_ids":[],"file_paths":[],"secret":false}"#);
        assert!(matches!(serde_json::from_str::<ServerMsg>(r#"{"t":"setup_ended"}"#).unwrap(), ServerMsg::SetupEnded));
    }

    /// Under a masked question the composer's text is the answer: it goes
    /// out marked and stands in the timeline as its mask, and the form goes
    /// with it. A command there is a command, and under any other question
    /// a text is as it was typed. An answer that is held back, on a page
    /// that observes, leaves the form: the question stands.
    #[test]
    fn a_text_under_a_masked_question_is_a_secret_whichever_field_it_was_typed_in() {
        let owner = Owner::new();
        owner.set();
        let asked = |field_type: &str| SetupData { field_type: field_type.into(), prompt: "?".into(), options: vec![], default_value: String::new() };
        let sent = |writes: bool, field_type: &str, by: &dyn Fn(Chat)| {
            let chat = Chat::new(writes);
            let (tx, mut rx) = mpsc::unbounded();
            chat.outbound.set(Some(tx));
            chat.current_setup.set(Some(asked(field_type)));
            by(chat);
            let went = rx.try_recv().ok().map(|msg| serde_json::to_string(&msg).unwrap());
            let shown = chat.messages.with_untracked(|m| m.iter().map(|b| format!("{b:?}")).collect::<Vec<_>>().join(" "));
            (went, shown, chat)
        };
        let typed = |text: &'static str| move |chat: Chat| {
            chat.input.set(text.to_string());
            chat.send_msg();
        };

        let (went, shown, chat) = sent(true, "secret", &typed(" made-up-key "));
        assert_eq!(went.unwrap(), r#"{"t":"msg","text":"made-up-key","attachment_ids":[],"file_paths":[],"secret":true}"#);
        assert!(shown.contains(SECRET_ECHO) && !shown.contains("made-up-key"), "{shown}");
        assert!(chat.current_setup.get_untracked().is_none() && chat.input.get_untracked().is_empty());

        let (went, _, chat) = sent(true, "secret", &typed("/status"));
        assert!(went.unwrap().starts_with(r#"{"t":"slash""#) && chat.current_setup.get_untracked().is_some());
        let (went, shown, _) = sent(true, "text", &typed("Embra"));
        assert!(went.unwrap().ends_with(r#""secret":false}"#) && shown.contains("Embra"), "{shown}");

        let (went, shown, chat) = sent(false, "secret", &|chat: Chat| chat.send_text("made-up-key".into(), true));
        assert!(went.is_none() && shown.is_empty() && chat.takeover_open.get_untracked());
        assert!(chat.current_setup.get_untracked().is_some(), "the form stands while its answer waits");
        chat.keep_observing();
        assert!(chat.current_setup.get_untracked().is_some(), "and once it was not sent");
    }

    /// A command typed into a question's own field went out as its answer: the
    /// setup took it for a name, and Learning Mode handed it to the model. A
    /// passphrase that begins with a slash is an answer.
    #[test]
    fn a_command_in_a_questions_field_is_a_command() {
        assert_eq!(command_in_a_form("/backup create before", false), Some(("/backup".into(), "create before".into())));
        assert_eq!(command_in_a_form("seal 0427", false), None);
        assert_eq!(command_in_a_form("/a made-up passphrase", true), None);
        // A model that its server names by a path is picked, and runs nothing.
        let owner = Owner::new();
        owner.set();
        let chat = Chat::new(true);
        let (tx, mut rx) = mpsc::unbounded();
        chat.outbound.set(Some(tx));
        chat.send_text("/models/made-up-27b".into(), false);
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Msg { text, .. }) if text == "/models/made-up-27b"));
    }

    /// What was typed into the composer under a mask goes with the question,
    /// however that ends: the next Send carried a key as a message of the
    /// conversation, once the phone had slept or the brain had ended the
    /// setup. Under an open question, and with a command, the text stays.
    #[test]
    fn what_was_typed_under_a_mask_goes_with_its_question() {
        let owner = Owner::new();
        owner.set();
        let left = |field_type: &str, text: &str, end: &dyn Fn(Chat)| {
            let chat = Chat::new(true);
            chat.mode.set_value("setup".into());
            chat.current_setup.set(Some(SetupData { field_type: field_type.into(), prompt: "?".into(), options: vec![], default_value: String::new() }));
            chat.input.set(text.to_string());
            end(chat);
            (chat.input.get_untracked(), chat.current_setup.get_untracked().map(|asked| asked.field_type))
        };
        let asks = |field_type: &'static str| move |chat: Chat| handle_server_msg(ServerMsg::Setup { field_type: field_type.into(), prompt: "next".into(), options: vec![], default_value: String::new() }, chat);
        let ends: [(&str, &dyn Fn(Chat)); 4] = [
            ("the brain ended it", &|chat| handle_server_msg(ServerMsg::SetupEnded, chat)),
            ("another console finished the setup", &|chat| handle_server_msg(ServerMsg::Mode { from: "setup".into(), to: "operational".into(), message: String::new() }, chat)),
            ("it was answered in the form", &|chat| chat.send_text("made-up-key".into(), true)),
            ("the connection went", &|chat| chat.end_question()),
        ];
        for (how, end) in ends {
            assert_eq!(left("secret", " made-up-key", end), (String::new(), None), "{how}");
            assert_eq!(left("text", "a sentence begun", end), ("a sentence begun".to_string(), None), "{how}");
            assert_eq!(left("secret", "/status", end), ("/status".to_string(), None), "{how}");
        }
        assert_eq!(left("secret", "made-up-key", &asks("text")), (String::new(), Some("text".to_string())));
        assert_eq!(left("secret", "made-up-key", &asks("secret")), ("made-up-key".to_string(), Some("secret".to_string())), "asked again, it is still the answer");
        // The loop around the socket runs in a browser alone.
        let source = include_str!("chat.rs");
        let gone = source.split("// A stale in-flight wizard step belongs to the dead connection").nth(1).and_then(|rest| rest.split("match exit").next()).expect("what a lost connection takes with it");
        assert!(gone.contains("chat.end_question();"), "{gone}");
        let set = ["current_setup", ".set(None)"].concat();
        assert_eq!(source.matches(&set).count(), 1, "and no other place ends a question past it");
    }

    /// Enter is a line break in the composer: a command ends there as it
    /// does at a blank, and its token is its argument.
    #[test]
    fn a_command_and_its_token_on_two_lines_are_a_command_and_its_argument() {
        let cut = |line: &str| parse_slash(line);
        assert_eq!(cut("/github-token\nmade-up-value"), ("/github-token".to_string(), "made-up-value".to_string()));
        assert_eq!(cut("/git-token git.example.org\nmade-up-value"), ("/git-token".to_string(), "git.example.org\nmade-up-value".to_string()));
        assert_eq!(cut("/switch  notes "), ("/switch".to_string(), "notes".to_string()));
        assert_eq!(cut("/status"), ("/status".to_string(), String::new()));
    }
}

#[cfg(test)]
mod one_writer_tests {
    use super::*;

    /// While another console writes, a send or a command asks the operator
    /// to take control first; the takeover is the page's own frame, the one
    /// embra-web reads (`chat_bridge::ClientMsg::Takeover`), and the role
    /// frame embra-web sends is read as this page's role.
    #[test]
    fn a_send_while_observing_asks_for_control_and_the_takeover_is_its_own_frame() {
        assert_eq!(send_step(false), SendStep::AskForControl);
        assert_eq!(send_step(true), SendStep::Send);
        assert_eq!(serde_json::to_string(&ClientMsg::Takeover).unwrap(), r#"{"t":"takeover"}"#);
        let role: ServerMsg = serde_json::from_str(r#"{"t":"role","role":"observer","owner":"3"}"#).unwrap();
        assert!(matches!(role, ServerMsg::Role { ref role, ref owner } if role == "observer" && owner == "3"));
        let role: ServerMsg = serde_json::from_str(r#"{"t":"role","role":"writer","owner":"none"}"#).unwrap();
        assert!(matches!(role, ServerMsg::Role { ref role, .. } if role == "writer"));
    }
}

#[cfg(test)]
mod thinking_text_tests {
    use super::thinking_text;

    #[test]
    fn the_top_bar_says_how_long_the_model_has_been_waited_for() {
        assert_eq!(thinking_text("", None), "thinking…");
        assert_eq!(thinking_text("", Some(59_999.0)), "thinking…");
        assert_eq!(thinking_text("", Some(60_000.0)), "thinking… 1 min");
        assert_eq!(thinking_text("", Some(90.5 * 60_000.0)), "thinking… 90 min");
        // A tool that runs is named; its time is the tool's own.
        assert_eq!(thinking_text("shell", Some(600_000.0)), "shell…");
    }
}

#[cfg(test)]
mod state_word_tests {
    use super::*;

    /// A state the page colours is said beside the colour as well.
    #[test]
    fn the_health_chip_carries_a_mark_and_words_for_every_state_but_up() {
        assert_eq!((health_mark("ct-health up"), health_words("ct-health up")), ("", "all up"));
        assert_eq!(health_mark("ct-health warn"), "!");
        assert_eq!(health_mark("ct-health down"), "×");
        for class in ["ct-health warn", "ct-health down"] {
            assert!(health_words(class).contains("down"), "{class}");
        }
    }

    #[test]
    fn an_error_and_a_warning_say_what_they_are_once() {
        assert_eq!(system_kind_word("error", "stop failed: no answer"), "Error: ");
        assert_eq!(system_kind_word("warning", "The turn was cut by a failed model call"), "Warning: ");
        // Said already at the head of the message: not said twice.
        assert_eq!(system_kind_word("error", "Brain error: HTTP 400"), "");
        assert_eq!(system_kind_word("warning", "Warning: the disk is nearly full"), "");
        // The word far into a message is no heading.
        assert_eq!(system_kind_word("error", "The request was refused by the server with an error"), "Error: ");
        for kind in ["info", "reconnection", "reset", ""] {
            assert_eq!(system_kind_word(kind, "anything"), "", "{kind}");
        }
    }
}

#[cfg(test)]
mod title_tests {
    use super::*;

    /// The page's title is the session that the frame before a replay
    /// names. A notice is a row and no more, whatever it says: a job can
    /// report lines of the brain's log, which name a session of their own.
    #[test]
    fn the_title_is_the_session_a_replay_names_and_nothing_a_row_says() {
        let owner = Owner::new();
        owner.set();
        let chat = Chat::new(true);
        let system = |kind: &str, content: &str| handle_server_msg(ServerMsg::System { content: content.into(), kind: kind.into() }, chat);
        system("reset", "main");
        let report = "[NOTICE] embraCRON: dispatch:end session=research tool=recall";
        system("notification", report);
        assert_eq!(chat.session_name.get_untracked(), "main");
        let drawn = chat.messages.get_untracked();
        assert!(matches!(drawn.last().map(|row| &**row), Some(Bubble::System { content, kind }) if content == report && kind == "notification"));
    }
}

#[cfg(test)]
mod mode_tests {
    use super::moves_the_mode;

    /// The page's setup question ends when the mode moves on, and stays
    /// for a status line in the same mode.
    #[test]
    fn a_move_into_another_mode_ends_the_question_and_a_status_line_keeps_it() {
        assert!(moves_the_mode("", "setup"), "the first mode a connection is told");
        assert!(moves_the_mode("setup", "learning"));
        assert!(moves_the_mode("learning", "operational"));
        assert!(moves_the_mode("setup", "operational"), "a setup that went past Learning Mode");
        assert!(!moves_the_mode("operational", "operational"), "a status line");
        assert!(!moves_the_mode("setup", "setup"));
    }
}

#[cfg(test)]
mod catchup_tests {
    use super::*;

    /// A replay as the brain sends one: its reset, its rows (a card under
    /// one), its history length, then the attach's notice. What is drawn,
    /// as `handle_server_msg` asks the catch-up.
    fn replay(c: &mut Catchup, session: &str, empty: bool, rows: &[&str], card_under: Option<usize>) -> Vec<String> {
        let mut drawn = Vec::new();
        if c.reset(session, empty) {
            drawn.push("(cleared)".to_string());
        }
        for (i, row) in rows.iter().enumerate() {
            if c.row(row.strip_prefix("[user] ")) {
                drawn.push(row.to_string());
            }
            if card_under == Some(i) && c.card() {
                drawn.push(format!("card of {row}"));
            }
        }
        c.length(&format!("{} {session}", rows.len()));
        if c.notice() {
            drawn.push(format!("Session '{session}' attached ({} messages restored)", rows.len()));
        }
        drawn
    }

    const FOUR: [&str; 4] = ["[user] hello", "[assistant] hi", "[user] the plan?", "[assistant] Three steps."];

    /// The first replay draws every row and its notice; a reconnect with
    /// nothing new draws nothing, and the timeline keeps what it shows.
    #[test]
    fn a_reconnect_with_nothing_new_draws_nothing() {
        let mut c = Catchup::default();
        let first = replay(&mut c, "main", true, &FOUR, Some(0));
        assert_eq!(first, ["(cleared)", "[user] hello", "card of [user] hello", "[assistant] hi", "[user] the plan?", "[assistant] Three steps.", "Session 'main' attached (4 messages restored)"]);
        assert_eq!(replay(&mut c, "main", false, &FOUR, Some(0)), [] as [&str; 0]);
    }

    /// A turn typed at another console while this page was away is in
    /// the replay of its next attach: its rows are drawn, with their cards,
    /// under what the page shows.
    #[test]
    fn a_reconnect_draws_the_turns_that_were_missed_with_their_cards() {
        let mut c = Catchup::default();
        replay(&mut c, "main", true, &FOUR[..2], None);
        let missed = replay(&mut c, "main", false, &FOUR, Some(2));
        assert_eq!(missed, ["[user] the plan?", "card of [user] the plan?", "[assistant] Three steps."]);
    }

    /// The turns a page is shown as they run (its own, the mirror's) are
    /// counted by the length that follows each save: a reconnect after them
    /// draws none of them again.
    #[test]
    fn a_turn_shown_live_and_saved_is_not_drawn_again() {
        let mut c = Catchup::default();
        replay(&mut c, "main", true, &FOUR[..2], None);
        c.drawn_live("the plan?");
        c.length("4 main");
        assert_eq!(replay(&mut c, "main", false, &FOUR, None), [] as [&str; 0]);
    }

    /// A row drawn as its turn began, whose turn was saved while the page
    /// was away: the replay draws the reply and not the row again.
    #[test]
    fn a_row_drawn_live_and_saved_while_away_is_not_drawn_twice() {
        let mut c = Catchup::default();
        replay(&mut c, "main", true, &FOUR[..2], None);
        c.drawn_live("the plan?");
        assert_eq!(replay(&mut c, "main", false, &FOUR, None), ["[assistant] Three steps."]);
    }

    /// A row drawn live is forgotten once its turn is saved: a later turn
    /// with the same words, saved while the page was away, is drawn.
    #[test]
    fn a_row_saved_while_shown_does_not_hide_a_later_one_with_the_same_words() {
        let mut c = Catchup::default();
        replay(&mut c, "main", true, &["[user] ok", "[assistant] Done."], None);
        c.drawn_live("ok");
        c.length("4 main");
        let rows = ["[user] ok", "[assistant] Done.", "[user] ok", "[assistant] Done.", "[user] ok", "[assistant] Done again."];
        assert_eq!(replay(&mut c, "main", false, &rows, None), ["[user] ok", "[assistant] Done again."]);
    }

    /// Another session's replay starts the timeline over and is drawn
    /// whole; so is one into an empty timeline.
    #[test]
    fn another_session_or_an_empty_timeline_is_drawn_whole() {
        let mut c = Catchup::default();
        replay(&mut c, "main", true, &FOUR, None);
        let other = replay(&mut c, "research", false, &FOUR[..2], None);
        assert_eq!(other, ["(cleared)", "[user] hello", "[assistant] hi", "Session 'research' attached (2 messages restored)"]);
        let again = replay(&mut c, "research", true, &FOUR[..2], None);
        assert_eq!(again, ["[user] hello", "[assistant] hi", "Session 'research' attached (2 messages restored)"]);
    }

    /// A length of another session is not this timeline's; a count the
    /// brain never said draws nothing again, as a reconnect always did.
    #[test]
    fn a_length_of_another_session_or_none_said_counts_nothing() {
        let mut c = Catchup::default();
        assert!(c.reset("main", true));
        for row in FOUR {
            c.row(row.strip_prefix("[user] "));
        }
        c.length("4 research");
        c.length("four main");
        assert_eq!(c.held, None);
        assert!(!c.reset("main", false));
        assert!(FOUR.iter().all(|row| !c.row(row.strip_prefix("[user] "))));
    }

    /// A card outside any replay (the cards under a mirrored row, or a
    /// live tool's) is drawn.
    #[test]
    fn a_card_outside_a_replay_is_drawn() {
        let c = Catchup::default();
        assert!(c.card());
    }
}
