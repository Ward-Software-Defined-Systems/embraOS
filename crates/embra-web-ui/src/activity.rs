//! The activity strip: the top bar's live picture of what the brain does.
//!
//! Three stations on one link row: the model, embra-brain and the knowledge
//! graph. Text deltas stream as particles from the model to the brain,
//! database traffic as particles between the brain and the graph, a tool
//! call rises from the brain as a chip, and a readout under each station
//! says what the numbers are. Idle, the brain breathes; offline, the strip
//! dims and says so.
//!
//! The data is `/ws/activity` (embra-web `activity_feed.rs`): a `snapshot`
//! first and every ten seconds, a `tick` every 200 ms while something
//! happens, `offline` when the brain is away. Names and numbers only; the
//! wire shape is pinned by embra-web's `activity_json_shape_is_pinned` and
//! the structs below mirror it. Rendering is a `<canvas>` driven by
//! `requestAnimationFrame`; the strip never injects anything into the
//! console.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::f64::consts::TAU;
use std::rc::Rc;

use futures_util::StreamExt;
use gloo_net::websocket::{Message as WsMessage, futures::WebSocket};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde::Deserialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

// ── The wire ─────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum ActivityMsg {
    Snapshot(Snapshot),
    Tick(Tick),
    Offline,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
struct Snapshot {
    provider: String,
    model: String,
    mode: String,
    in_turn: bool,
    session: String,
    totals: Totals,
    collections: Vec<Collection>,
    db_lifetime: Option<DbLifetime>,
    probe: Probe,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
struct Totals {
    model_calls: u64,
    model_errors: u64,
    tool_calls: u64,
    tool_errors: u64,
    retrievals: u64,
    embeddings: u64,
    notifications: u64,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
struct Collection {
    name: String,
    docs: u64,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
struct DbLifetime {
    requests: u64,
    inserts: u64,
    queries: u64,
    deletes: u64,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
struct Probe {
    state: String,
    latency_ms: u64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct Tick {
    text_chars: u32,
    reasoning_chars: u32,
    model_calls: u32,
    tools: Vec<Tool>,
    db: Vec<DbOps>,
    retrievals: Vec<Retrieval>,
    in_turn: bool,
    session: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct Tool {
    name: String,
    origin: String,
    finished: bool,
    elapsed_ms: u32,
    is_error: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct DbOps {
    collection: String,
    verb: String,
    count: u64,
}

#[derive(Debug, Deserialize, Default, Clone, Copy)]
#[serde(default)]
struct Retrieval {
    candidates: u32,
    results: u32,
    top_score: f32,
}

// ── The scene ────────────────────────────────────────────────────────

/// The strip's colours: eight tokens of the page's theme (`assets/app.css`).
/// A canvas takes no colour from a stylesheet, so they are read from the
/// page's root when the strip starts and again whenever the theme changes
/// (`theme::epoch`). The default is ember's, for a token that cannot be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Palette {
    txt: (u8, u8, u8),
    txt_dim: (u8, u8, u8),
    accent: (u8, u8, u8),
    accent_2: (u8, u8, u8),
    accent_red: (u8, u8, u8),
    bad: (u8, u8, u8),
    panel_2: (u8, u8, u8),
    line: (u8, u8, u8),
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            txt: (0xec, 0xe2, 0xd8),
            txt_dim: (0x9c, 0x8b, 0x7c),
            accent: (0xff, 0x7a, 0x1a),
            accent_2: (0xf5, 0xa6, 0x23),
            accent_red: (0xd2, 0x44, 0x2a),
            bad: (0xe5, 0x53, 0x3a),
            panel_2: (0x22, 0x17, 0x10),
            line: (0x33, 0x23, 0x1a),
        }
    }
}

impl Palette {
    /// The palette of the theme now on the page's root.
    fn from_page() -> Self {
        let was = Self::default();
        let read = |name: &str, or: (u8, u8, u8)| hex_rgb(&crate::theme::token(name)).unwrap_or(or);
        Self {
            txt: read("--txt", was.txt),
            txt_dim: read("--txt-dim", was.txt_dim),
            accent: read("--accent", was.accent),
            accent_2: read("--accent-2", was.accent_2),
            accent_red: read("--accent-red", was.accent_red),
            bad: read("--bad", was.bad),
            panel_2: read("--panel-2", was.panel_2),
            line: read("--line", was.line),
        }
    }
}

/// A token's `#rgb` or `#rrggbb` as its three channels. The stylesheet writes
/// every colour token so; anything else is no colour here.
fn hex_rgb(value: &str) -> Option<(u8, u8, u8)> {
    let hex = value.trim().strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |at: usize, len: usize| u8::from_str_radix(&hex[at..at + len], 16).ok();
    match hex.len() {
        3 => Some((channel(0, 1)? * 17, channel(1, 1)? * 17, channel(2, 1)? * 17)),
        6 => Some((channel(0, 2)?, channel(2, 2)?, channel(4, 2)?)),
        _ => None,
    }
}

/// Below this width the readouts go; below `MIN_WIDTH` nothing is drawn.
const READOUT_MIN_WIDTH: f64 = 520.0;
const MIN_WIDTH: f64 = 320.0;
/// The rates under the stations are averages over this window.
const RATE_WINDOW_MS: f64 = 2000.0;
const MAX_PARTICLES: usize = 300;
const MAX_CHIPS: usize = 8;
const CHIP_LIFE_MS: f64 = 1800.0;
const RECALL_SHOWN_MS: f64 = 2000.0;
/// A character count stands in for tokens: about four characters each.
const CHARS_PER_TOKEN: f64 = 4.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    ModelToBrain,
    BrainToGraph,
    GraphToBrain,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Reasoning,
    Query,
    Write,
    Delete,
}

struct Particle {
    lane: Lane,
    kind: Kind,
    /// 0 at the lane's start, 1 at its end; negative while queued behind.
    pos: f64,
    /// Lane lengths per second.
    speed: f64,
}

struct Chip {
    label: String,
    born: f64,
    error: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Station {
    Model,
    Brain,
    Graph,
}

/// One recent tick's share of the rates.
struct RateSample {
    at: f64,
    text_chars: f64,
    db_ops: f64,
}

/// The strip's words, as the page's: its family (`--font-ui`) and the scale
/// of its sizes (`--font-scale`, `/font size`), read with the palette when
/// the page's look changes. The strip draws at its own sizes under that
/// scale, in a space `scale` times narrower, so its layout holds at any size.
struct Lettering {
    family: String,
    scale: f64,
}

impl Default for Lettering {
    fn default() -> Self {
        Self { family: "Inter, system-ui, sans-serif".to_string(), scale: 1.0 }
    }
}

impl Lettering {
    fn from_page() -> Self {
        let family = crate::theme::token("--font-ui");
        let scale = crate::theme::token("--font-scale")
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|s| (1.0..=4.0).contains(s))
            .unwrap_or(1.0);
        Self { family: if family.trim().is_empty() { Self::default().family } else { family.trim().to_string() }, scale }
    }
}

/// A face of the page's font arrives after the strip has drawn with the one
/// that stood in for it (a canvas draws with what is loaded and starts no
/// load). When the browser has loaded fonts (`document.fonts`,
/// `loadingdone`) the page's look is counted as changed, so the strip reads
/// its lettering again and draws once more, the display console's idle
/// strip included.
fn watch_font_loads() {
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let Ok(fonts) = js_sys::Reflect::get(&document, &wasm_bindgen::JsValue::from_str("fonts")) else {
        return;
    };
    let Ok(fonts) = fonts.dyn_into::<web_sys::EventTarget>() else {
        return;
    };
    let counted = Closure::<dyn FnMut()>::new(crate::theme::look_changed);
    let _ = fonts.add_event_listener_with_callback("loadingdone", counted.as_ref().unchecked_ref());
    counted.forget();
}

#[derive(Default)]
struct Viz {
    /// The socket is open.
    connected: bool,
    /// The feed has a brain behind it (false after `offline`).
    online: bool,
    snapshot: Option<Snapshot>,
    in_turn: bool,
    session: String,
    /// The node collections' document count, from the snapshot plus the
    /// writes seen since.
    nodes: u64,
    recent: VecDeque<RateSample>,
    particles: Vec<Particle>,
    chips: Vec<Chip>,
    twinkle: [f64; 5],
    link_model: f64,
    link_graph: f64,
    model_pulse: f64,
    tool_running: Option<(String, f64)>,
    last_tool: Option<(String, u32, bool)>,
    last_retrieval: Option<(Retrieval, f64)>,
    reduced_motion: bool,
    last_frame: f64,
    /// A frame is owed: the feed or the socket changed since the last draw
    /// (the display console draws nothing while idle and unchanged).
    dirty: bool,
    /// The theme's colours and the page's lettering, and the count of
    /// changes of the page's look they were read at.
    palette: Palette,
    lettering: Lettering,
    palette_epoch: Option<u32>,
}

/// The kind of a feed message, for the frame bookkeeping in `apply`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MsgKind {
    Snapshot,
    Tick,
    Offline,
}

impl MsgKind {
    fn of(msg: &ActivityMsg) -> Self {
        match msg {
            ActivityMsg::Snapshot(_) => Self::Snapshot,
            ActivityMsg::Tick(_) => Self::Tick,
            ActivityMsg::Offline => Self::Offline,
        }
    }
}

impl Viz {
    fn apply(&mut self, msg: ActivityMsg, now: f64) {
        let msg_kind = MsgKind::of(&msg);
        if !matches!(msg_kind, MsgKind::Tick) {
            self.dirty = true;
        }
        match msg {
            ActivityMsg::Snapshot(s) => {
                self.online = true;
                self.in_turn = s.in_turn;
                self.session = s.session.clone();
                self.nodes = s
                    .collections
                    .iter()
                    .filter(|c| is_node_collection(&c.name))
                    .map(|c| c.docs)
                    .sum();
                self.snapshot = Some(s);
            }
            ActivityMsg::Tick(t) => {
                // A tick of housekeeping reads alone (the brain's own
                // polls, about one a second while idle) owes the display
                // console no frame; anything the operator would notice does.
                let worth_a_frame = t.in_turn != self.in_turn
                    || !self.online
                    || t.text_chars > 0
                    || t.reasoning_chars > 0
                    || t.model_calls > 0
                    || !t.tools.is_empty()
                    || !t.retrievals.is_empty()
                    || t.db.iter().any(|d| !matches!(d.verb.as_str(), "read" | "query"));
                self.dirty = self.dirty && !matches!(msg_kind, MsgKind::Tick) || worth_a_frame;
                self.online = true;
                self.in_turn = t.in_turn;
                if !t.session.is_empty() {
                    self.session = t.session.clone();
                }
                let db_ops: u64 = t.db.iter().map(|d| d.count).sum();
                self.recent.push_back(RateSample {
                    at: now,
                    text_chars: f64::from(t.text_chars),
                    db_ops: db_ops as f64,
                });
                if t.text_chars > 0 {
                    self.link_model = (f64::from(t.text_chars) / 60.0).clamp(self.link_model, 1.0);
                    self.spawn(Lane::ModelToBrain, Kind::Text, (t.text_chars / 10 + 1).min(8));
                }
                if t.reasoning_chars > 0 {
                    self.link_model = (f64::from(t.reasoning_chars) / 90.0).clamp(self.link_model, 1.0);
                    self.spawn(Lane::ModelToBrain, Kind::Reasoning, (t.reasoning_chars / 20 + 1).min(4));
                }
                if t.model_calls > 0 {
                    self.model_pulse = 1.0;
                }
                for tool in &t.tools {
                    let label = if tool.origin == "cron" {
                        format!("cron: {}", tool.name)
                    } else {
                        tool.name.clone()
                    };
                    if tool.finished {
                        self.tool_running = None;
                        self.last_tool = Some((tool.name.clone(), tool.elapsed_ms, tool.is_error));
                        self.chips.push(Chip {
                            label: format!("{label} {}", secs(tool.elapsed_ms)),
                            born: now,
                            error: tool.is_error,
                        });
                        if self.chips.len() > MAX_CHIPS {
                            self.chips.remove(0);
                        }
                    } else {
                        self.tool_running = Some((label, now));
                    }
                }
                for ops in &t.db {
                    let kind = match ops.verb.as_str() {
                        "write" => Kind::Write,
                        "delete" => Kind::Delete,
                        _ => Kind::Query,
                    };
                    let n = u32::try_from(ops.count).unwrap_or(u32::MAX).min(6);
                    self.spawn(Lane::BrainToGraph, kind, n);
                    if kind == Kind::Query {
                        self.spawn(Lane::GraphToBrain, Kind::Query, 1);
                    }
                    if kind == Kind::Write && is_node_collection(&ops.collection) {
                        self.nodes = self.nodes.saturating_add(ops.count);
                    }
                    let dot = ops.collection.bytes().map(usize::from).sum::<usize>() % self.twinkle.len();
                    self.twinkle[dot] = 1.0;
                }
                if db_ops > 0 {
                    self.link_graph = (db_ops as f64 / 12.0).clamp(self.link_graph, 1.0);
                }
                if let Some(r) = t.retrievals.last() {
                    self.last_retrieval = Some((*r, now));
                }
            }
            ActivityMsg::Offline => {
                self.online = false;
                self.tool_running = None;
            }
        }
    }

