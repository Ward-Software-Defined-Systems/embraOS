//! Full TUI terminal for embra-console.
//!
//! ratatui-based terminal driven by gRPC ConsoleEvents from embra-apid.
//! Renders the full Phase 0 visual experience: styled text, JSON highlighting,
//! thinking indicator, multi-line input, selectors, and mode transitions.

mod backend;
mod commands;
pub mod graphics;
mod input_layout;
mod lock;
mod render;
pub mod state;
mod ui;

use state::*;
use crate::grpc_client::{BrainClient, ConsoleEvent, StreamEnd};
use embra_common::proto::apid::*;

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent,
        KeyModifiers,
    },
    terminal::{self, disable_raw_mode, enable_raw_mode},
    ExecutableCommand,
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io::stdout;
use std::time::Duration;

/// The deadline of the expression poll, a unary the event loop awaits in
/// place: a slow gateway costs one poll, never the screen.
const EXPRESSION_POLL_TIMEOUT: Duration = Duration::from_secs(3);
/// The deadline of the stop unary, awaited in place for the same reason.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
use tokio::sync::mpsc;

/// The console's screen. Its backend never asks the terminal where the
/// cursor is — see `backend.rs` for why `Terminal::clear()` would.
type Screen = Terminal<backend::QuietBackend<CrosstermBackend<std::io::Stdout>>>;

/// The console login's record and lock stamp as they are now.
fn login_now() -> (embra_boot::console_login::Standing, Option<String>) {
    use embra_boot::console_login::{DIR, LOCK_PATH, lock_stamp, read};
    (read(std::path::Path::new(DIR)), lock_stamp(std::path::Path::new(LOCK_PATH)))
}

/// A key while the console is locked: typed into the passphrase, and
/// Enter checks it against the record on the blocking pool.
async fn lock_key(lock: &mut lock::Lock, key: event::KeyEvent) {
    if lock.key(key) == lock::LockKey::Submit
        && let Some(typed) = lock.submit(std::time::Instant::now())
    {
        let right = tokio::task::spawn_blocking(move || lock::check(&typed, &login_now().0)).await.unwrap_or(false);
        lock.answered(std::time::Instant::now(), right);
    }
}

/// The passphrase, on the screen alone, before the conversation is opened.
async fn unlock(terminal: &mut Screen, lock: &mut lock::Lock, term_rx: &mut mpsc::Receiver<Event>) -> Result<()> {
    while lock.locked() {
        terminal.draw(|f| ui::draw_lock(f, lock))?;
        tokio::select! {
            Some(ev) = term_rx.recv() => match ev {
                Event::Key(key) => lock_key(lock, key).await,
                Event::Paste(text) => lock.paste(&text),
                _ => {}
            },
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                let (standing, stamp) = login_now();
                lock.look(std::time::Instant::now(), &standing, stamp);
            }
        }
    }
    Ok(())
}

/// Raw mode, and the ratatui terminal for the transport the console is on.
fn open_screen(web_pty: bool, cols: u16, rows: u16) -> Result<Screen> {
    // Skip EnterAlternateScreen — doesn't work over QEMU serial (-nographic)
    //
    // No keyboard enhancement either (`PushKeyboardEnhancementFlags`): it
    // is a question to the terminal, and nothing here may wait for an
    // answer. Without it Shift+Enter arrives as Enter on every transport.
    enable_raw_mode()?;

    // Bracketed paste, on both transports: the terminal wraps a clipboard
    // paste in `\x1b[200~ … \x1b[201~` and crossterm hands it over as one
    // Event::Paste, which `apply_paste` stages whole. Without it a paste is
    // keystrokes, every `\r` an Enter: on the serial line a multi-line
    // paste reached the brain as one turn per line (Embra #14). xterm.js
    // learns of the mode through embra-web's `ATTACH_PREAMBLE`; a serial
    // terminal sees it set here. Best-effort: a terminal that ignores the
    // request pastes as before.
    let _ = stdout().execute(EnableBracketedPaste);

    let backend = backend::QuietBackend::new(CrosstermBackend::new(stdout()));
    let screen = if web_pty {
        // ratatui's full-screen Terminal re-reads the backend size on every
        // draw() (autoresize), so it reflows automatically on a size CHANGE
        // once crossterm delivers Event::Resize. A same-size SIGWINCH —
        // embra-web's fresh-attach repaint — changes nothing there, so the
        // Resize arm in the event loop below clears explicitly.
        Terminal::new(backend)?
    } else {
        Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, cols, rows)),
            },
        )?
    };
    Ok(screen)
}

/// Run the console until its conversation ends or fails, and hand the
/// terminal back as it was found either way: what `main` prints next —
/// on a failure, the reason — has to start at the left margin, and the next
/// console on a serial line finds it in the state this one did.
/// `columns` and `rows` are the operator's size override from the command
/// line (`--columns`, `--rows`), carried as parameters rather than through
/// the process's own environment (#40).
/// Runs the console until its conversation ends or its screen fails, and
/// says how the conversation ended, when it did (`StreamEnd`): the loop
/// quits on the closed event channel, and `main` exits with a code per
/// cause (Embra #21).
pub async fn run(
    client: BrainClient,
    device: Option<String>,
    columns: Option<u16>,
    rows: Option<u16>,
) -> Result<Option<StreamEnd>> {
    let stream_end = client.stream_end_handle();
    let outcome = run_tui(client, device, columns, rows).await;
    let _ = stdout().execute(DisableBracketedPaste);
    let restored = disable_raw_mode();
    outcome?;
    restored?;
    let ended = stream_end.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Ok(ended)
}