    fn spawn(&mut self, lane: Lane, kind: Kind, n: u32) {
        if self.reduced_motion {
            return;
        }
        for i in 0..n {
            let i = f64::from(i);
            self.particles.push(Particle {
                lane,
                kind,
                pos: -i * 0.12,
                speed: 1.1 + 0.08 * (i % 3.0),
            });
        }
        if self.particles.len() > MAX_PARTICLES {
            let excess = self.particles.len() - MAX_PARTICLES;
            self.particles.drain(0..excess);
        }
    }

    /// Something is moving, fading or in a turn: a frame changes the picture.
    /// False on an idle, unchanged strip, which the display console then
    /// leaves alone (every frame there is a software composite of the whole
    /// screen).
    fn animating(&self) -> bool {
        const FLOOR: f64 = 0.01;
        self.dirty
            || self.in_turn
            || self.tool_running.is_some()
            || !self.particles.is_empty()
            || !self.chips.is_empty()
            || self.model_pulse > FLOOR
            || self.link_model > FLOOR
            || self.link_graph > FLOOR
            || self.twinkle.iter().any(|t| *t > FLOOR)
    }

    /// Advance everything that moves or fades by `dt` seconds.
    fn step(&mut self, now: f64, dt: f64) {
        for p in &mut self.particles {
            p.pos += p.speed * dt;
        }
        self.particles.retain(|p| p.pos <= 1.0);
        self.chips.retain(|c| now - c.born < CHIP_LIFE_MS);
        while self.recent.front().is_some_and(|s| now - s.at > RATE_WINDOW_MS) {
            self.recent.pop_front();
        }
        let decay = |v: &mut f64, tau: f64| *v *= (-dt / tau).exp();
        decay(&mut self.model_pulse, 0.5);
        decay(&mut self.link_model, 0.8);
        decay(&mut self.link_graph, 0.8);
        for t in &mut self.twinkle {
            decay(t, 0.4);
        }
    }

    fn tokens_per_second(&self) -> f64 {
        self.recent.iter().map(|s| s.text_chars).sum::<f64>() / CHARS_PER_TOKEN / (RATE_WINDOW_MS / 1000.0)
    }

    fn ops_per_second(&self) -> f64 {
        self.recent.iter().map(|s| s.db_ops).sum::<f64>() / (RATE_WINDOW_MS / 1000.0)
    }

    fn dimmed(&self) -> bool {
        !(self.connected && self.online)
    }
}

/// The collections whose documents are nodes of the knowledge graph.
fn is_node_collection(name: &str) -> bool {
    matches!(name, "memory.entries" | "memory.semantic" | "memory.procedural")
}

fn secs(ms: u32) -> String {
    let s = f64::from(ms) / 1000.0;
    if s >= 10.0 { format!("{s:.0}s") } else { format!("{s:.1}s") }
}

fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// The colour of the readouts' words. A feed that is away dims what the
/// strip draws by opacity. Its words are dimmed by their colour alone, the
/// theme's dim text, which holds the contrast a theme promises of text:
/// drawn at 40% they stood at about 2:1, "activity feed offline" among them.
fn readout_ink(pal: &Palette, dimmed: bool) -> (u8, u8, u8) {
    if dimmed { pal.txt_dim } else { pal.txt }
}

fn rgba((r, g, b): (u8, u8, u8), a: f64) -> String {
    format!("rgba({r},{g},{b},{:.3})", a.clamp(0.0, 1.0))
}

// ── Layout and hit-testing ───────────────────────────────────────────

struct Layout {
    model_x: f64,
    brain_x: f64,
    graph_x: f64,
    link_y: f64,
    readout_y: f64,
}

fn layout(w: f64) -> Layout {
    Layout {
        model_x: 16.0,
        brain_x: w / 2.0,
        graph_x: w - 22.0,
        link_y: 15.0,
        readout_y: 35.0,
    }
}

/// Which station a pointer at `x` (CSS px) is over, on a strip `w` wide.
fn hit_test(x: f64, w: f64) -> Option<Station> {
    let l = layout(w);
    if (x - l.model_x).abs() <= 34.0 {
        Some(Station::Model)
    } else if (x - l.brain_x).abs() <= 60.0 {
        Some(Station::Brain)
    } else if (x - l.graph_x).abs() <= 34.0 {
        Some(Station::Graph)
    } else {
        None
    }
}

fn tooltip_text(station: Station, v: &Viz) -> String {
    // Borrowed, not cloned: the text is built on every pointer move (#40).
    let empty = Snapshot::default();
    let snap = v.snapshot.as_ref().unwrap_or(&empty);
    match station {
        Station::Model => {
            let mut lines = vec![if snap.model.is_empty() {
                "no LLM provider configured".to_string()
            } else {
                format!("{} · {}", snap.provider, snap.model)
            }];
            let mut probe = format!("endpoint {}", if snap.probe.state.is_empty() { "unknown" } else { &snap.probe.state });
            if snap.probe.latency_ms > 0 {
                probe.push_str(&format!(" · {} ms", snap.probe.latency_ms));
            }
            lines.push(probe);
            lines.push(format!("model calls {} · errors {}", snap.totals.model_calls, snap.totals.model_errors));
            lines.join("\n")
        }
        Station::Brain => {
            let mut lines = vec![format!(
                "session {} · {}",
                if v.session.is_empty() { "none" } else { &v.session },
                if snap.mode.is_empty() { "mode unknown" } else { &snap.mode }
            )];
            lines.push(if let Some((tool, _)) = &v.tool_running {
                format!("running {tool}")
            } else if v.in_turn {
                "in a turn".to_string()
            } else {
                "idle".to_string()
            });
            if let Some((name, ms, err)) = &v.last_tool {
                lines.push(format!("last tool {name} {}{}", secs(*ms), if *err { " · error" } else { "" }));
            }
            lines.push(format!("tool calls {} · errors {}", snap.totals.tool_calls, snap.totals.tool_errors));
            lines.push(format!("notifications {}", snap.totals.notifications));
            lines.join("\n")
        }
        Station::Graph => {
            let mut lines: Vec<String> = snap
                .collections
                .iter()
                .map(|c| format!("{} {}", c.name, thousands(c.docs)))
                .collect();
            if lines.is_empty() {
                lines.push("collections not sampled yet".to_string());
            }
            if let Some(db) = &snap.db_lifetime {
                lines.push(format!(
                    "WardSONDB requests {} · inserts {} · queries {} · deletes {}",
                    thousands(db.requests),
                    thousands(db.inserts),
                    thousands(db.queries),
                    thousands(db.deletes)
                ));
            }
            if let Some((r, _)) = &v.last_retrieval {
                lines.push(format!("last recall {} of {} · top {:.2}", r.results, r.candidates, r.top_score));
            }
            lines.push(format!("retrievals {} · embeddings {}", snap.totals.retrievals, snap.totals.embeddings));
            lines.join("\n")
        }
    }
}

// ── Drawing ──────────────────────────────────────────────────────────

fn draw(ctx: &CanvasRenderingContext2d, w: f64, h: f64, v: &Viz, now: f64) {
    ctx.clear_rect(0.0, 0.0, w, h);
    if w < MIN_WIDTH {
        return;
    }
    let pal = v.palette;
    let l = layout(w);
    let dim = if v.dimmed() { 0.4 } else { 1.0 };
    let t = now / 1000.0;

    // Links.
    let link = |x0: f64, x1: f64, glow: f64| {
        ctx.begin_path();
        ctx.move_to(x0, l.link_y);
        ctx.line_to(x1, l.link_y);
        ctx.set_line_width(1.0);
        ctx.set_stroke_style_str(&rgba(pal.txt_dim, (0.10 + 0.5 * glow) * dim));
        ctx.stroke();
    };
    link(l.model_x + 8.0, l.brain_x - 10.0, v.link_model);
    link(l.brain_x + 10.0, l.graph_x - 14.0, v.link_graph);

    // Particles.
    for p in &v.particles {
        if p.pos < 0.0 {
            continue;
        }
        let (x0, x1) = match p.lane {
            Lane::ModelToBrain => (l.model_x + 8.0, l.brain_x - 10.0),
            Lane::BrainToGraph => (l.brain_x + 10.0, l.graph_x - 14.0),
            Lane::GraphToBrain => (l.graph_x - 14.0, l.brain_x + 10.0),
        };
        let x = x0 + (x1 - x0) * p.pos;
        let y = l.link_y + 2.0 * (p.pos * TAU * 1.5).sin();
        let (color, hollow) = match p.kind {
            Kind::Text => (pal.txt, false),
            Kind::Reasoning => (pal.txt_dim, true),
            Kind::Query => (pal.accent_2, false),
            Kind::Write => (pal.accent, false),
            Kind::Delete => (pal.accent_red, false),
        };
        ctx.begin_path();
        let _ = ctx.arc(x, y, 1.8, 0.0, TAU);
        if hollow {
            ctx.set_line_width(1.0);
            ctx.set_stroke_style_str(&rgba(color, 0.8 * dim));
            ctx.stroke();
        } else {
            ctx.set_fill_style_str(&rgba(color, 0.9 * dim));
            ctx.fill();
        }
    }

    // The model station: a dot and a halo that flashes on a model call.
    let dot = |x: f64, r: f64, color: (u8, u8, u8), a: f64| {
        ctx.begin_path();
        let _ = ctx.arc(x, l.link_y, r, 0.0, TAU);
        ctx.set_fill_style_str(&rgba(color, a * dim));
        ctx.fill();
    };
    dot(l.model_x, 9.0, pal.txt, 0.08 + 0.4 * v.model_pulse);
    dot(l.model_x, 4.5, pal.txt, 0.9);

    // The brain: breathes idle, glows in a turn, sweeps while a tool runs.
    let breath = if v.in_turn {
        0.45 + 0.15 * (t * TAU).sin()
    } else {
        0.15 + 0.12 * (0.5 + 0.5 * (t * TAU * 0.15).sin())
    };
    dot(l.brain_x, 13.0, pal.accent, if v.reduced_motion { 0.2 } else { breath });
    dot(l.brain_x, 6.5, pal.accent, 0.95);
    if v.tool_running.is_some() && !v.reduced_motion {
        let start = (t * TAU / 1.2) % TAU;
        ctx.begin_path();
        let _ = ctx.arc(l.brain_x, l.link_y, 10.5, start, start + TAU / 4.0);
        ctx.set_line_width(1.5);
        ctx.set_stroke_style_str(&rgba(pal.accent_2, 0.9 * dim));
        ctx.stroke();
    }

    // The knowledge graph: a constellation whose dots twinkle per request.
    const OFFSETS: [(f64, f64); 5] = [(0.0, 0.0), (-9.0, -6.0), (9.0, -5.0), (-7.0, 7.0), (8.0, 7.0)];
    const EDGES: [(usize, usize); 5] = [(0, 1), (0, 2), (0, 3), (0, 4), (1, 3)];
    ctx.set_line_width(1.0);
    ctx.set_stroke_style_str(&rgba(pal.accent_2, 0.25 * dim));
    for (a, b) in EDGES {
        ctx.begin_path();
        ctx.move_to(l.graph_x + OFFSETS[a].0, l.link_y + OFFSETS[a].1);
        ctx.line_to(l.graph_x + OFFSETS[b].0, l.link_y + OFFSETS[b].1);
        ctx.stroke();
    }
    for (i, (dx, dy)) in OFFSETS.iter().enumerate() {
        ctx.begin_path();
        let r = if i == 0 { 3.0 } else { 2.2 };
        let _ = ctx.arc(l.graph_x + dx, l.link_y + dy, r, 0.0, TAU);
        ctx.set_fill_style_str(&rgba(pal.accent_2, (0.5 + 0.5 * v.twinkle[i]) * dim));
        ctx.fill();
    }

    // Chips rise from the brain and fade. No text of the page is under
    // twelve pixels, and a chip's name is text.
    ctx.set_font(&format!("12px {}", v.lettering.family));
    ctx.set_text_align("center");
    ctx.set_text_baseline("middle");
    for (i, chip) in v.chips.iter().enumerate() {
        let age = ((now - chip.born) / CHIP_LIFE_MS).clamp(0.0, 1.0);
        let rise = if v.reduced_motion { 8.0 } else { 4.0 + 12.0 * age };
        let alpha = if age > 0.6 { (1.0 - age) / 0.4 } else { 1.0 };
        let x = l.brain_x + 56.0 * (i as f64 - (v.chips.len() as f64 - 1.0) / 2.0);
        let y = l.link_y - rise;
        let label = if chip.error { format!("! {}", chip.label) } else { chip.label.clone() };
        let width = 7.6 * label.chars().count() as f64 + 10.0;
        ctx.set_fill_style_str(&rgba(pal.panel_2, 0.9 * alpha * dim));
        ctx.fill_rect(x - width / 2.0, y - 8.0, width, 16.0);
        ctx.set_stroke_style_str(&rgba(if chip.error { pal.bad } else { pal.line }, alpha * dim));
        ctx.stroke_rect(x - width / 2.0, y - 8.0, width, 16.0);
        // The name fades with the chip's age and with nothing else.
        ctx.set_fill_style_str(&rgba(if chip.error { pal.bad } else { pal.txt }, alpha));
        let _ = ctx.fill_text(&label, x, y);
    }

    // Readouts.
    if w < READOUT_MIN_WIDTH {
        return;
    }
    ctx.set_font(&format!("13px {}", v.lettering.family));
    ctx.set_text_baseline("alphabetic");
    let snap = v.snapshot.as_ref();
    let text = rgba(readout_ink(&pal, v.dimmed()), 1.0);

    ctx.set_text_align("left");
    let model = snap.map(|s| s.model.as_str()).unwrap_or("");
    let tps = v.tokens_per_second();
    let model_line = if model.is_empty() {
        "no model".to_string()
    } else if tps >= 0.5 {
        format!("{} · {:.0} tok/s", clip(model, 22), tps)
    } else {
        clip(model, 26)
    };
    ctx.set_fill_style_str(&text);
    let _ = ctx.fill_text(&model_line, l.model_x - 8.0, l.readout_y);

    ctx.set_text_align("center");
    let brain_line = if !v.connected {
        "activity feed connecting…".to_string()
    } else if !v.online {
        "activity feed offline".to_string()
    } else if let Some((tool, since)) = &v.tool_running {
        format!("embra-brain · {} {:.1}s", clip(tool, 20), (now - since) / 1000.0)
    } else if v.in_turn {
        "embra-brain · thinking".to_string()
    } else {
        "embra-brain · idle".to_string()
    };
    ctx.set_fill_style_str(&text);
    let _ = ctx.fill_text(&brain_line, l.brain_x, l.readout_y);

    ctx.set_text_align("right");
    let mut graph_line = format!("{} nodes", thousands(v.nodes));
    let ops = v.ops_per_second();
    if ops >= 0.5 {
        graph_line.push_str(&format!(" · {ops:.0} ops/s"));
    }
    if let Some((r, at)) = &v.last_retrieval
        && now - at < RECALL_SHOWN_MS
    {
        graph_line.push_str(&format!(" · recall {}/{}", r.results, r.candidates));
    }
    ctx.set_fill_style_str(&text);
    let _ = ctx.fill_text(&graph_line, l.graph_x + 22.0, l.readout_y);
}

// ── The component ────────────────────────────────────────────────────

type RafClosure = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

fn now_ms() -> f64 {
    js_sys::Date::now()
}

fn activity_ws_url() -> String {
    let location = web_sys::window().map(|w| w.location());
    let protocol = location.as_ref().and_then(|l| l.protocol().ok()).unwrap_or_default();
    let host = location.as_ref().and_then(|l| l.host().ok()).unwrap_or_default();
    let scheme = if protocol == "https:" { "wss" } else { "ws" };
    format!("{scheme}://{host}/ws/activity")
}

/// The socket task: reconnects for the app's lifetime, 1 s doubling to
/// 10 s between attempts, reset after a connection that delivered.
fn start_ws(state: Rc<RefCell<Viz>>, aria: RwSignal<String>, running: RwSignal<Option<String>>) {
    spawn_local(async move {
        let mut backoff_ms: u32 = 1000;
        loop {
            if let Ok(ws) = WebSocket::open(&activity_ws_url()) {
                {
                    let mut v = state.borrow_mut();
                    v.connected = true;
                    v.dirty = true;
                }
                let (_sink, mut stream) = ws.split();
                let mut delivered = false;
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(WsMessage::Text(text)) => {
                            if let Ok(msg) = serde_json::from_str::<ActivityMsg>(&text) {
                                delivered = true;
                                let mut v = state.borrow_mut();
                                v.apply(msg, now_ms());
                                aria.set(describe(&v));
                                // The Tools tab's running row reads this;
                                // set only on a change, so a quiet tick
                                // re-renders nothing.
                                let next = v.tool_running.as_ref().map(|(name, _)| name.clone());
                                if running.get_untracked() != next {
                                    running.set(next);
                                }
                            }
                        }
                        Ok(WsMessage::Bytes(_)) => {}
                        Err(_) => break,
                    }
                }
                if delivered {
                    backoff_ms = 1000;
                }
            }
            {
                let mut v = state.borrow_mut();
                v.connected = false;
                v.online = false;
                v.tool_running = None;
                v.dirty = true;
            }
            if running.get_untracked().is_some() {
                running.set(None);
            }
            TimeoutFuture::new(backoff_ms).await;
            backoff_ms = (backoff_ms * 2).min(10_000);
        }
    });
}