async fn run_tui(
    mut client: BrainClient,
    _device: Option<String>,
    override_cols: Option<u16>,
    override_rows: Option<u16>,
) -> Result<()> {
    // The console login: where a passphrase is set, the screen comes up
    // first and asks for it, and the conversation is opened after it. With
    // no record, or the login off, the order is as it always was.
    let web_pty = std::env::var("EMBRA_WEB_PTY").is_ok();
    let mut lock = {
        let (standing, stamp) = login_now();
        lock::Lock::new(std::time::Instant::now(), web_pty, &standing, stamp)
    };
    let conversation = if lock.locked() {
        say!("[TUI]", "the console passphrase is asked first");
        None
    } else {
        say!("[TUI]", "opening conversation...");
        let opened = client.open_conversation("").await?;
        say!("[TUI]", "conversation opened");
        Some(opened)
    };

    // Determine terminal size: CLI override > TIOCGWINSZ > default 80x24
    let (detected_cols, detected_rows) = terminal::size().unwrap_or((0, 0));
    let cols = override_cols.unwrap_or(if detected_cols > 0 { detected_cols } else { 80 });
    let rows = override_rows.unwrap_or(if detected_rows > 0 { detected_rows } else { 24 });
    say!("[TUI]", "size: {}x{} (detected: {}x{})", cols, rows, detected_cols, detected_rows);

    // Serial console: TIOCGWINSZ is unreliable over QEMU -nographic, so the
    // viewport is pinned to the cmdline-provided size (Viewport::Fixed).
    // Web/PTY console (EMBRA_WEB_PTY=1 — spawned by embra-web with no
    // columns/rows override): the PTY has a real, dynamic winsize driven by
    // xterm.js, so use the size-tracking backend that reflows on resize.

    // Media wave: in-TUI image pane protocol. Resolved BEFORE raw mode
    // and before the event-reader thread because `auto` writes/reads
    // stdin (1 s query). PTY default sixel (geometry from the winsize
    // pixels embra-web plumbs), serial default halfblocks (no query, no
    // escape protocol on the line).
    let graphics_env = std::env::var("EMBRA_TUI_GRAPHICS").ok();
    let graphics_mode = graphics::GraphicsMode::resolve(graphics_env.as_deref(), web_pty);
    let mut gfx = graphics::Graphics::init(graphics_mode);
    say!(
        "[TUI]",
        "graphics: {} (active: {}, font {:?})",
        graphics_mode.as_str(),
        gfx.active_protocol(),
        gfx.font_size()
    );

    let use_cols = if cols > 0 { cols } else { 80 };
    let use_rows = if rows > 0 { rows } else { 24 };
    let mut terminal_tui = open_screen(web_pty, use_cols, use_rows)?;
    // Delay to let embrad finish its dup2 redirect, then clear any log bleed-through
    tokio::time::sleep(Duration::from_millis(500)).await;
    terminal_tui.clear()?;
    // Double-clear to catch any late log messages
    tokio::time::sleep(Duration::from_millis(200)).await;
    terminal_tui.clear()?;

    let mut app = AppState::new();
    // Tool rows: one marker line per call on the web PTY, where the Tools
    // tab keeps every call; the serial console keeps the full rows.
    app.show_tools = ShowTools::default_for(web_pty);
    app.thinking_minutes = web_pty;
    app.status_message = "OK".to_string();
    app.viewport_cols = use_cols;
    app.viewport_rows = use_rows;

    // Spawn terminal event reader
    let (term_tx, mut term_rx) = mpsc::channel::<Event>(100);
    std::thread::spawn(move || {
        loop {
            if event::poll(Duration::from_millis(50)).unwrap_or(false)
                && let Ok(ev) = event::read()
                && term_tx.blocking_send(ev).is_err()
            {
                break;
            }
        }
    });

    // The conversation, once the passphrase was given where one is asked
    // for. Its lines go to the log alone now: the screen is up.
    let (in_tx, mut out_rx) = match conversation {
        Some(opened) => opened,
        None => {
            unlock(&mut terminal_tui, &mut lock, &mut term_rx).await?;
            tracing::info!("console passphrase given; opening conversation");
            client.open_conversation("").await?
        }
    };
    let mut next_look = std::time::Instant::now();

    // EXPR-01: 3-second polling tick for the expression panel.
    // Separate from the 200ms animation tick so the panel can change while
    // nothing else is happening.
    let mut expression_tick = tokio::time::interval(Duration::from_secs(3));
    expression_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Consume the immediate first tick so the first poll happens after 3s.
    expression_tick.tick().await;

    // Media pane fetch results: (id, Ok((meta, decoded image)) | Err).
    let (media_tx, mut media_rx) = mpsc::channel::<(
        String,
        Result<(embra_common::proto::brain::MediaRef, image::DynamicImage), String>,
    )>(4);

    // Main event loop
    loop {
        app.trim_history();
        // The console login's look, every 200 ms whatever the loop is busy
        // with: the idle time, a new lock stamp, another passphrase.
        let now = std::time::Instant::now();
        if now >= next_look {
            let (standing, stamp) = login_now();
            lock.look(now, &standing, stamp);
            next_look = now + Duration::from_millis(200);
        }
        if lock.locked() {
            terminal_tui.draw(|f| ui::draw_lock(f, &lock))?;
        } else {
            terminal_tui.draw(|f| ui::draw(f, &mut app))?;
        }

        if app.should_quit {
            break;
        }

        tokio::select! {
            biased;

            // gRPC events (highest priority)
            event = out_rx.recv() => {
                match event {
                    Some(ev) => handle_console_event(ev, &mut app),
                    None => {
                        app.messages.push(DisplayMessage::system_with_tz("Disconnected from server.", &app.config_tz));
                        app.should_quit = true;
                    }
                }
            }

            // Terminal events
            Some(ev) = term_rx.recv() => {
                match ev {
                    // While locked every key goes to the passphrase.
                    Event::Key(key) if lock.locked() => lock_key(&mut lock, key).await,
                    Event::Paste(text) if lock.locked() => lock.paste(&text),
                    Event::Key(key) => {
                        lock.input(std::time::Instant::now());
                        handle_key_event(key, &mut app, &in_tx).await?
                    }
                    // PTY/web mode: xterm.js → embra-web → TIOCSWINSZ →
                    // crossterm Event::Resize, OR a bare SIGWINCH from
                    // embra-web on every browser attach (a same-size
                    // TIOCSWINSZ never produces one — the kernel memcmp's
                    // the winsize). The size-tracking backend reflows on
                    // the next draw() only when the size CHANGED, and a
                    // fresh xterm has no screen while ratatui only emits
                    // diffs — so clear() here: ESC[2J + back-buffer reset,
                    // the next draw() repaints every cell, the media pane's
                    // cached sixel included. A real change clears once more
                    // via autoresize() on that draw (two ESC[2J in one
                    // burst, no visible cost). Serial/Fixed mode never
                    // emits Resize; gated anyway so it stays byte-identical.
                    Event::Resize(c, r) => {
                        if web_pty {
                            terminal_tui.clear()?;
                        }
                        app.viewport_cols = c;
                        app.viewport_rows = r;
                        // Winsize pixels may have arrived/changed (browser
                        // attach, zoom): re-derive the cell size and rebuild
                        // the pane's encoder for the new geometry.
                        if gfx.refresh_geometry()
                            && let Some(pane) = app.media.as_mut()
                            && let Some(proto) = gfx.make_protocol(pane.image.clone())
                        {
                            pane.protocol = proto;
                        }
                    }
                    // A bracketed-paste blob: the terminal's clipboard paste
                    // on either transport (xterm.js wraps it once it has seen
                    // the mode set, which embra-web sends on every attach; a
                    // serial terminal once `open_screen` set it) or the web
                    // editor's injection.
                    Event::Paste(s) => {
                        lock.input(std::time::Instant::now());
                        apply_paste(&mut app, &s)
                    }
                    _ => {}
                }
            }

            // Expression panel poll (EXPR-01)
            _ = expression_tick.tick() => {
                // Under a deadline: the loop is one task, and a gateway that
                // stalls would freeze the screen and the keys with it (#62).
                if let Ok(Ok((content, version))) =
                    tokio::time::timeout(EXPRESSION_POLL_TIMEOUT, client.get_expression()).await
                    && version != app.expression_version
                {
                    app.expression_content = content;
                    app.expression_version = version;
                    // New content — snap the panel scroll back to the
                    // tail so the operator isn't pinned into the old
                    // expression.
                    app.expression_scroll = 0;
                }
            }

            // Media pane: a fetched + decoded image is ready (or failed).
            Some((id, result)) = media_rx.recv() => {
                if app.media_loading.as_deref() == Some(id.as_str()) {
                    app.media_loading = None;
                }
                match result {
                    Ok((meta, image)) => {
                        if let Some(protocol) = gfx.make_protocol(image.clone()) {
                            app.media = Some(graphics::MediaPane { meta, image, protocol });
                            app.media_visible = true;
                            app.scroll_offset = 0;
                        }
                    }
                    Err(e) => {
                        app.messages.push(DisplayMessage::system_with_tz(
                            format!("media pane: {} — {}", id, e),
                            &app.config_tz,
                        ));
                    }
                }
            }

            // Tick for animations (thinking dots)
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                // Just redraw
            }
        }

        // Media pane fetch, spawned OUTSIDE the select! (same seam as the
        // stop unary): the event handler only records the request. One
        // fetch in flight at a time — a burst of MediaRef frames in one
        // turn shows the newest that finishes, not a pile-up of decodes.
        if let Some(m) = app.pending_media_fetch.take()
            && gfx.enabled()
            && app.media_loading.is_none()
        {
            {
                let id = m.id.clone();
                app.media_loading = Some(id.clone());
                let client = client.media_client();
                let tx = media_tx.clone();
                let target = graphics::pane_target_px(app.viewport_cols, gfx.font_size());
                tokio::spawn(async move {
                    let result = match crate::grpc_client::fetch_media(client, &id).await {
                        Ok((meta, bytes)) => {
                            match tokio::task::spawn_blocking(move || graphics::decode_for_pane(&bytes, target)).await {
                                Ok(Ok(img)) => Ok((meta, img)),
                                Ok(Err(e)) => Err(e),
                                Err(e) => Err(format!("decode task failed: {e}")),
                            }
                        }
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = tx.send((id, result)).await;
                });
            }
        }

        // Out-of-band stop, consumed OUTSIDE the select! so the unary
        // call doesn't contend with the expression-poll arm for `client`
        // (two &mut client select arms would not compile). Set by the
        // /stop intercept and by Esc-while-busy.
        if app.stop_requested {
            app.stop_requested = false;
            let line = match tokio::time::timeout(STOP_TIMEOUT, client.stop_turn()).await {
                Ok(Ok(true)) => "Stop requested — interrupting the current turn…".to_string(),
                Ok(Ok(false)) => "No turn in flight — nothing to stop.".to_string(),
                Ok(Err(e)) => format!("Stop failed: {}", e),
                Err(_) => format!(
                    "Stop failed: the gateway did not answer within {} s.",
                    STOP_TIMEOUT.as_secs()
                ),
            };
            app.messages.push(DisplayMessage::system_with_tz(&line, &app.config_tz));
        }
    }

    Ok(())
}

fn handle_console_event(event: ConsoleEvent, app: &mut AppState) {
    match event {
        ConsoleEvent::Token(text) => {
            app.thinking = false;
            app.thinking_since = None;
            match &mut app.streaming_text {
                Some(s) => s.push_str(&text),
                None => app.streaming_text = Some(text),
            }
        }
        ConsoleEvent::ResponseDone(full) => {
            app.streaming_text = None;
            app.thinking = false;
            app.thinking_since = None;
            // Live reasoning is intentionally NOT cleared here — the
            // operator can keep reading the last turn's reasoning until
            // they submit their next message (clear sites: user submit,
            // SystemMessage::Error, ModeTransition).
            //
            // A Done without text ends a turn that failed or was stopped
            // before any text: it clears the live state above and adds no
            // empty line (the mobile chat has the same guard).
            if !full.trim().is_empty() {
                app.messages.push(DisplayMessage::new_with_tz(&app.config_name, &full, &app.config_tz));
            }
            app.scroll_offset = 0;
        }
        ConsoleEvent::SystemMessage { content, msg_type } => {
            match msg_type.as_str() {
                // SYSTEM_MESSAGE_TYPE_TRANSCRIPT_RESET == 6: the frames
                // that follow replay a session's history (an attach,
                // /switch, /new). The transcript starts over; `content`
                // names the session and is not a row.
                "6" => {
                    app.messages.clear();
                    app.scroll_offset = 0;
                }
                // SYSTEM_MESSAGE_TYPE_RECONNECTION == 5: a replayed turn
                // renders as its speaker, marked `history` where a live row
                // shows its time; any other reconnection row (the attach
                // notice) stays a system row.
                "5" => {
                    let row = if let Some(text) = content.strip_prefix("[user] ") {
                        DisplayMessage::history("user", text)
                    } else if let Some(text) = content.strip_prefix("[assistant] ") {
                        DisplayMessage::history("assistant", text)
                    } else {
                        DisplayMessage::system_with_tz(&content, &app.config_tz)
                    };
                    app.messages.push(row);
                    app.scroll_offset = 0;
                }
                // SYSTEM_MESSAGE_TYPE_MIRROR_BEGIN == 7: a turn this console
                // did not start begins. `content` is the row the turn is
                // saved under, as a replayed row is written; it is a live
                // row here, and the turn's own frames follow it.
                "7" => {
                    let text = content.strip_prefix("[user] ").unwrap_or(&content);
                    app.messages.push(DisplayMessage::new_with_tz("user", text, &app.config_tz));
                    app.scroll_offset = 0;
                }
                // SYSTEM_MESSAGE_TYPE_MIRROR_END == 8: that turn's frames
                // are through. Its `Done` closed its reply; this is no row.
                "8" => {}
                // SYSTEM_MESSAGE_TYPE_HISTORY_LENGTH == 9: how many messages
                // the session's history holds, for a page that reconnects
                // and draws only the rows it lacks. This console redraws
                // every replay whole (the reset above): no row.
                "9" => {}
                other => {
                    // SYSTEM_MESSAGE_TYPE_ERROR == 3. Brain failures during
                    // a turn should not leave stale reasoning on the panel.
                    if other == "3" {
                        app.clear_live_reasoning();
                    }
                    app.messages.push(DisplayMessage::system_with_tz(&content, &app.config_tz));
                    app.scroll_offset = 0;
                }
            }
        }
        ConsoleEvent::ToolExecution {
            seq,
            name,
            input_json,
            result,
            is_error,
        } => {
            // The duration stashed when the brain cleared the tool, for
            // this tool; another tool's stash, or none, gives a row
            // without one — never a lost row.
            let elapsed = match app.last_tool_run.take() {
                Some((tool, elapsed)) if tool == name => Some(elapsed),
                _ => None,
            };
            let started_at = chrono::Utc::now()
                - chrono::TimeDelta::from_std(elapsed.unwrap_or_default()).unwrap_or_default();
            app.messages.push(
                DisplayMessage::tool_native(&name, &input_json, &result, is_error, &app.config_tz)
                    .stamped(seq, started_at, elapsed, &app.config_tz),
            );
            app.scroll_offset = 0;
        }
        ConsoleEvent::ThinkingState { is_thinking, name, current_tool } => {
            app.thinking = is_thinking;
            // The wait for the model starts at each announcement of a
            // model call, which names no tool, and at the end of a tool
            // (the frame that clears its name): the indicator counts the
            // wait for this call, not the length of the turn.
            if !is_thinking {
                app.thinking_since = None;
            } else if current_tool.is_none() {
                app.thinking_since = Some(std::time::Instant::now());
            }
            if !name.is_empty() {
                app.thinking_name = name;
            }
            match current_tool {
                Some(tool) => {
                    // Only restart the elapsed clock if the tool name
                    // actually changed — duplicate signals during a single
                    // dispatch shouldn't reset the displayed "(Ns)".
                    if app.current_tool.as_deref() != Some(&tool) {
                        app.current_tool_started = Some(std::time::Instant::now());
                    }
                    app.current_tool = Some(tool);
                }
                None => {
                    // The brain clears the tool before it sends the call's
                    // frame: keep the name and the elapsed time for that
                    // frame's marker row.
                    app.last_tool_run = app
                        .current_tool
                        .take()
                        .zip(app.current_tool_started.take().map(|s| s.elapsed()));
                }
            }
        }
        ConsoleEvent::ModeTransition { to_mode, message } => {
            // Mode change resets per-turn UI context — drop any pending
            // reasoning from the prior phase.
            app.clear_live_reasoning();
            // A move into another mode ends the question of the mode before:
            // the first boot's setup that another console finished leaves
            // no selector whose default an Enter would send as a message. A
            // status line in the same mode (another console's `/switch`
            // sends one) leaves open a question this console was asked
            // (`/provider --setup`'s steps), the mask of a secret with it:
            // the brain still waits for the key.
            if !app.is_in_mode(to_mode) {
                app.end_question();
            }
            // Parse name from message (format: "... — Name: <name> — ...")
            if let Some(name_part) = message.split("Name: ").nth(1) {
                let name = name_part.split(" — ").next().unwrap_or(name_part).trim().to_string();
                if !name.is_empty() {
                    app.config_name = name.clone();
                    app.thinking_name = name;
                }
            }

            // Parse timezone from message (format: "... — TZ: <tz>")
            if let Some(tz_part) = message.split("TZ: ").nth(1) {
                let tz = tz_part.split(" — ").next().unwrap_or(tz_part).trim().to_string();
                if !tz.is_empty() {
                    app.config_tz = tz;
                }
            }

            // Parse brain model from message (format: "... — Brain: <model>")
            // Added in Sprint 4 so the status bar reflects the active
            // provider after wizard / /provider switches without a
            // proto-level addition.
            if let Some(brain_part) = message.split("Brain: ").nth(1) {
                let model = brain_part.split(" — ").next().unwrap_or(brain_part).trim().to_string();
                if !model.is_empty() {
                    app.provider_model = model;
                }
            }

            // to_mode: 1=Setup, 2=Learning, 3=Operational
            match to_mode {
                1 => {
                    app.mode = AppMode::Setup(SetupState { step: SetupStep::Name });
                }
                2 => {
                    app.mode = AppMode::Learning;
                }
                3 => {
                    // Extract session name (format: "Operational — Name: <name> — Session: <name> — TZ: <tz>")
                    let session = message.split("Session: ")
                        .nth(1)
                        .and_then(|s| s.split(" — ").next())
                        .unwrap_or("main")
                        .to_string();
                    app.mode = AppMode::Operational { session_name: session };
                }
                _ => {}
            }
            // Don't display the raw ModeTransition message (it has internal metadata)
            app.scroll_offset = 0;
        }
        ConsoleEvent::SetupPrompt { field_type, prompt, options, default_value } => {
            app.messages.push(DisplayMessage::system_with_tz(&prompt, &app.config_tz));

            // The question before this one is over. A secret that is asked
            // for once more keeps what stands in the box.
            let secret = field_type == "secret";
            if !secret {
                app.end_question();
            }
            app.selector = None;
            // Each prompt says whether its answer is a secret (#20).
            app.secret_prompt = secret;

            if (field_type == "confirm" || field_type == "selector") && !options.is_empty() {
                app.selector = Some(Selector::new(options));
            }

            // Each prompt's own default, an empty one clearing the last:
            // a stale default would be sent for an empty answer to the
            // next text prompt.
            app.setup_default = (!default_value.is_empty()).then_some(default_value);

            // Update setup step
            if let AppMode::Setup(ref mut setup) = app.mode {
                setup.step = AppState::infer_setup_step(&prompt);
            }

            app.scroll_offset = 0;
        }
        ConsoleEvent::SetupEnded => app.end_question(),
        ConsoleEvent::ReasoningDelta(text) => {
            append_live_reasoning(&mut app.live_reasoning, &text);
        }
        ConsoleEvent::Media(m) => {
            // Text card on every surface; the graphics pane layers on top
            // of it for live frames. History replays only arm `/media`
            // (no auto-open on every reconnect).
            app.messages.push(DisplayMessage::media_with_tz(&m, &app.config_tz));
            app.scroll_offset = 0;
            app.last_media_id = Some(m.id.clone());
            if !m.replay {
                app.pending_media_fetch = Some(m);
            }
        }
        ConsoleEvent::File(f) => {
            // A text card only: there are no bytes to fetch and no pane. A
            // live offer (`file_offer`, `/download`) is also announced to
            // the web terminal once, so the browser starts the download by
            // itself; a replay on attach is not.
            app.messages.push(DisplayMessage::file_with_tz(&f, &app.config_tz));
            app.scroll_offset = 0;
            if !f.replay && f.origin == "offered" && std::env::var("EMBRA_WEB_PTY").is_ok() {
                state::announce_download(&f.path);
            }
        }
    }
}