/// The strip in words, for the canvas's label.
fn describe(v: &Viz) -> String {
    let model = v.snapshot.as_ref().map(|s| s.model.as_str()).unwrap_or("");
    format!(
        "Activity: model {}; embra-brain {}; knowledge graph {} nodes",
        if model.is_empty() { "not configured" } else { model },
        if !v.online {
            "offline"
        } else if v.in_turn {
            "in a turn"
        } else {
            "idle"
        },
        thousands(v.nodes)
    )
}

/// On the display console every frame is a software composite of the whole
/// screen (WPE on llvmpipe, copied to the display by cog): the strip's
/// 60 Hz animation alone kept two cores busy on an idle machine. There the
/// strip redraws a few times a second: faster during a turn, slowly idle.
const KIOSK_FRAME_MS_BUSY: i32 = 100;
const KIOSK_FRAME_MS_IDLE: i32 = 500;

/// The display console: `?kiosk=1` in the page's query (the same flag
/// `pick_mode` reads; the body class is set by the same code path).
fn kiosk_display() -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .is_some_and(|q| q.split(['?', '&']).any(|kv| kv == "kiosk=1"))
}

/// The render loop. The closure holds itself through `RafClosure` and lives
/// for the app's lifetime, like the terminal's callbacks in `term.rs`. A
/// browser's frames follow `requestAnimationFrame`; the display console's
/// come from a timer (`KIOSK_FRAME_MS_*`) and then one animation frame.
fn start_raf(canvas: HtmlCanvasElement, state: Rc<RefCell<Viz>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let kiosk = kiosk_display();
    let Some(ctx) = canvas
        .get_context("2d")
        .ok()
        .flatten()
        .and_then(|o| o.dyn_into::<CanvasRenderingContext2d>().ok())
    else {
        return;
    };
    let holder: RafClosure = Rc::new(RefCell::new(None));
    let kick = holder.clone();
    let again = window.clone();
    *kick.borrow_mut() = Some(Closure::new(move |_: f64| {
        let now = now_ms();
        // The display console skips the frame of an idle, unchanged strip
        // and checks again later; a browser always draws.
        // A theme change is a reason to draw: the colours are read again.
        {
            let epoch = crate::theme::epoch();
            let mut v = state.borrow_mut();
            if v.palette_epoch != Some(epoch) {
                v.palette = Palette::from_page();
                v.lettering = Lettering::from_page();
                v.palette_epoch = Some(epoch);
                v.dirty = true;
            }
        }
        let skip = kiosk && !state.borrow().animating();
        if !skip {
            {
                let mut v = state.borrow_mut();
                let dt = if v.last_frame > 0.0 { ((now - v.last_frame) / 1000.0).min(0.25) } else { 0.0 };
                v.last_frame = now;
                v.step(now, dt);
                v.dirty = false;
            }
            let rect = canvas.get_bounding_client_rect();
            let (w, h) = (rect.width(), rect.height());
            let dpr = again.device_pixel_ratio().max(1.0);
            let (pw, ph) = ((w * dpr).round() as u32, (h * dpr).round() as u32);
            if canvas.width() != pw || canvas.height() != ph {
                canvas.set_width(pw);
                canvas.set_height(ph);
            }
            // The page's scale: the strip draws at its own sizes in a space
            // that many times narrower and lower, which fills the canvas.
            let s = state.borrow().lettering.scale;
            let _ = ctx.set_transform(dpr * s, 0.0, 0.0, dpr * s, 0.0, 0.0);
            draw(&ctx, w / s, h / s, &state.borrow(), now);
        }
        if let Some(cb) = holder.borrow().as_ref() {
            if kiosk {
                let busy = {
                    let v = state.borrow();
                    v.in_turn || v.tool_running.is_some()
                };
                let wait = if busy { KIOSK_FRAME_MS_BUSY } else { KIOSK_FRAME_MS_IDLE };
                let _ = again.set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), wait);
            } else {
                let _ = again.request_animation_frame(cb.as_ref().unchecked_ref());
            }
        }
    }));
    if let Some(cb) = kick.borrow().as_ref() {
        let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
    }
}

fn prefers_reduced_motion() -> bool {
    web_sys::window()
        .and_then(|w| w.match_media("(prefers-reduced-motion: reduce)").ok().flatten())
        .is_some_and(|m| m.matches())
}

/// `running`: the tool the brain is running, from the feed's ticks, for the
/// sidebar's Tools tab. `App` owns the signal: the strip and the sidebar
/// are siblings, and Leptos context flows down, not across.
#[component]
pub fn ActivityStrip(running: RwSignal<Option<String>>) -> impl IntoView {
    let canvas_ref = NodeRef::<leptos::html::Canvas>::new();
    let state: Rc<RefCell<Viz>> = Rc::new(RefCell::new(Viz {
        reduced_motion: prefers_reduced_motion(),
        ..Default::default()
    }));
    let aria = RwSignal::new("Activity: connecting".to_string());
    // The tooltip: the station's text and where it sits.
    let tip = RwSignal::new(None::<(String, String)>);

    let started = Rc::new(std::cell::Cell::new(false));
    {
        let state = state.clone();
        let started = started.clone();
        Effect::new(move |_| {
            if started.get() {
                return;
            }
            let Some(canvas) = canvas_ref.get() else {
                return;
            };
            started.set(true);
            start_ws(state.clone(), aria, running);
            start_raf(canvas, state.clone());
            watch_font_loads();
        });
    }

    let hover_state = state.clone();
    let on_move = move |ev: web_sys::MouseEvent| {
        let Some(canvas) = canvas_ref.get() else {
            return;
        };
        let w = f64::from(canvas.client_width());
        let x = f64::from(ev.offset_x());
        // In the space the strip is drawn in (`Lettering::scale`).
        let s = hover_state.borrow().lettering.scale;
        let next = hit_test(x / s, w / s).map(|station| {
            let text = tooltip_text(station, &hover_state.borrow());
            let style = match station {
                Station::Model => "left:0".to_string(),
                Station::Brain => format!("left:{}px;transform:translateX(-50%)", w / 2.0),
                Station::Graph => "right:0".to_string(),
            };
            (style, text)
        });
        if tip.with_untracked(|t| t.as_ref().map(|(s, _)| s.clone())) != next.as_ref().map(|(s, _)| s.clone()) {
            tip.set(next);
        } else if let Some(next) = next {
            tip.update(|t| {
                if let Some(t) = t {
                    t.1 = next.1;
                }
            });
        }
    };

    view! {
        <div class="activity-wrap" on:mouseleave=move |_| tip.set(None)>
            <canvas node_ref=canvas_ref class="activity" role="img"
                aria-label=move || aria.get()
                on:mousemove=on_move />
            {move || tip.get().map(|(style, text)| view! {
                <div class="activity-tip" style=style>{text}</div>
            })}
        </div>
    }
}