/// Append a reasoning shard to the live buffer, hard-capping at
/// `MAX_LIVE_REASONING_BYTES` (64 KiB). When the cap would be
/// exceeded we drop the oldest content (UTF-8 boundary safe via
/// `char_indices`). The buffer is transient — cleared at turn end —
/// so the cap exists only to prevent pathological streams from
/// growing console memory unbounded.
fn append_live_reasoning(buffer: &mut String, shard: &str) {
    const MAX_LIVE_REASONING_BYTES: usize = 64 * 1024;
    if shard.is_empty() {
        return;
    }
    if shard.len() >= MAX_LIVE_REASONING_BYTES {
        // Single shard already exceeds cap — keep only its tail.
        let tail_start = shard.len() - MAX_LIVE_REASONING_BYTES;
        let safe_start = shard
            .char_indices()
            .find(|(i, _)| *i >= tail_start)
            .map(|(i, _)| i)
            .unwrap_or(shard.len());
        buffer.clear();
        buffer.push_str(&shard[safe_start..]);
        return;
    }
    let needed = buffer.len() + shard.len();
    if needed > MAX_LIVE_REASONING_BYTES {
        // Drop oldest bytes to make room. Walk forward to a UTF-8
        // boundary >= drop_amount so we never split a char.
        let drop_amount = needed - MAX_LIVE_REASONING_BYTES;
        let safe_drop = buffer
            .char_indices()
            .find(|(i, _)| *i >= drop_amount)
            .map(|(i, _)| i)
            .unwrap_or(buffer.len());
        buffer.replace_range(..safe_drop, "");
    }
    buffer.push_str(shard);
}

/// A slash command for the brain, from its line.
fn slash_command(line: &str) -> ConversationRequest {
    let (command, args) = embra_tools_core::split_command(line);
    ConversationRequest {
        request_type: Some(conversation_request::RequestType::SlashCommand(SlashCommand { command: command.to_string(), args: args.to_string() })),
    }
}

/// What was typed, as the message to the brain, with its row in the
/// transcript. The answer to a prompt for a secret is marked as one
/// (`UserMessage.secret_answer`) and its row names its length alone. A
/// command that carries a secret is sent as the command it is, by whatever
/// way it came (a paste that ends in a blank line, `/ml`, the page's
/// editor): as a message its token would go to the model.
fn typed_message(app: &mut AppState, content: String) -> ConversationRequest {
    if !app.secret_prompt && embra_tools_core::holds_a_secret(&content) {
        app.clear_live_reasoning();
        return slash_command(content.trim());
    }
    let secret_answer = std::mem::take(&mut app.secret_prompt);
    let shown = if secret_answer { secret_row_text(&content) } else { content.clone() };
    app.messages.push(DisplayMessage::new_with_tz("user", &shown, &app.config_tz));
    app.clear_live_reasoning();
    ConversationRequest {
        request_type: Some(conversation_request::RequestType::UserMessage(UserMessage { content, secret_answer, ..Default::default() })),
    }
}