#[cfg(test)]
mod palette_tests {
    use super::*;

    #[test]
    fn a_token_is_read_as_three_channels_and_anything_else_is_no_colour() {
        assert_eq!(hex_rgb("#ece2d8"), Some((0xec, 0xe2, 0xd8)));
        assert_eq!(hex_rgb("  #FFF "), Some((255, 255, 255)));
        assert_eq!(hex_rgb("#0a0"), Some((0, 0xaa, 0)));
        for not_a_colour in ["", "ece2d8", "#ece2d", "#ece2d8ff", "#gggggg", "rgb(1, 2, 3)", "#é"] {
            assert_eq!(hex_rgb(not_a_colour), None, "{not_a_colour:?}");
        }
    }

    /// The default is what the strip draws with before a token can be read,
    /// and is the stylesheet's first block of colour tokens: the default
    /// theme's. A value that moves there and not here would flash the old
    /// colour at every start.
    #[test]
    fn the_default_palette_is_the_stylesheets_first_block_of_tokens() {
        let css = include_str!("../assets/app.css");
        let first = css.find("--txt: ").expect("a block of colour tokens");
        let ember = &css[css[..first].rfind('{').expect("the block's start")..];
        let ember = &ember[..ember.find('}').expect("its end")];
        let token = |name: &str| {
            let at = ember.find(&format!("--{name}: ")).unwrap_or_else(|| panic!("--{name} in ember's block"));
            let value = &ember[at + name.len() + 4..];
            hex_rgb(&value[..value.find(';').expect("a declaration's end")]).unwrap_or_else(|| panic!("--{name} is a hex colour"))
        };
        let p = Palette::default();
        assert_eq!(
            [p.txt, p.txt_dim, p.accent, p.accent_2, p.accent_red, p.bad, p.panel_2, p.line],
            ["txt", "txt-dim", "accent", "accent-2", "accent-red", "bad", "panel-2", "line"].map(token)
        );
    }

    /// A feed that is away dims the drawings and never the words: they take
    /// the theme's dim text colour, whole.
    #[test]
    fn the_readouts_words_are_dimmed_by_their_colour() {
        let p = Palette::default();
        assert_eq!(readout_ink(&p, false), p.txt);
        assert_eq!(readout_ink(&p, true), p.txt_dim);
    }
}