async fn handle_key_event(
    key: KeyEvent,
    app: &mut AppState,
    in_tx: &mpsc::Sender<ConversationRequest>,
) -> Result<()> {
    match (key.code, key.modifiers) {
        // Selector navigation
        (KeyCode::Up, _) if app.selector.is_some() => {
            if let Some(ref mut sel) = app.selector {
                sel.up();
            }
            // The view goes back to the options, where the selection moved.
            app.scroll_offset = 0;
        }
        (KeyCode::Down, _) if app.selector.is_some() => {
            if let Some(ref mut sel) = app.selector {
                sel.down();
            }
            app.scroll_offset = 0;
        }

        // Enter — send input or selector choice (multi-line aware)
        //
        // `_` takes every modifier. An arm for Enter with one (Alt, Shift)
        // has to stand ABOVE this one, or it never runs.
        (KeyCode::Enter, _) => {
            if let Some(selector) = app.selector.take() {
                // Send selector choice; the prompt's default goes with it.
                let choice = selector.current().to_string();
                app.setup_default = None;
                app.clear_live_reasoning();
                let _ = in_tx.send(ConversationRequest {
                    request_type: Some(conversation_request::RequestType::UserMessage(
                        UserMessage { content: choice, ..Default::default() }
                    )),
                }).await;
            } else if let Some(pasted) = app.pasted_lines.take() {
                // The staged text, then what was typed after it
                // (`apply_paste`); the box is empty afterwards.
                let tail = std::mem::take(&mut app.input_buffer);
                app.cursor_pos = 0;
                let content = pasted.join("\n") + &tail;
                if app.guardian_capture {
                    // Guardian capture: deliver the pasted module to the
                    // brain's /guardian define path, not a model turn.
                    app.guardian_capture = false;
                    app.multiline_mode = false;
                    app.messages.push(DisplayMessage::system_with_tz("Submitting Guardian tool module…", &app.config_tz));
                    app.clear_live_reasoning();
                    let _ = in_tx.send(ConversationRequest {
                        request_type: Some(conversation_request::RequestType::SlashCommand(
                            SlashCommand { command: "/guardian".to_string(), args: format!("define\n{content}") }
                        )),
                    }).await;
                } else {
                    let _ = in_tx.send(typed_message(app, content)).await;
                }
            } else if app.multiline_mode {
                // Multi-line mode: check if the last line is "." (send terminator)
                let last_line_is_dot = app.input_buffer
                    .rsplit_once('\n')
                    .map(|(_, last)| last.trim() == ".")
                    .unwrap_or_else(|| app.input_buffer.trim() == ".");

                if last_line_is_dot {
                    // Remove the "." terminator line and send
                    if let Some(pos) = app.input_buffer.rfind('\n') {
                        app.input_buffer.truncate(pos);
                    } else {
                        // Buffer is just "." — clear it and don't send
                        app.input_buffer.clear();
                        app.cursor_pos = 0;
                        app.multiline_mode = false;
                        app.guardian_capture = false;
                        return Ok(());
                    }
                    let input = app.input_buffer.trim().to_string();
                    app.input_buffer.clear();
                    app.cursor_pos = 0;
                    app.multiline_mode = false;
                    let guardian = app.guardian_capture;
                    app.guardian_capture = false;

                    if !input.is_empty() {
                        if guardian {
                            // Guardian capture: deliver the typed module to
                            // the brain's /guardian define path.
                            app.messages.push(DisplayMessage::system_with_tz("Submitting Guardian tool module…", &app.config_tz));
                            app.clear_live_reasoning();
                            let _ = in_tx.send(ConversationRequest {
                                request_type: Some(conversation_request::RequestType::SlashCommand(
                                    SlashCommand { command: "/guardian".to_string(), args: format!("define\n{input}") }
                                )),
                            }).await;
                        } else {
                            let _ = in_tx.send(typed_message(app, input)).await;
                        }
                    }
                } else {
                    // Insert newline
                    let byte_pos = char_to_byte_pos(&app.input_buffer, app.cursor_pos);
                    app.input_buffer.insert(byte_pos, '\n');
                    app.cursor_pos += 1;
                }
            } else {
                let mut input = app.input_buffer.trim().to_string();
                app.input_buffer.clear();
                app.cursor_pos = 0;

                // Use setup default if empty
                if input.is_empty() {
                    if let Some(default) = app.setup_default.take() {
                        if !default.is_empty() {
                            input = default;
                        } else {
                            return Ok(());
                        }
                    } else {
                        return Ok(());
                    }
                }
                // An answer spends its question's default. A command is no
                // answer: before a session the brain answers it and the
                // question stands (`/ca import` at the wizard's name
                // question), so its default stands with it. In a session a
                // command ends the flow that asked, and the default with it.
                let is_command = app.is_a_command(&input);
                let question_stands = is_command && !matches!(app.mode, AppMode::Operational { .. });
                if !question_stands {
                    app.setup_default = None;
                }

                // Check for slash commands
                if is_command {
                    let (cmd, args) = embra_tools_core::split_command(&input);

                    // Handle /ml toggle locally (needs mutable app state)
                    if cmd == "/ml" {
                        app.multiline_mode = !app.multiline_mode;
                        let status = if app.multiline_mode {
                            "Multi-line mode ON. Type on multiple lines, then '.' on its own line to send."
                        } else {
                            "Multi-line mode OFF."
                        };
                        app.messages.push(DisplayMessage::system_with_tz(status, &app.config_tz));
                    } else if cmd == "/guardian-define" {
                        // Enter Guardian capture (reuses multi-line accumulation +
                        // bracketed paste). The next submitted buffer is sent as
                        // SlashCommand{"/guardian","define\n<module>"}.
                        app.guardian_capture = true;
                        app.multiline_mode = true;
                        app.messages.push(DisplayMessage::system_with_tz(
                            "Guardian: paste your Rust tool module (marker + GUARDIAN_* + fn run) and press Enter to send it; typed line by line, a lone '.' on its own line sends. It will be validated and built in the background.",
                            &app.config_tz,
                        ));
                    } else if cmd == "/stop" {
                        // Not sent in-band: the brain's Converse loop is
                        // parked inside the running turn, so a streamed
                        // SlashCommand would queue behind it. The main
                        // loop consumes this flag and fires the unary
                        // StopTurn RPC out-of-band (get_expression
                        // precedent — same channel, separate RPC).
                        app.stop_requested = true;
                    } else if cmd == "/media" {
                        // Console-local pane control (needs app state).
                        let note = match args.trim() {
                            "off" | "hide" => {
                                app.media_visible = false;
                                "Media pane hidden. /media shows the last image again.".to_string()
                            }
                            "" | "show" | "last" => {
                                if app.media.is_some() {
                                    app.media_visible = true;
                                    String::new()
                                } else if let Some(id) = app.last_media_id.clone() {
                                    app.pending_media_fetch = Some(embra_common::proto::brain::MediaRef {
                                        id,
                                        ..Default::default()
                                    });
                                    "Fetching the last image…".to_string()
                                } else {
                                    "No image yet — attach one (/attach) or ask for image_view.".to_string()
                                }
                            }
                            id => {
                                app.pending_media_fetch = Some(embra_common::proto::brain::MediaRef {
                                    id: id.to_string(),
                                    ..Default::default()
                                });
                                format!("Fetching {}…", id)
                            }
                        };
                        if !note.is_empty() {
                            app.messages.push(DisplayMessage::system_with_tz(&note, &app.config_tz));
                        }
                    } else if cmd == "/show-tools" {
                        // Console-local: how a tool call renders in the
                        // transcript. The web console's Tools tab keeps
                        // every call whatever the mode.
                        let note = match args.trim() {
                            "" => format!(
                                "Tool rows: {} ({}). Options: full | marker | off.",
                                app.show_tools.as_str(),
                                app.show_tools.describe()
                            ),
                            mode => match ShowTools::parse(mode) {
                                Some(m) => {
                                    app.show_tools = m;
                                    format!("Tool rows: {} ({}).", m.as_str(), m.describe())
                                }
                                None => "Usage: /show-tools [full|marker|off]".to_string(),
                            },
                        };
                        app.messages.push(DisplayMessage::system_with_tz(&note, &app.config_tz));
                    } else if commands::is_local_command(cmd) {
                        if let Some(output) = commands::handle_local_command(cmd, args, &app.config_name) {
                            app.messages.push(DisplayMessage::system_with_tz(&output, &app.config_tz));
                        }
                    } else {
                        // Send to brain via gRPC
                        app.clear_live_reasoning();
                        let _ = in_tx.send(slash_command(&input)).await;
                    }
                } else {
                    // Regular message, or the answer to the prompt that
                    // stands. A slash command above left a prompt for a
                    // secret as it is: whether the command ended the
                    // question is the brain's to say (`SetupEnded`).
                    let _ = in_tx.send(typed_message(app, input)).await;
                }
            }
        }

        // Expression-panel scroll (Shift chords). MUST sit before the
        // bare `(KeyCode::Up, _)` conversation-scroll arms below — the
        // `_` modifier wildcard would swallow Shift too. (That same
        // shadowing is why the old Alt+Enter newline arm never fired —
        // it sat below `(KeyCode::Enter, _)`; removed 2026-09-17, `/ml`
        // is the multi-line path.)
        // Guarded with `.contains` so SHIFT combined with other
        // modifiers still routes here. No-op while the panel is hidden
        // (small terminals) so invisible state can't drift. Offsets
        // count rows from the bottom, mirroring `scroll_offset`.
        (KeyCode::Up, m) if m.contains(KeyModifiers::SHIFT) => {
            if app.expression_panel_visible() {
                app.expression_scroll = app.expression_scroll.saturating_add(1);
            }
        }
        (KeyCode::Down, m) if m.contains(KeyModifiers::SHIFT) => {
            if app.expression_panel_visible() {
                app.expression_scroll = app.expression_scroll.saturating_sub(1);
            }
        }
        (KeyCode::PageUp, m) if m.contains(KeyModifiers::SHIFT) => {
            if app.expression_panel_visible() {
                app.expression_scroll = app.expression_scroll.saturating_add(5);
            }
        }
        (KeyCode::PageDown, m) if m.contains(KeyModifiers::SHIFT) => {
            if app.expression_panel_visible() {
                app.expression_scroll = app.expression_scroll.saturating_sub(5);
            }
        }

        // Scroll
        (KeyCode::Up, _) => {
            app.scroll_offset = app.scroll_offset.saturating_add(1);
        }
        (KeyCode::Down, _) => {
            app.scroll_offset = app.scroll_offset.saturating_sub(1);
        }
        (KeyCode::PageUp, _) => {
            app.scroll_offset = app.scroll_offset.saturating_add(10);
        }
        (KeyCode::PageDown, _) => {
            app.scroll_offset = app.scroll_offset.saturating_sub(10);
        }

        // Backspace. With nothing before the cursor but a staged paste, it
        // drops the paste: the one way out of a paste made by mistake.
        (KeyCode::Backspace, _) => {
            if app.cursor_pos > 0 {
                app.cursor_pos -= 1;
                let byte_pos = char_to_byte_pos(&app.input_buffer, app.cursor_pos);
                app.input_buffer.remove(byte_pos);
            } else if app.pasted_lines.is_some() {
                app.pasted_lines = None;
            }
        }

        // Delete
        (KeyCode::Delete, _) => {
            if app.cursor_pos < char_count(&app.input_buffer) {
                let byte_pos = char_to_byte_pos(&app.input_buffer, app.cursor_pos);
                app.input_buffer.remove(byte_pos);
            }
        }

        // Home/End
        (KeyCode::Home, _) => {
            app.cursor_pos = 0;
        }
        (KeyCode::End, _) => {
            app.cursor_pos = char_count(&app.input_buffer);
        }

        // Left/Right cursor
        (KeyCode::Left, _) => {
            app.cursor_pos = app.cursor_pos.saturating_sub(1);
        }
        (KeyCode::Right, _) => {
            if app.cursor_pos < char_count(&app.input_buffer) {
                app.cursor_pos += 1;
            }
        }

        // Ctrl+<letter> chords are deliberate no-ops. There is no quit
        // chord: the console is a supervised child on both transports
        // (embra-web respawns it; embrad's restart budget halts the
        // serial console after 10 exits), so a Ctrl+C/Ctrl+D exit only
        // ever cost restart budget. Without this arm the catch-all below
        // would type the letter (Ctrl+C → "c"). Esc still stops a turn.
        (KeyCode::Char(_), m) if m.contains(KeyModifiers::CONTROL) => {}

        // Character input
        (KeyCode::Char(c), _) => {
            let byte_pos = char_to_byte_pos(&app.input_buffer, app.cursor_pos);
            app.input_buffer.insert(byte_pos, c);
            app.cursor_pos += 1;
            app.scroll_offset = 0; // Auto-scroll to bottom on typing
        }

        // Esc = operator stop, only while a turn is busy (thinking or
        // streaming) — an idle Esc stays a no-op so it can't grow
        // surprising meanings. The main loop consumes the flag and fires
        // the out-of-band StopTurn unary.
        //
        // Not a match guard: this arm takes every Esc, busy or idle. As a
        // guard, an idle Esc would fall through to whatever arm is added
        // below it.
        //
        // Nothing else is bound to a sequence that starts with ESC. On the
        // serial line such a sequence can arrive split, its first byte
        // alone, and that byte is this key: it would stop a running turn.
        #[expect(
            clippy::collapsible_match,
            reason = "this arm must take every Esc, idle included"
        )]
        (KeyCode::Esc, _) => {
            if app.thinking || app.streaming_text.is_some() {
                app.stop_requested = true;
            }
        }

        _ => {}
    }

    Ok(())
}

/// Convert a char index to a byte index in a string.
/// cursor_pos is a character offset; String::insert/remove need byte offsets.
fn char_to_byte_pos(s: &str, char_pos: usize) -> usize {
    s.char_indices()
        .nth(char_pos)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

/// Return the number of characters in a string (not bytes).
fn char_count(s: &str) -> usize {
    s.chars().count()
}

/// The screen on a real terminal that nobody is sitting at.
///
/// The web console's PTY has no terminal emulator on it when the console
/// starts — embra-web spawns the console before any browser attaches — and
/// a browser that attaches as an observer may not write to it at all. A
/// serial line has one only while an operator's terminal is connected. So
/// whatever the console asks its terminal, nobody may answer.
#[cfg(test)]
mod screen_tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::time::Instant;

    /// Marks the re-executed test binary as the console on the PTY, and
    /// says which transport it is on.
    const CHILD_ENV: &str = "EMBRA_SCREEN_TEST_CHILD";
    const OK: &str = "screen-came-up";
    const FAILED: &str = "screen-failed";
    /// crossterm gives a terminal two seconds to answer a query.
    const DEADLINE: Duration = Duration::from_secs(10);
    /// "Where is the cursor?" — Device Status Report 6.
    const CURSOR_QUERY: &[u8] = b"\x1b[6n";
    /// Bracketed paste on: the one request the console makes of its
    /// terminal, on both transports, and one that needs no answer.
    const PASTE_MODE_SET: &[u8] = b"\x1b[?2004h";

    /// Not a test of its own: what `the_screen_comes_up_*` run on their PTY.
    /// The console's own startup — open, clear, clear, draw — and then what
    /// the Resize arm does on every browser attach: clear, draw.
    #[test]
    #[ignore = "helper process for the screen tests"]
    fn screen_child() {
        let Ok(transport) = std::env::var(CHILD_ENV) else {
            return;
        };
        let outcome = (|| -> Result<()> {
            let mut screen = open_screen(transport == "web", 80, 24)?;
            screen.clear()?;
            screen.clear()?;
            screen.draw(|f| f.render_widget(ratatui::widgets::Paragraph::new("first-frame"), f.area()))?;
            screen.clear()?;
            screen.draw(|f| f.render_widget(ratatui::widgets::Paragraph::new("repainted"), f.area()))?;
            Ok(())
        })();
        let _ = disable_raw_mode();
        match outcome {
            Ok(()) => println!("\r\n{OK}"),
            Err(e) => println!("\r\n{FAILED}: {e}"),
        }
    }

    /// A PTY of 80x24 with the test binary as the console on its slave
    /// side. Returns the master side; nothing is ever written to it.
    fn console_on_a_pty(transport: &str) -> (OwnedFd, std::process::Child) {
        let (mut master, mut slave) = (0, 0);
        let size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 800, ws_ypixel: 480 };
        // SAFETY: openpty fills the two descriptors; the winsize is a plain
        // C struct that outlives the call.
        let rc = unsafe {
            libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size)
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: both descriptors were just opened and are owned here.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", "--nocapture", "terminal::screen_tests::screen_child"])
            .env(CHILD_ENV, transport)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: between fork and exec, only async-signal-safe calls: the
        // child becomes a session leader with the PTY as its terminal.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn the console stand-in");
        (master, child)
    }

    /// Everything the console wrote, up to its verdict.
    fn read_until_verdict(master: &OwnedFd) -> Vec<u8> {
        let mut seen = Vec::new();
        let start = Instant::now();
        let mut buf = [0u8; 4096];
        loop {
            let text = String::from_utf8_lossy(&seen);
            if text.contains(OK) || text.contains(FAILED) {
                return seen;
            }
            assert!(
                start.elapsed() < DEADLINE,
                "no verdict within {DEADLINE:?}; the console wrote:\n{}",
                text.escape_debug()
            );
            let mut fds = [libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            // SAFETY: one valid pollfd, a bounded wait.
            if unsafe { libc::poll(fds.as_mut_ptr(), 1, 100) } <= 0 {
                continue;
            }
            // SAFETY: reads into a buffer of the stated length.
            let n = unsafe { libc::read(master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                seen.extend_from_slice(&buf[..n as usize]);
            }
        }
    }

    fn the_screen_comes_up(transport: &str) {
        let (master, mut child) = console_on_a_pty(transport);
        let seen = read_until_verdict(&master);
        let _ = child.kill();
        let _ = child.wait();
        let text = String::from_utf8_lossy(&seen);
        assert!(text.contains(OK), "{transport}: the console wrote:\n{}", text.escape_debug());
        // Both frames reached the terminal (a draw sends what differs from
        // a blank screen, so each word arrives in one piece).
        assert!(
            text.contains("first-frame") && text.contains("repainted"),
            "{transport}: the console wrote:\n{}",
            text.escape_debug()
        );
        assert!(
            !seen.windows(CURSOR_QUERY.len()).any(|w| w == CURSOR_QUERY),
            "{transport}: the console asked the terminal for its cursor:\n{}",
            text.escape_debug()
        );
        // A multi-line paste is one event on both transports (Embra #14).
        assert!(
            seen.windows(PASTE_MODE_SET.len()).any(|w| w == PASTE_MODE_SET),
            "{transport}: the console did not set bracketed paste:\n{}",
            text.escape_debug()
        );
    }

    #[test]
    fn the_screen_comes_up_on_a_web_pty_nobody_is_attached_to() {
        the_screen_comes_up("web");
    }

    #[test]
    fn the_screen_comes_up_on_a_serial_line_nobody_is_attached_to() {
        the_screen_comes_up("serial");
    }
}

#[cfg(test)]
mod setup_default_tests {
    use super::*;

    fn prompt(field_type: &str, default_value: &str) -> ConsoleEvent {
        ConsoleEvent::SetupPrompt {
            field_type: field_type.to_string(),
            prompt: "Which AI provider would you like to use?".to_string(),
            options: if field_type == "selector" { vec!["a".to_string(), "b".to_string()] } else { vec![] },
            default_value: default_value.to_string(),
        }
    }

    /// Every setup prompt sets its own default, and an empty one clears
    /// the last: Enter on an empty text line never sends a stale default
    /// (the provider label as an API key, say).
    #[test]
    fn a_setup_prompt_sets_its_own_default_and_an_empty_one_clears_it() {
        let mut app = AppState::new();
        handle_console_event(prompt("text", "Embra"), &mut app);
        assert_eq!(app.setup_default.as_deref(), Some("Embra"));
        handle_console_event(prompt("selector", ""), &mut app);
        assert_eq!(app.setup_default, None, "a selector with no default clears the name's");
        handle_console_event(prompt("text", "none"), &mut app);
        assert_eq!(app.setup_default.as_deref(), Some("none"));
        handle_console_event(prompt("text", ""), &mut app);
        assert_eq!(app.setup_default, None);
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;

    #[test]
    fn reasoning_delta_appends_to_live_buffer() {
        let mut app = AppState::new();
        handle_console_event(ConsoleEvent::ReasoningDelta("first ".to_string()), &mut app);
        handle_console_event(ConsoleEvent::ReasoningDelta("second".to_string()), &mut app);
        assert_eq!(app.live_reasoning, "first second");
    }

    #[test]
    fn response_done_preserves_live_reasoning() {
        // Lifecycle: live reasoning persists past ResponseDone so the
        // operator can keep reading the last turn's reasoning between
        // turns. Cleared only on the next user submit (or error /
        // mode change).
        let mut app = AppState::new();
        app.live_reasoning = "kept across the gap".to_string();
        handle_console_event(ConsoleEvent::ResponseDone("ok".to_string()), &mut app);
        assert_eq!(app.live_reasoning, "kept across the gap");
    }

    /// The web console's indicator says how long the model has been waited
    /// for. The wait is timed from each announcement of a model call and
    /// from the end of a tool, and ends with the answer's first token.
    #[test]
    fn the_wait_for_the_model_is_timed_from_each_announcement_of_a_call() {
        let mut app = AppState::new();
        assert!(app.thinking_since.is_none());
        assert!(!app.thinking_minutes, "off until the web console turns it on: the serial line stays as it was");
        let think = |tool: Option<&str>, on: bool| ConsoleEvent::ThinkingState {
            is_thinking: on,
            name: "Embra".to_string(),
            current_tool: tool.map(str::to_string),
        };

        handle_console_event(think(None, true), &mut app);
        let first = app.thinking_since.expect("a model call is waited for");
        // A tool runs: the tool's line has its own clock, and the wait keeps its start.
        handle_console_event(think(Some("calculate"), true), &mut app);
        assert_eq!(app.thinking_since, Some(first));
        // The tool is cleared and the model is asked again: the wait is this call's.
        handle_console_event(think(None, true), &mut app);
        assert!(app.thinking_since.expect("still waited for") >= first);

        handle_console_event(ConsoleEvent::Token("Four".to_string()), &mut app);
        assert!(app.thinking_since.is_none(), "the answer began");
        handle_console_event(think(None, true), &mut app);
        handle_console_event(think(None, false), &mut app);
        assert!(app.thinking_since.is_none(), "the brain said the wait is over");
        handle_console_event(think(None, true), &mut app);
        handle_console_event(ConsoleEvent::ResponseDone(String::new()), &mut app);
        assert!(app.thinking_since.is_none(), "the turn closed");
    }

    #[test]
    fn a_done_frame_without_text_adds_no_message() {
        // The brain ends a failed stream with a Done carrying no text:
        // the live text and the typing indicator go, no empty line stays.
        let mut app = AppState::new();
        handle_console_event(ConsoleEvent::Token("partial".to_string()), &mut app);
        app.thinking = true;
        let before = app.messages.len();
        handle_console_event(ConsoleEvent::ResponseDone(String::new()), &mut app);
        assert_eq!(app.messages.len(), before);
        assert!(app.streaming_text.is_none());
        assert!(!app.thinking);
        // A Done with text still lands as the turn's message.
        handle_console_event(ConsoleEvent::ResponseDone("ok".to_string()), &mut app);
        assert_eq!(app.messages.len(), before + 1);
    }

    #[test]
    fn error_system_message_clears_live_reasoning() {
        let mut app = AppState::new();
        app.live_reasoning = "in flight".to_string();
        handle_console_event(
            ConsoleEvent::SystemMessage {
                content: "boom".to_string(),
                msg_type: "3".to_string(), // SYSTEM_MESSAGE_TYPE_ERROR
            },
            &mut app,
        );
        assert!(app.live_reasoning.is_empty());
    }

    #[test]
    fn info_system_message_does_not_clear_live_reasoning() {
        let mut app = AppState::new();
        app.live_reasoning = "in flight".to_string();
        handle_console_event(
            ConsoleEvent::SystemMessage {
                content: "fyi".to_string(),
                msg_type: "1".to_string(), // SYSTEM_MESSAGE_TYPE_INFO
            },
            &mut app,
        );
        assert_eq!(app.live_reasoning, "in flight");
    }

    #[test]
    fn mode_transition_clears_live_reasoning() {
        let mut app = AppState::new();
        app.live_reasoning = "old phase".to_string();
        handle_console_event(
            ConsoleEvent::ModeTransition {
                to_mode: 3,
                message: "Operational — Name: Embra — Session: main — TZ: UTC".to_string(),
            },
            &mut app,
        );
        assert!(app.live_reasoning.is_empty());
    }

    #[test]
    fn append_live_reasoning_caps_at_64_kib_with_tail_keep() {
        // Pathological single-shard input larger than the cap should
        // truncate to the tail.
        let mut buf = String::new();
        let big = "a".repeat(64 * 1024 + 100);
        append_live_reasoning(&mut buf, &big);
        assert_eq!(buf.len(), 64 * 1024);
        // Tail of the original input is what remains.
        assert!(buf.ends_with(&"a".repeat(10)));
    }

    #[test]
    fn append_live_reasoning_drops_oldest_to_fit_within_cap() {
        let mut buf = "x".repeat(64 * 1024 - 5);
        append_live_reasoning(&mut buf, "yyyyyyyyyy"); // 10 bytes
        assert_eq!(buf.len(), 64 * 1024 - 5 + 10 - 5);
        // Note: 5 bytes dropped from the front; the new shard's full
        // 10 bytes are appended.
        assert!(buf.ends_with("yyyyyyyyyy"));
    }

    #[test]
    fn append_live_reasoning_handles_utf8_drop_safely() {
        // Multi-byte chars at the drop boundary must not be split.
        let mut buf = "é".repeat(32 * 1024); // 2 bytes per é = 64 KiB exactly
        let original_byte_len = buf.len();
        append_live_reasoning(&mut buf, "abc");
        assert!(buf.len() <= 64 * 1024);
        assert!(buf.ends_with("abc"));
        // Ensure no panic from splitting a multi-byte char — buffer
        // remains valid UTF-8 (which String guarantees structurally
        // anyway, but the test crashes if `replace_range` were called
        // on a non-boundary).
        assert!(std::str::from_utf8(buf.as_bytes()).is_ok());
        assert!(buf.len() < original_byte_len + 3 + 1); // grew by ≤ shard+1
    }

    #[test]
    fn empty_shard_is_no_op() {
        let mut buf = "kept".to_string();
        append_live_reasoning(&mut buf, "");
        assert_eq!(buf, "kept");
    }

    #[test]
    fn clear_live_reasoning_resets_panel_scroll() {
        // The clear helper is the single seam every clear site routes
        // through — reasoning and scroll offset must drop together so
        // the operator is never scrolled into vanished content.
        let mut app = AppState::new();
        app.live_reasoning = "some reasoning".to_string();
        app.expression_scroll = 7;
        app.clear_live_reasoning();
        assert!(app.live_reasoning.is_empty());
        assert_eq!(app.expression_scroll, 0);
    }

    #[test]
    fn error_system_message_resets_panel_scroll() {
        let mut app = AppState::new();
        app.live_reasoning = "reasoning".to_string();
        app.expression_scroll = 3;
        handle_console_event(
            ConsoleEvent::SystemMessage {
                content: "Brain error: boom".to_string(),
                msg_type: "3".to_string(),
            },
            &mut app,
        );
        assert!(app.live_reasoning.is_empty());
        assert_eq!(app.expression_scroll, 0);

        // Non-error system frames keep both.
        let mut app = AppState::new();
        app.live_reasoning = "reasoning".to_string();
        app.expression_scroll = 3;
        handle_console_event(
            ConsoleEvent::SystemMessage {
                content: "info".to_string(),
                msg_type: "1".to_string(),
            },
            &mut app,
        );
        assert_eq!(app.live_reasoning, "reasoning");
        assert_eq!(app.expression_scroll, 3);
    }

    #[test]
    fn mode_transition_resets_panel_scroll_but_response_done_keeps_it() {
        let mut app = AppState::new();
        app.expression_scroll = 4;
        handle_console_event(
            ConsoleEvent::ModeTransition {
                to_mode: 3,
                message: "Operational — Name: Embra — Session: main — TZ: UTC — Brain: opus-5"
                    .to_string(),
            },
            &mut app,
        );
        assert_eq!(app.expression_scroll, 0);

        // ResponseDone deliberately preserves reasoning AND the scroll
        // position — the operator may be mid-review when the turn ends.
        let mut app = AppState::new();
        app.live_reasoning = "kept".to_string();
        app.expression_scroll = 4;
        handle_console_event(ConsoleEvent::ResponseDone("ok".to_string()), &mut app);
        assert_eq!(app.live_reasoning, "kept");
        assert_eq!(app.expression_scroll, 4);
    }
}

/// The lines of a bracketed paste. xterm.js turns every line break of the
/// clipboard into `\r` before it wraps the paste, and crossterm hands the
/// bytes over as they are (`parse_csi_bracketed_paste` strips nothing), so
/// `\r\n` and a lone `\r` are line breaks beside `\n`.
fn paste_lines(s: &str) -> Vec<String> {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(str::to_string)
        .collect()
}

/// Whether a paste is one line: no line break, or one at its very end,
/// which is the copied line's and not the text's.
fn is_one_line(lines: &[String]) -> bool {
    match lines {
        [_] => true,
        [_, last] => last.is_empty(),
        _ => false,
    }
}

/// What a bracketed paste does to the input. A paste never sends. One
/// whose only line break is its last is one line (`is_one_line`) and is
/// typed into the input at the cursor without the break, where it can be
/// edited and sent with what is around it. One with a line break inside
/// is staged whole, verbatim — no trim, no slash parse — the path the web
/// editor and the Guardian define flow rely on; the input box's text goes
/// with it, before and after the cursor, and the box is emptied, so the
/// next Enter sends the typed text and the paste as one message, with
/// whatever is typed after the paste (the Enter arm appends the box). A
/// further multi-line paste joins the staged text at the cursor. In
/// Guardian capture every paste is staged, since the capture consumes the
/// staged text.
fn apply_paste(app: &mut AppState, s: &str) {
    let lines = paste_lines(s);
    if is_one_line(&lines) && !app.guardian_capture {
        let text = &lines[0];
        let byte_pos = char_to_byte_pos(&app.input_buffer, app.cursor_pos);
        app.input_buffer.insert_str(byte_pos, text);
        app.cursor_pos += text.chars().count();
    } else {
        let byte_pos = char_to_byte_pos(&app.input_buffer, app.cursor_pos);
        let (before, after) = app.input_buffer.split_at(byte_pos);
        let staged = app.pasted_lines.take().map(|l| l.join("\n")).unwrap_or_default();
        let whole = format!("{staged}{before}{}{after}", lines.join("\n"));
        app.pasted_lines = Some(paste_lines(&whole));
        app.input_buffer.clear();
        app.cursor_pos = 0;
    }
    app.scroll_offset = 0;
}

#[cfg(test)]
mod tool_row_tests {
    use super::*;

    #[test]
    fn a_tool_row_takes_its_time_from_the_thinking_frames() {
        let mut app = AppState::new();
        handle_console_event(
            ConsoleEvent::ThinkingState {
                is_thinking: true,
                name: String::new(),
                current_tool: Some("remember".to_string()),
            },
            &mut app,
        );
        // The brain clears the tool before the call's frame arrives.
        handle_console_event(
            ConsoleEvent::ThinkingState { is_thinking: true, name: String::new(), current_tool: None },
            &mut app,
        );
        handle_console_event(
            ConsoleEvent::ToolExecution {
                seq: 17,
                name: "remember".to_string(),
                input_json: "{}".to_string(),
                result: "saved".to_string(),
                is_error: false,
            },
            &mut app,
        );
        let row = app.messages.last().unwrap().tool.as_ref().expect("a tool row");
        assert_eq!(row.seq, 17);
        assert_eq!(row.name, "remember");
        assert!(row.elapsed.is_some());
        assert!(app.last_tool_run.is_none(), "the stash is consumed");

        // Without a stash the row still lands, with no duration.
        handle_console_event(
            ConsoleEvent::ToolExecution {
                seq: 18,
                name: "recall".to_string(),
                input_json: "{}".to_string(),
                result: String::new(),
                is_error: false,
            },
            &mut app,
        );
        let row = app.messages.last().unwrap().tool.as_ref().expect("a tool row");
        assert_eq!(row.seq, 18);
        assert!(row.elapsed.is_none());
    }

    #[test]
    fn a_transcript_reset_clears_the_messages_and_the_scroll() {
        let mut app = AppState::new();
        app.messages.push(DisplayMessage::system_with_tz("old", "UTC"));
        app.scroll_offset = 4;
        handle_console_event(
            ConsoleEvent::SystemMessage { content: "main".to_string(), msg_type: "6".to_string() },
            &mut app,
        );
        assert!(app.messages.is_empty(), "the session name is not a row");
        assert_eq!(app.scroll_offset, 0);
    }

    /// The history's length closes every replay and follows every saved
    /// turn; it is for a page that keeps its timeline across a reconnect.
    /// This console redraws a replay whole and draws nothing of it.
    /// The first boot's setup another console finished: this console's
    /// question of the setup (its selector, its default) ends when the mode
    /// moves on, so an Enter sends no answer of the setup as a message. A
    /// status line in the same mode keeps a question this console was asked.
    #[test]
    fn a_move_into_another_mode_ends_the_question_and_a_status_line_keeps_it() {
        let mut app = AppState::new();
        let ask = |app: &mut AppState| {
            handle_console_event(
                ConsoleEvent::SetupPrompt {
                    field_type: "selector".to_string(),
                    prompt: "Do you accept the licence?".to_string(),
                    options: vec!["I do not accept".to_string(), "I accept".to_string()],
                    default_value: "I do not accept".to_string(),
                },
                app,
            );
        };
        let mode = |app: &mut AppState, to_mode: i32, message: &str| {
            handle_console_event(ConsoleEvent::ModeTransition { to_mode, message: message.to_string() }, app);
        };
        mode(&mut app, 1, "Setup");
        ask(&mut app);
        assert!(app.selector.is_some() && app.setup_default.is_some());
        mode(&mut app, 1, "Setup");
        assert!(app.selector.is_some(), "the same mode keeps it");
        mode(&mut app, 2, "Learning Mode — Name: Atlas — Phase: Identity — TZ: Etc/UTC — Brain: m");
        assert_eq!((app.selector.is_none(), app.setup_default.as_deref()), (true, None), "Learning Mode ends the setup's question");
        ask(&mut app);
        mode(&mut app, 3, "Operational — Name: Atlas — Session: main — TZ: Etc/UTC — Brain: m");
        assert_eq!((app.selector.is_none(), app.setup_default.as_deref()), (true, None), "and so does the operational mode");
        // `/provider --setup`'s question, asked in the operational mode: a
        // status line (another console's move, a turn's) leaves it open.
        ask(&mut app);
        mode(&mut app, 3, "Operational — Name: Atlas — Session: notes — TZ: Etc/UTC — Brain: m");
        assert_eq!((app.selector.is_some(), app.setup_default.as_deref()), (true, Some("I do not accept")));
        // The mask goes with the rest: a key asked for stays masked while
        // another console moves the session, and no longer than the mode.
        let ask_a_key = |app: &mut AppState| {
            handle_console_event(ConsoleEvent::SetupPrompt { field_type: "secret".to_string(), prompt: "Enter your API key:".to_string(), options: vec![], default_value: String::new() }, app);
        };
        app.end_question();
        ask_a_key(&mut app);
        mode(&mut app, 3, "Operational — Name: Atlas — Session: other — TZ: Etc/UTC — Brain: m");
        assert!(app.secret_prompt, "a status line keeps the mask");
        mode(&mut app, 2, "Learning Mode — Name: Atlas — Phase: Identity — TZ: Etc/UTC — Brain: m");
        assert!(!app.secret_prompt, "another mode ends it");
    }

    #[test]
    fn a_history_length_frame_draws_no_row() {
        let mut app = AppState::new();
        app.messages.push(DisplayMessage::system_with_tz("kept", "UTC"));
        handle_console_event(
            ConsoleEvent::SystemMessage { content: "4 main".to_string(), msg_type: "9".to_string() },
            &mut app,
        );
        assert_eq!(app.messages.len(), 1, "no row is added and none is taken away");
        assert_eq!(app.messages[0].content, "kept");
    }

    #[test]
    fn a_replayed_row_becomes_a_styled_entry_marked_history() {
        let mut app = AppState::new();
        for content in ["[user] hello", "[assistant] hi", "Session 'main' attached (2 messages restored)"] {
            handle_console_event(
                ConsoleEvent::SystemMessage { content: content.to_string(), msg_type: "5".to_string() },
                &mut app,
            );
        }
        assert_eq!(app.messages[0].role, "user");
        assert_eq!(app.messages[0].content, "hello");
        assert_eq!(app.messages[0].timestamp, "history");
        assert_eq!(app.messages[1].role, "assistant");
        assert_eq!(app.messages[1].content, "hi");
        assert_eq!(app.messages[2].role, "system");
        assert!(app.messages[2].content.starts_with("Session 'main' attached"));
    }

    #[test]
    fn show_tools_is_a_console_local_command() {
        assert!(commands::is_local_command("/show-tools"));
    }
}

#[cfg(test)]
mod paste_tests {
    use super::*;

    // The pasted_lines consume path: the next Enter sends
    // `pasted.join("\n")` as one UserMessage, no trim, no slash parse.

    #[test]
    fn a_paste_with_carriage_returns_is_split_into_lines() {
        // xterm.js sends the clipboard's line breaks as `\r`; text from
        // Windows carries `\r\n`. All of them are line breaks.
        assert_eq!(paste_lines("a\rb\r\nc\nd"), ["a", "b", "c", "d"]);
    }

    #[test]
    fn a_single_line_paste_is_typed_at_the_cursor() {
        let mut app = AppState::new();
        app.input_buffer = "see  please".to_string();
        app.cursor_pos = 4; // between the two spaces
        apply_paste(&mut app, "https://example.test/é");
        assert_eq!(app.input_buffer, "see https://example.test/é please");
        assert_eq!(app.cursor_pos, 4 + "https://example.test/é".chars().count());
        assert!(app.pasted_lines.is_none());
    }

    /// The one line break a copied line ends with is the copy's, not the
    /// text's: such a paste is one line, typed at the cursor without it. A
    /// break inside the text stages the paste, a final one then included.
    #[test]
    fn a_pastes_final_line_break_is_the_copys_not_the_texts() {
        for copy in ["text\r", "text\n", "text\r\n"] {
            let mut app = AppState::new();
            app.input_buffer = "ab".to_string();
            app.cursor_pos = 1;
            apply_paste(&mut app, copy);
            assert_eq!(app.input_buffer, "atextb", "{copy:?}");
            assert_eq!(app.cursor_pos, 5, "{copy:?}");
            assert!(app.pasted_lines.is_none(), "{copy:?}");
        }
        let mut app = AppState::new();
        apply_paste(&mut app, "\r");
        assert_eq!(app.input_buffer, "", "a bare line break types nothing");
        assert!(app.pasted_lines.is_none());

        let mut app = AppState::new();
        apply_paste(&mut app, "a\rb\r");
        assert_eq!(
            app.pasted_lines,
            Some(vec!["a".to_string(), "b".to_string(), String::new()]),
            "two lines keep their final break, verbatim"
        );
        let mut app = AppState::new();
        apply_paste(&mut app, "a\r\r");
        assert_eq!(app.pasted_lines, Some(vec!["a".to_string(), String::new(), String::new()]));
    }

    /// A multi-line paste is staged with the input box's text around it,
    /// before and after the cursor, and the box is emptied: the next Enter
    /// sends the typed text and the paste as one message, and nothing is
    /// left behind. (The staged paste alone used to be sent, the typed text
    /// coming back into the box after it.)
    #[test]
    fn a_multi_line_paste_is_staged_with_the_typed_text_around_it() {
        let mut app = AppState::new();
        app.input_buffer = "see  please".to_string();
        app.cursor_pos = 4; // between the two spaces
        apply_paste(&mut app, "line 1\rline 2");
        assert_eq!(
            app.pasted_lines,
            Some(vec!["see line 1".to_string(), "line 2 please".to_string()])
        );
        assert_eq!(app.input_buffer, "");
        assert_eq!(app.cursor_pos, 0);
    }

    /// Once a paste is staged the box holds the tail typed after it: a
    /// one-line paste types into the tail, and a further multi-line paste
    /// joins the staged text at the cursor, the tail around it.
    #[test]
    fn a_paste_after_a_staged_one_joins_it() {
        let mut app = AppState::new();
        apply_paste(&mut app, "a\rb");
        apply_paste(&mut app, "x");
        assert_eq!(app.pasted_lines, Some(vec!["a".to_string(), "b".to_string()]), "a one-line paste types into the tail");
        assert_eq!((app.input_buffer.as_str(), app.cursor_pos), ("x", 1));
        app.input_buffer.push_str("yz"); // the cursor stays after the x
        apply_paste(&mut app, "c\rd");
        assert_eq!(
            app.pasted_lines,
            Some(vec!["a".to_string(), "bxc".to_string(), "dyz".to_string()])
        );
        assert_eq!(app.input_buffer, "");
    }

    #[test]
    fn in_guardian_capture_every_paste_is_staged() {
        let mut app = AppState::new();
        app.guardian_capture = true;
        apply_paste(&mut app, "fn run(i: &str) -> String { i.into() }");
        assert!(app.pasted_lines.is_some());
        assert_eq!(app.input_buffer, "");
    }

    #[test]
    fn paste_stages_pasted_lines() {
        let mut app = AppState::new();
        app.pasted_lines = Some(paste_lines("a\nb\n."));
        // The lone "." line is preserved verbatim — the property the
        // /ml dot-terminator path could not guarantee.
        assert_eq!(
            app.pasted_lines,
            Some(vec!["a".to_string(), "b".to_string(), ".".to_string()])
        );
    }

    #[test]
    fn pasted_lines_join_roundtrips_verbatim() {
        // Leading '/', a lone '.' line, and surrounding whitespace all
        // survive the split→join round-trip — the core correctness claim.
        let staged = paste_lines("/status\nline 2\n.\n  trailing  ");
        assert_eq!(staged.join("\n"), "/status\nline 2\n.\n  trailing  ");
    }

    #[test]
    fn empty_paste_stages_single_empty_line() {
        // "".split('\n') yields [""]; join is "". The web-ui empty-guard
        // (trim_end_matches('\n') + is_empty) is what prevents an empty
        // UserMessage being sent — this documents the console side.
        let staged = paste_lines("");
        assert_eq!(staged, vec![String::new()]);
        assert_eq!(staged.join("\n"), "");
    }

    #[test]
    fn guardian_capture_wraps_module_as_define_slash() {
        // Documents the console side: with guardian_capture set, the
        // staged module is delivered to the brain as
        // SlashCommand{"/guardian","define\n<verbatim module>"} — not a
        // UserMessage. The split→join is verbatim (same property the
        // pasted_lines path guarantees), so the module reaches the
        // validator byte-for-byte.
        let module = "// guardian-tool: web_search\nconst GUARDIAN_NAME: &str = \"web_search\";\nfn run(i: &str) -> String { String::new() }";
        let staged = paste_lines(module);
        let args = format!("define\n{}", staged.join("\n"));
        assert_eq!(args, format!("define\n{module}"));
        assert!(args.starts_with("define\n// guardian-tool: web_search"));
    }

    #[test]
    fn guardian_capture_defaults_off() {
        // The serial path stays byte-identical: the flag is false unless
        // /guardian-define explicitly sets it.
        assert!(!AppState::new().guardian_capture);
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    async fn press(app: &mut AppState, code: KeyCode, mods: KeyModifiers) {
        let (tx, _rx) = mpsc::channel::<ConversationRequest>(1);
        handle_key_event(KeyEvent::new(code, mods), app, &tx)
            .await
            .expect("key handling never fails");
    }

    #[tokio::test]
    async fn ctrl_letter_chords_are_ignored() {
        // No quit chord (the console is a supervised child on both
        // transports) and no stray letters: Ctrl+C / Ctrl+D / Ctrl+J
        // leave the input untouched and never set should_quit.
        let mut app = AppState::new();
        for c in ['c', 'd', 'j'] {
            press(&mut app, KeyCode::Char(c), KeyModifiers::CONTROL).await;
        }
        assert_eq!(app.input_buffer, "");
        assert_eq!(app.cursor_pos, 0);
        assert!(!app.should_quit);
    }

    /// A submit through the Enter arm, returning what went to the brain.
    async fn submit(app: &mut AppState) -> Option<ConversationRequest> {
        let (tx, mut rx) = mpsc::channel::<ConversationRequest>(4);
        handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), app, &tx)
            .await
            .expect("key handling never fails");
        rx.try_recv().ok()
    }

    /// A command is no answer. Before a session the brain answers it and the
    /// question stands, so Enter on an empty line still sends the question's
    /// default: `/ca import` at the wizard's name question, then Enter for
    /// the name. In a session a command ends the flow that asked, and an
    /// empty line sends nothing.
    #[tokio::test]
    async fn before_a_session_a_command_keeps_the_questions_default() {
        fn ask(app: &mut AppState) {
            handle_console_event(
                ConsoleEvent::SetupPrompt {
                    field_type: "text".to_string(),
                    prompt: "What should this intelligence be called?".to_string(),
                    options: vec![],
                    default_value: "Embra".to_string(),
                },
                app,
            );
        }
        async fn typed(app: &mut AppState, text: &str) -> Option<ConversationRequest> {
            for c in text.chars() {
                press(app, KeyCode::Char(c), KeyModifiers::NONE).await;
            }
            submit(app).await
        }

        let mut app = AppState::new();
        assert!(!matches!(app.mode, AppMode::Operational { .. }), "the console starts before a session");
        ask(&mut app);
        let sent = typed(&mut app, "/ca import uploads/ca.pem").await.expect("the command went to the brain");
        match sent.request_type {
            Some(conversation_request::RequestType::SlashCommand(c)) => {
                assert_eq!((c.command.as_str(), c.args.as_str()), ("/ca", "import uploads/ca.pem"));
            }
            other => panic!("expected the command, got {other:?}"),
        }
        assert_eq!(app.setup_default.as_deref(), Some("Embra"), "the question's default stands");
        let sent = submit(&mut app).await.expect("an empty line sends the default");
        match sent.request_type {
            Some(conversation_request::RequestType::UserMessage(m)) => assert_eq!(m.content, "Embra"),
            other => panic!("expected the default as the answer, got {other:?}"),
        }
        assert_eq!(app.setup_default, None, "the answer spends it");

        // An answer typed out spends it as before.
        ask(&mut app);
        assert!(typed(&mut app, "Axiom").await.is_some());
        assert_eq!(app.setup_default, None);

        // In a session a command ends the flow that asked.
        let mut app = AppState::new();
        app.mode = AppMode::Operational { session_name: "main".to_string() };
        ask(&mut app);
        assert!(typed(&mut app, "/status").await.is_some());
        assert_eq!(app.setup_default, None, "no stale default in a session");
        assert!(submit(&mut app).await.is_none(), "an empty line sends nothing");
    }

    /// A command that carries a secret is that command by whatever way it
    /// came: a paste that ends in a blank line, a paste behind what was
    /// typed, `/ml`, the page's editor (which pastes). As a message its token
    /// went to the model and into the transcript of every console. Any other
    /// text of several lines stays the message it is, one that begins with a
    /// slash too.
    #[tokio::test]
    async fn a_command_with_a_secret_is_a_command_by_whatever_way_it_came() {
        let sent = |request: Option<ConversationRequest>| match request.and_then(|r| r.request_type) {
            Some(conversation_request::RequestType::SlashCommand(c)) => (c.command, c.args),
            Some(conversation_request::RequestType::UserMessage(m)) => ("message".to_string(), m.content),
            other => panic!("nothing went out: {other:?}"),
        };
        let token = ("/github-token".to_string(), "made-up-value".to_string());
        let mut app = AppState::new();
        app.mode = AppMode::Operational { session_name: "main".to_string() };
        for pasted in ["/github-token made-up-value\n\n", "/github-token\nmade-up-value", "\n/github-token made-up-value\n"] {
            apply_paste(&mut app, pasted);
            assert_eq!(sent(submit(&mut app).await), token, "{pasted:?}");
        }
        for c in "/github-token ".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        apply_paste(&mut app, "made-up-value\n\n");
        assert_eq!(sent(submit(&mut app).await), token);
        for line in ["/ml", "/git-token git.example.org made-up-value"] {
            for c in line.chars() {
                press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
            }
            submit(&mut app).await;
        }
        press(&mut app, KeyCode::Char('.'), KeyModifiers::NONE).await;
        assert_eq!(sent(submit(&mut app).await), ("/git-token".to_string(), "git.example.org made-up-value".to_string()));
        assert!(app.messages.iter().all(|row| !row.content.contains("made-up-value")), "and no row shows it");

        apply_paste(&mut app, "/embra/workspace/log.txt says:\nout of room");
        assert_eq!(sent(submit(&mut app).await), ("message".to_string(), "/embra/workspace/log.txt says:\nout of room".to_string()));
    }

    /// A token can begin with a slash. Under a mask it is the answer, masked
    /// as any other, unless what stands behind the slash has the form of a
    /// command's name. And what was typed or pasted under a mask goes with
    /// the mask: the question can end at another console.
    #[tokio::test]
    async fn a_secret_that_begins_with_a_slash_is_masked_and_sent_and_one_left_in_the_box_goes_with_its_mask() {
        let mut app = AppState::new();
        let ask = |app: &mut AppState, kind: &str| {
            handle_console_event(ConsoleEvent::SetupPrompt { field_type: kind.to_string(), prompt: "A question:".to_string(), options: vec![], default_value: String::new() }, app);
        };
        ask(&mut app, "secret");
        for c in "/Made0Up1".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        assert_eq!(app.input_shown(), "•••••••••");
        match submit(&mut app).await.and_then(|r| r.request_type) {
            Some(conversation_request::RequestType::UserMessage(m)) => assert_eq!((m.content.as_str(), m.secret_answer), ("/Made0Up1", true)),
            other => panic!("expected the answer, got {other:?}"),
        }

        ask(&mut app, "secret");
        app.input_buffer = "made-up-key".to_string();
        app.cursor_pos = 11;
        ask(&mut app, "secret");
        assert_eq!(app.input_buffer, "made-up-key", "asked for once more: it stands");
        handle_console_event(ConsoleEvent::SetupEnded, &mut app);
        assert_eq!((app.input_buffer.as_str(), app.cursor_pos), ("", 0));
        ask(&mut app, "secret");
        apply_paste(&mut app, "made-up\nkey\n");
        ask(&mut app, "text");
        assert!(app.pasted_lines.is_none() && !app.secret_prompt, "another question ends it as well");
        // Without a mask what stands in the box stays there.
        app.input_buffer = "Embra".to_string();
        handle_console_event(ConsoleEvent::SetupEnded, &mut app);
        assert_eq!(app.input_buffer, "Embra");
    }

    /// The brain says that a question is over (`SetupEnded`: a command
    /// ended the flow that asked). Its options, its default and its mask go
    /// together, and what is typed next is an ordinary message. Until then
    /// whatever is typed under a mask is sent as a secret's answer, also
    /// when a command that ended the question went before it.
    #[tokio::test]
    async fn a_question_the_brain_ended_leaves_no_mask_no_options_and_no_default() {
        let ask = |app: &mut AppState, kind: &str, options: Vec<String>, default_value: &str| {
            handle_console_event(ConsoleEvent::SetupPrompt { field_type: kind.to_string(), prompt: "A question:".to_string(), options, default_value: default_value.to_string() }, app);
        };
        let message = |sent: Option<ConversationRequest>| match sent.and_then(|r| r.request_type) {
            Some(conversation_request::RequestType::UserMessage(m)) => (m.content, m.secret_answer),
            other => panic!("expected a message, got {other:?}"),
        };
        let mut app = AppState::new();
        ask(&mut app, "secret", vec![], "");
        for c in "/status".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        submit(&mut app).await.expect("the command went to the brain");
        for c in "made-up".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        assert_eq!(app.input_shown(), "•••••••", "masked until the brain's word");
        assert_eq!(message(submit(&mut app).await), ("made-up".to_string(), true));

        ask(&mut app, "secret", vec![], "");
        handle_console_event(ConsoleEvent::SetupEnded, &mut app);
        for c in "hello".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        assert_eq!(app.input_shown(), "hello");
        assert_eq!(message(submit(&mut app).await), ("hello".to_string(), false));
        assert_eq!(app.messages.last().map(|m| m.content.as_str()), Some("hello"));

        ask(&mut app, "selector", vec!["one".to_string(), "two".to_string()], "one");
        handle_console_event(ConsoleEvent::SetupEnded, &mut app);
        assert_eq!((app.selector.is_none(), app.setup_default.as_deref()), (true, None));
    }

    /// #20: while a `secret` prompt is pending the input box draws one
    /// mask character per character typed, the brain still receives the
    /// value as typed, the transcript's row names its length alone, and a
    /// slash command typed meanwhile is shown as typed and leaves the
    /// prompt armed (the brain keeps its key step through one).
    #[tokio::test]
    async fn a_secret_prompt_masks_the_input_and_its_echoed_row() {
        let mut app = AppState::new();
        handle_console_event(
            ConsoleEvent::SetupPrompt {
                field_type: "secret".to_string(),
                prompt: "Enter your Anthropic API key:".to_string(),
                options: vec![],
                default_value: String::new(),
            },
            &mut app,
        );
        assert!(app.secret_prompt);
        for c in "/help".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        assert_eq!(app.input_shown(), "/help", "a slash command is shown as typed");
        submit(&mut app).await;
        assert!(app.secret_prompt, "a slash command leaves the prompt armed until the brain says that the question is over");

        for c in "sk-ant-é1".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        assert_eq!(app.input_buffer, "sk-ant-é1");
        assert_eq!(app.input_shown(), "•••••••••");
        assert_eq!(app.input_shown().chars().count(), app.input_buffer.chars().count());
        let sent = submit(&mut app).await.expect("the answer went to the brain");
        match sent.request_type {
            Some(conversation_request::RequestType::UserMessage(m)) => assert_eq!((m.content.as_str(), m.secret_answer), ("sk-ant-é1", true), "marked: no turn runs on it"),
            other => panic!("expected the key as a user message, got {other:?}"),
        }
        let row = app.messages.last().expect("an echoed row");
        assert_eq!(row.role, "user");
        assert_eq!(row.content, "[secret: 9 characters]");
        assert!(!app.secret_prompt, "sending the answer disarms the prompt");

        // A plain text prompt afterwards is shown as typed.
        handle_console_event(
            ConsoleEvent::SetupPrompt {
                field_type: "text".to_string(),
                prompt: "What timezone are you in?".to_string(),
                options: vec![],
                default_value: String::new(),
            },
            &mut app,
        );
        app.input_buffer = "Europe/Paris".to_string();
        assert_eq!(app.input_shown(), "Europe/Paris");
    }

    /// #20: a credential typed as the argument of one of the secret
    /// command forms is masked in the input box while typed, keeping the
    /// line's character count; `remove` in its place is a command word.
    #[tokio::test]
    async fn a_secret_slash_argument_is_masked_while_typed() {
        let mut app = AppState::new();
        for (typed, shown) in [
            ("/github-token ghp_x", "/github-token •••••"),
            ("/git-token gitlab.example.com glpat-9", "/git-token gitlab.example.com •••••••"),
            ("/image-provider key AIza", "/image-provider key ••••"),
            ("/guardian secret host X-Key v", "/guardian secret host X-Key •"),
            ("/guardian key brave BSA", "/guardian key brave •••"),
            ("/git-token gitlab.example.com remove", "/git-token gitlab.example.com remove"),
            ("/guardian secret host remove", "/guardian secret host remove"),
            ("/help", "/help"),
            ("hello", "hello"),
        ] {
            app.input_buffer = typed.to_string();
            assert_eq!(app.input_shown(), shown, "{typed}");
            assert_eq!(app.input_shown().chars().count(), typed.chars().count(), "{typed}");
        }
    }

    #[tokio::test]
    async fn plain_chars_still_type() {
        let mut app = AppState::new();
        press(&mut app, KeyCode::Char('h'), KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE).await;
        assert_eq!(app.input_buffer, "hi");
        assert_eq!(app.cursor_pos, 2);
    }

    /// What is typed after a staged paste is sent after it, in the one
    /// message, and the box is empty afterwards.
    #[tokio::test]
    async fn the_text_typed_after_a_staged_paste_is_sent_after_it() {
        let mut app = AppState::new();
        apply_paste(&mut app, "a\rb\r");
        for c in " c".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
        let sent = submit(&mut app).await.expect("one message went to the brain");
        match sent.request_type {
            Some(conversation_request::RequestType::UserMessage(m)) => assert_eq!(m.content, "a\nb\n c"),
            other => panic!("expected a user message, got {other:?}"),
        }
        assert_eq!(app.messages.last().expect("an echoed row").content, "a\nb\n c");
        assert!(app.pasted_lines.is_none());
        assert_eq!((app.input_buffer.as_str(), app.cursor_pos), ("", 0));
    }

    /// Backspace with nothing typed before the cursor drops the staged
    /// paste, the one thing before it; with a tail it edits the tail first.
    #[tokio::test]
    async fn backspace_on_an_empty_tail_drops_the_staged_paste() {
        let mut app = AppState::new();
        apply_paste(&mut app, "a\rb");
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE).await;
        assert!(app.pasted_lines.is_some(), "the tail goes first");
        assert_eq!(app.input_buffer, "");
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE).await;
        assert!(app.pasted_lines.is_none());
        assert!(submit(&mut app).await.is_none(), "nothing is sent");
    }
}
