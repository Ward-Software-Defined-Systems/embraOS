//! The epoch's picture: a constellation, the leader in the middle and
//! the members around it, with what passes between them travelling the
//! lines.
//!
//! The picture is a model with nothing of a canvas in it
//! (`embra_tools_core::swarm_scene`: the nodes, the edges, what moves and
//! where each node sits, with the bounds and the tests). This file is the
//! canvas: it reads the page's colours and letters, paces its frames, and
//! draws the model. It decides nothing the model does not say.
//!
//! How much moves follows where the page is. In a browser a pulse
//! travels its edge and a member at work breathes
//! (`requestAnimationFrame`, and no frame while the picture stands
//! still). The display console draws a few frames a second, as the
//! activity strip does there: an edge is lit in place of a pulse, and an
//! unchanged picture is not drawn again. A reader who asked the system
//! for less motion gets a picture that does not move. Nothing here asks
//! the display for what costs it most: no blur, no gradient, no dashed
//! curve, no fade over the whole canvas.
//!
//! Every word of the picture is drawn by `ink_text`, at twelve pixels or
//! more times the page's scale, in the theme's text colour or its dim
//! one, whole, on the canvas's own ground: a pair the theme's contract
//! already holds. Every colour is a token of the theme read from the
//! page; none is written here. What the picture says is on the page in
//! words too, in the members' cards and the entries, and the canvas
//! carries the same in its label for a reader who does not see it
//! (embra-web's `swarm_contract` reads this file for each of these).

use std::cell::RefCell;
use std::f64::consts::TAU;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use embra_tools_core::swarm::{Doing, KIND_SLOTS, KIND_UNDECLARED, Link, Mark, Phase, look};
use embra_tools_core::swarm_page::{doing_word, link_word, phase_word};
use embra_tools_core::swarm_scene::{
    Edge, Fidelity, LIT_MS, Node, RING_MS, STAGE_MIN_H, STAGE_MIN_W, Scene, Spot, Tone, along, bend, label, node_at, nodes_of, place, progress, stars, words_above,
};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use super::Page;

type Rgb = (u8, u8, u8);

/// The sizes of the picture's words, in the page's own pixels before its
/// scale: none under twelve.
const NAME_PX: f64 = 13.0;
const STATE_PX: f64 = 12.0;
const PLATE_PX: f64 = 13.0;
const COUNT_PX: f64 = 12.0;

/// The most pixels the canvas keeps behind the picture: a large stage on
/// a dense screen is drawn at fewer than the screen's, never at more
/// than this.
const BACKING_PIXELS_MAX: f64 = 1_500_000.0;
/// The display console's frames, as the activity strip's there: a few a
/// second while something moves, and a look twice a second while nothing
/// does.
const DISPLAY_FRAME_MS_MOVING: i32 = 100;
const QUIET_FRAME_MS: i32 = 500;
/// The label for a reader who does not see the picture is said again at
/// most this often.
const LABEL_EVERY_MS: f64 = 5_000.0;

/// The theme's colours the picture is drawn in, read from the page: the
/// tokens the stylesheet gives every theme, and no colour of this file's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ink {
    bg: Rgb,
    panel_2: Rgb,
    line: Rgb,
    control_line: Rgb,
    txt: Rgb,
    txt_dim: Rgb,
    accent: Rgb,
    accent_2: Rgb,
    good: Rgb,
    bad: Rgb,
    /// The five colours a kind can have, in the slots' order.
    kinds: [Rgb; 5],
    undeclared: Rgb,
}

/// A token's `#rgb` or `#rrggbb` as its three channels.
fn channels(value: &str) -> Option<Rgb> {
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

impl Ink {
    /// The colours of the theme now on the page. None while a token does
    /// not read: nothing is drawn in a colour of this file's own, and the
    /// next frame asks again.
    fn from_page() -> Option<Self> {
        let read = |token: &str| channels(&crate::theme::token(token));
        Some(Ink {
            bg: read("--bg")?,
            panel_2: read("--panel-2")?,
            line: read("--line")?,
            control_line: read("--control-line")?,
            txt: read("--txt")?,
            txt_dim: read("--txt-dim")?,
            accent: read("--accent")?,
            accent_2: read("--accent-2")?,
            good: read("--good")?,
            bad: read("--bad")?,
            kinds: [read(KIND_SLOTS[0])?, read(KIND_SLOTS[1])?, read(KIND_SLOTS[2])?, read(KIND_SLOTS[3])?, read(KIND_SLOTS[4])?],
            undeclared: read(KIND_UNDECLARED)?,
        })
    }

    /// A kind's colour and its mark, by its number.
    fn kind(&self, n: Option<u32>) -> (Rgb, Mark) {
        let look = look(n);
        let colour = KIND_SLOTS.iter().position(|token| *token == look.token).map_or(self.undeclared, |slot| self.kinds[slot]);
        (colour, look.mark)
    }

    fn tone(&self, tone: Tone) -> Rgb {
        match tone {
            Tone::Kind(n) => self.kind(n).0,
            Tone::Good => self.good,
            Tone::Bad => self.bad,
        }
    }
}

/// A colour of the theme as the canvas takes one, whole or let through:
/// the one place a colour is written for the canvas.
fn paint((r, g, b): Rgb, alpha: f64) -> String {
    format!("rgba({r},{g},{b},{:.3})", alpha.clamp(0.0, 1.0))
}

/// The page's letters: its family and the scale of its sizes.
#[derive(Clone, Debug, PartialEq)]
struct Letters {
    family: String,
    scale: f64,
}

impl Letters {
    fn from_page() -> Self {
        let family = crate::theme::token("--font-ui");
        let scale = crate::theme::token("--font-scale").trim().parse::<f64>().ok().filter(|scale| (1.0..=4.0).contains(scale)).unwrap_or(1.0);
        Letters { family: if family.trim().is_empty() { "sans-serif".to_string() } else { family.trim().to_string() }, scale }
    }
}

/// What the canvas holds between frames.
struct Stage {
    scene: Scene,
    ink: Option<Ink>,
    letters: Letters,
    /// The page's look when the colours and letters were read.
    look: Option<u32>,
    fidelity: Fidelity,
    /// Something was folded since the last frame.
    dirty: bool,
    hidden: bool,
    /// The far lights, and the stage they were scattered over.
    lights: Vec<(f64, f64, f64)>,
    lights_for: (String, u32, u32),
    said_at: f64,
}

fn now_ms() -> f64 {
    js_sys::Date::now()
}

fn display_console() -> bool {
    web_sys::window().and_then(|w| w.location().search().ok()).is_some_and(|q| q.split(['?', '&']).any(|kv| kv == "kiosk=1"))
}

fn less_motion() -> bool {
    web_sys::window().and_then(|w| w.match_media("(prefers-reduced-motion: reduce)").ok().flatten()).is_some_and(|m| m.matches())
}

fn page_hidden() -> bool {
    web_sys::window().and_then(|w| w.document()).is_some_and(|d| d.hidden())
}

#[derive(Clone, Copy)]
enum Align {
    Centre,
    Left,
}

/// A word of the picture. Every one is drawn here: in the page's family,
/// at a size of the constants above, in a colour of the theme's text,
/// whole.
fn ink_text(ctx: &CanvasRenderingContext2d, letters: &Letters, text: &str, (x, y): (f64, f64), px: f64, colour: Rgb, align: Align) {
    ctx.set_font(&format!("{px}px {}", letters.family));
    ctx.set_text_align(match align {
        Align::Centre => "center",
        Align::Left => "left",
    });
    ctx.set_text_baseline("middle");
    ctx.set_fill_style_str(&paint(colour, 1.0));
    let _ = ctx.fill_text(text, x, y);
}

/// A kind's mark, centred on a point: its shape says the kind beside its
/// colour.
fn mark(ctx: &CanvasRenderingContext2d, shape: Mark, x: f64, y: f64, size: f64, colour: Rgb) {
    let solid = paint(colour, 1.0);
    ctx.set_fill_style_str(&solid);
    ctx.set_stroke_style_str(&solid);
    ctx.set_line_width(1.6);
    ctx.begin_path();
    match shape {
        Mark::Dot => {
            let _ = ctx.arc(x, y, size, 0.0, TAU);
            ctx.fill();
        }
        Mark::Ring => {
            let _ = ctx.arc(x, y, size, 0.0, TAU);
            ctx.stroke();
        }
        Mark::Diamond => {
            ctx.move_to(x, y - size * 1.2);
            ctx.line_to(x + size * 1.2, y);
            ctx.line_to(x, y + size * 1.2);
            ctx.line_to(x - size * 1.2, y);
            ctx.close_path();
            ctx.fill();
        }
        Mark::Square => {
            ctx.fill_rect(x - size, y - size, size * 2.0, size * 2.0);
        }
        Mark::Triangle => {
            ctx.move_to(x, y - size * 1.2);
            ctx.line_to(x + size * 1.1, y + size);
            ctx.line_to(x - size * 1.1, y + size);
            ctx.close_path();
            ctx.fill();
        }
        Mark::Bar => {
            ctx.fill_rect(x - size * 1.4, y - size * 0.5, size * 2.8, size);
        }
        Mark::Hollow => {
            ctx.stroke_rect(x - size, y - size, size * 2.0, size * 2.0);
        }
    }
}

fn spot_of(spots: &[Spot], n: u32) -> Option<Spot> {
    spots.iter().copied().find(|spot| spot.n == n)
}

fn edge_line(ctx: &CanvasRenderingContext2d, a: Spot, c: (f64, f64), b: Spot) {
    ctx.begin_path();
    ctx.move_to(a.x, a.y);
    ctx.quadratic_curve_to(c.0, c.1, b.x, b.y);
    ctx.stroke();
}

fn draw_edge(ctx: &CanvasRenderingContext2d, stage: &Stage, ink: &Ink, edge: &Edge, spots: &[Spot], (w, h): (f64, f64), now: f64) {
    let (Some(a), Some(b)) = (spot_of(spots, edge.a), spot_of(spots, edge.b)) else { return };
    let c = bend(a, b, w, h);
    // The line itself: that two members are joined. A shape that says
    // something, so it is drawn whole in the colour of a field's edge.
    ctx.set_line_width(1.0);
    ctx.set_stroke_style_str(&paint(ink.control_line, 1.0));
    edge_line(ctx, a, c, b);
    let (colour, shape) = ink.kind(edge.kind);
    let lit = edge.lit_until > now;
    if lit {
        // The display console's sign of an entry: the line in the kind's colour for a moment.
        ctx.set_line_width(3.0);
        ctx.set_stroke_style_str(&paint(colour, 1.0));
        edge_line(ctx, a, c, b);
    } else if edge.heat > 0.0 && stage.fidelity != Fidelity::Still {
        // What it lately carried, cooling: the same line again, wider and in the kind's colour.
        ctx.set_line_width(1.0 + 2.5 * edge.heat);
        ctx.set_stroke_style_str(&paint(colour, 0.2 + 0.6 * edge.heat));
        edge_line(ctx, a, c, b);
    }
    if stage.fidelity == Fidelity::Still && edge.count > 0 {
        // Where nothing moves: the last kind's mark on the line, and how many crossed it.
        let (mx, my) = along((a.x, a.y), c, (b.x, b.y), 0.5);
        ctx.set_fill_style_str(&paint(ink.bg, 1.0));
        ctx.fill_rect(mx - 22.0, my - 10.0, 44.0, 20.0);
        mark(ctx, shape, mx - 12.0, my, 4.0, colour);
        ink_text(ctx, &stage.letters, &edge.count.to_string(), (mx - 2.0, my), COUNT_PX, ink.txt_dim, Align::Left);
    }
}

fn draw_node(ctx: &CanvasRenderingContext2d, stage: &Stage, ink: &Ink, node: &Node, spot: Spot, h: f64, now: f64) {
    let lost = node.link == Link::Lost || node.forked;
    let working = stage.scene.phase == Phase::Running && !lost;
    // A member at work: a halo for a turn, an arc for a tool. They breathe and sweep in a browser, and stand elsewhere.
    if working && node.doing == Doing::Turn {
        let breath = if stage.fidelity == Fidelity::Full { 0.55 + 0.45 * (now / 700.0).sin() } else { 1.0 };
        ctx.set_line_width(2.0);
        ctx.set_stroke_style_str(&paint(ink.accent, 0.35 + 0.5 * breath));
        ctx.begin_path();
        let _ = ctx.arc(spot.x, spot.y, spot.r + 7.0, 0.0, TAU);
        ctx.stroke();
    }
    if working && node.doing == Doing::Tool {
        let start = if stage.fidelity == Fidelity::Full { (now / 420.0) % TAU } else { -TAU / 4.0 };
        ctx.set_line_width(2.5);
        ctx.set_stroke_style_str(&paint(ink.accent_2, 1.0));
        ctx.begin_path();
        let _ = ctx.arc(spot.x, spot.y, spot.r + 7.0, start, start + TAU * 0.62);
        ctx.stroke();
    }
    // The node: this instance in the accent, the leader with a second ring, a member that is not heard in the bad colour with a cross.
    ctx.begin_path();
    let _ = ctx.arc(spot.x, spot.y, spot.r, 0.0, TAU);
    ctx.set_fill_style_str(&paint(ink.panel_2, 1.0));
    ctx.fill();
    let edge = if lost {
        ink.bad
    } else if node.own {
        ink.accent
    } else if node.leads {
        ink.accent_2
    } else {
        ink.control_line
    };
    ctx.set_line_width(if node.own || node.leads { 2.5 } else { 1.5 });
    ctx.set_stroke_style_str(&paint(edge, 1.0));
    ctx.stroke();
    if node.leads {
        ctx.set_line_width(1.0);
        ctx.begin_path();
        let _ = ctx.arc(spot.x, spot.y, spot.r - 5.0, 0.0, TAU);
        ctx.stroke();
    }
    if lost {
        let d = spot.r * 0.45;
        ctx.set_line_width(2.0);
        ctx.begin_path();
        ctx.move_to(spot.x - d, spot.y - d);
        ctx.line_to(spot.x + d, spot.y + d);
        ctx.move_to(spot.x + d, spot.y - d);
        ctx.line_to(spot.x - d, spot.y + d);
        ctx.stroke();
    } else if node.paused {
        // Its operator holds its swarm turns: the two bars of a pause.
        ctx.set_fill_style_str(&paint(ink.txt_dim, 1.0));
        ctx.fill_rect(spot.x - 4.5, spot.y - 5.0, 3.0, 10.0);
        ctx.fill_rect(spot.x + 1.5, spot.y - 5.0, 3.0, 10.0);
    }
    // Its name and its state, in words: over a node of the upper half,
    // whose edges leave it downwards, and under every other.
    // Clear of a ring that stands around the node on the display console.
    let (name_y, state_y) = if words_above(spot, h) { (spot.y - spot.r - 30.0, spot.y - spot.r - 15.0) } else { (spot.y + spot.r + 16.0, spot.y + spot.r + 31.0) };
    let name = if node.own { format!("{} (here)", label(&node.name, 13)) } else { label(&node.name, 18) };
    ink_text(ctx, &stage.letters, &name, (spot.x, name_y), NAME_PX, ink.txt, Align::Centre);
    let state = if node.link == Link::Lost {
        link_word(node.link).to_string()
    } else if node.forked {
        "log in two histories".to_string()
    } else if node.paused {
        "swarm turns held".to_string()
    } else if node.leads {
        format!("leader, {}", doing_word(node.doing))
    } else {
        doing_word(node.doing).to_string()
    };
    ink_text(ctx, &stage.letters, &label(&state, 24), (spot.x, state_y), STATE_PX, ink.txt_dim, Align::Centre);
}

/// One frame: the ground, the far lights, the edges, what travels them,
/// the nodes and what was marked at them, and a plate that says where a
/// resting epoch stands.
fn draw(ctx: &CanvasRenderingContext2d, w: f64, h: f64, stage: &Stage, now: f64) {
    let Some(ink) = stage.ink.as_ref() else { return };
    ctx.set_fill_style_str(&paint(ink.bg, 1.0));
    ctx.fill_rect(0.0, 0.0, w, h);
    if w < STAGE_MIN_W || h < STAGE_MIN_H {
        // No room for the picture: the page's words say what it would.
        return;
    }
    for (x, y, size) in &stage.lights {
        ctx.set_fill_style_str(&paint(ink.line, 1.0));
        ctx.begin_path();
        let _ = ctx.arc(*x, *y, 0.6 + size * 1.1, 0.0, TAU);
        ctx.fill();
    }
    let scene = &stage.scene;
    let spots = place(&scene.nodes, w, h);
    ctx.set_line_cap("round");
    for edge in &scene.edges {
        draw_edge(ctx, stage, ink, edge, &spots, (w, h), now);
    }
    for pulse in &scene.pulses {
        let (Some(a), Some(b)) = (spot_of(&spots, pulse.from), spot_of(&spots, pulse.to)) else { continue };
        let c = bend(a, b, w, h);
        let (x, y) = along((a.x, a.y), c, (b.x, b.y), progress(pulse, now));
        let (colour, shape) = ink.kind(pulse.kind);
        ctx.set_fill_style_str(&paint(colour, 0.22));
        ctx.begin_path();
        let _ = ctx.arc(x, y, 9.0, 0.0, TAU);
        ctx.fill();
        mark(ctx, shape, x, y, 4.5, colour);
    }
    for ring in &scene.rings {
        let Some(spot) = spot_of(&spots, ring.at) else { continue };
        let age = ((now - ring.start) / RING_MS).clamp(0.0, 1.0);
        let (radius, alpha) = if stage.fidelity == Fidelity::Full { (spot.r + 5.0 + 16.0 * age, 1.0 - age) } else { (spot.r + 9.0, 1.0) };
        ctx.set_line_width(2.0);
        ctx.set_stroke_style_str(&paint(ink.tone(ring.tone), alpha));
        ctx.begin_path();
        let _ = ctx.arc(spot.x, spot.y, radius, 0.0, TAU);
        ctx.stroke();
    }
    for node in &scene.nodes {
        if let Some(spot) = spot_of(&spots, node.n) {
            draw_node(ctx, stage, ink, node, spot, h, now);
        }
    }
    if matches!(scene.phase, Phase::Paused | Phase::Suspended | Phase::Ended) {
        // A resting epoch says so on a plate of the theme's own ground, at the top of the picture.
        let word = phase_word(scene.phase);
        let width = 22.0 + word.chars().count() as f64 * 7.4;
        let (x, y) = (10.0, 8.0);
        ctx.set_fill_style_str(&paint(ink.bg, 1.0));
        ctx.fill_rect(x, y, width, 24.0);
        ctx.set_line_width(1.0);
        ctx.set_stroke_style_str(&paint(ink.control_line, 1.0));
        ctx.stroke_rect(x, y, width, 24.0);
        ink_text(ctx, &stage.letters, word, (x + width / 2.0, y + 12.0), PLATE_PX, ink.txt, Align::Centre);
    }
}

/// How long a display console's frame waits for the next: soon while an
/// edge is lit, later while one only cools.
fn display_wait(scene: &Scene, now: f64) -> i32 {
    let lit = scene.edges.iter().any(|edge| edge.lit_until > now && edge.lit_until - now <= LIT_MS);
    if lit || !scene.rings.is_empty() { DISPLAY_FRAME_MS_MOVING } else { QUIET_FRAME_MS }
}

type Frame = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

/// The frame loop, until the view that holds the canvas is gone.
fn start(canvas: HtmlCanvasElement, stage: Rc<RefCell<Stage>>, page: Page, said: RwSignal<String>, gone: Arc<AtomicBool>) {
    let Some(window) = web_sys::window() else { return };
    let Some(ctx) = canvas.get_context("2d").ok().flatten().and_then(|o| o.dyn_into::<CanvasRenderingContext2d>().ok()) else { return };
    let holder: Frame = Rc::new(RefCell::new(None));
    let kick = holder.clone();
    let again = window.clone();
    *kick.borrow_mut() = Some(Closure::new(move |_: f64| {
        if gone.load(Ordering::SeqCst) {
            // The view is gone. The closure cannot drop itself while it
            // runs: a last timer does, once this call has returned.
            let last = holder.clone();
            let drop_it = Closure::once_into_js(move || {
                last.borrow_mut().take();
            });
            let _ = again.set_timeout_with_callback(drop_it.unchecked_ref());
            return;
        }
        let now = now_ms();
        let fidelity = stage.borrow().fidelity;
        {
            let mut st = stage.borrow_mut();
            // The page's look changed: its colours and letters are read again.
            let look = crate::theme::epoch();
            if st.look != Some(look) || st.ink.is_none() {
                st.ink = Ink::from_page();
                st.letters = Letters::from_page();
                st.look = Some(look);
                st.dirty = true;
            }
            // A page that was hidden draws the present when it is shown again.
            let hidden = page_hidden();
            if st.hidden && !hidden {
                st.scene.settle();
                st.dirty = true;
            }
            st.hidden = hidden;
            // The entries that arrived since the last frame. While the
            // page is hidden they are folded into the state and not played.
            let arrived = page.arrivals.try_update_value(std::mem::take).unwrap_or_default();
            if !hidden {
                for row in &arrived {
                    st.scene.message(row, now, fidelity);
                }
                if !arrived.is_empty() {
                    st.dirty = true;
                }
            }
            st.scene.step(now);
        }
        let moving = stage.borrow().scene.animating(now, fidelity);
        let wanted = !stage.borrow().hidden && (moving || stage.borrow().dirty);
        if wanted {
            let rect = canvas.get_bounding_client_rect();
            let (w, h) = (rect.width(), rect.height());
            if w >= 1.0 && h >= 1.0 {
                // The screen's pixels, up to the most the canvas keeps.
                let dpr = again.device_pixel_ratio().max(1.0);
                let ratio = dpr.min((BACKING_PIXELS_MAX / (w * h)).sqrt()).max(0.5);
                let (pw, ph) = ((w * ratio).round() as u32, (h * ratio).round() as u32);
                if canvas.width() != pw || canvas.height() != ph {
                    canvas.set_width(pw);
                    canvas.set_height(ph);
                }
                // The page's scale: the picture is drawn at its own sizes
                // in a space that many times narrower and lower.
                let s = stage.borrow().letters.scale;
                let _ = ctx.set_transform(ratio * s, 0.0, 0.0, ratio * s, 0.0, 0.0);
                {
                    let mut st = stage.borrow_mut();
                    let key = (st.scene.epoch.clone(), (w / s) as u32, (h / s) as u32);
                    if st.lights_for != key {
                        st.lights = stars(&key.0, 70, w / s, h / s);
                        st.lights_for = key;
                    }
                    st.dirty = false;
                }
                draw(&ctx, w / s, h / s, &stage.borrow(), now);
            }
        }
        // The picture in words, for a reader who does not see it: said when it changed, and not at every frame.
        {
            let mut st = stage.borrow_mut();
            if now - st.said_at >= LABEL_EVERY_MS {
                let words = st.scene.describe();
                if said.try_get_untracked().is_some_and(|was| was != words) {
                    said.set(words);
                }
                st.said_at = now;
            }
        }
        if let Some(cb) = holder.borrow().as_ref() {
            let cb = cb.as_ref().unchecked_ref();
            let _ = match fidelity {
                // A browser: the next frame of the screen.
                Fidelity::Full => again.request_animation_frame(cb).map(|_| ()),
                // The display console: a few frames a second while something moves.
                Fidelity::Stepped => {
                    let wait = if moving { display_wait(&stage.borrow().scene, now) } else { QUIET_FRAME_MS };
                    again.set_timeout_with_callback_and_timeout_and_arguments_0(cb, wait).map(|_| ())
                }
                // Less motion: a look twice a second, and a frame only for a change.
                Fidelity::Still => again.set_timeout_with_callback_and_timeout_and_arguments_0(cb, QUIET_FRAME_MS).map(|_| ()),
            };
        }
    }));
    if let Some(cb) = kick.borrow().as_ref() {
        let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
    }
}

/// The epoch's picture.
#[component]
pub fn Stage() -> impl IntoView {
    let page = expect_context::<Page>();
    let canvas_ref = NodeRef::<leptos::html::Canvas>::new();
    let fidelity = if less_motion() {
        Fidelity::Still
    } else if display_console() {
        Fidelity::Stepped
    } else {
        Fidelity::Full
    };
    let stage = Rc::new(RefCell::new(Stage {
        scene: Scene::default(),
        ink: None,
        letters: Letters { family: "sans-serif".to_string(), scale: 1.0 },
        look: None,
        fidelity,
        dirty: true,
        hidden: false,
        lights: Vec::new(),
        lights_for: (String::new(), 0, 0),
        said_at: 0.0,
    }));
    let said = RwSignal::new("The epoch's picture".to_string());
    // What arrived before the picture was there is of the past: it is not played.
    page.arrivals.update_value(Vec::clear);

    // The state, whenever the feed moves it.
    {
        let stage = stage.clone();
        Effect::new(move |_| {
            page.feed.with(|feed| {
                if let Some(feed) = feed {
                    let mut st = stage.borrow_mut();
                    st.scene.sync(&feed.state, now_ms());
                    st.dirty = true;
                }
            });
        });
    }
    // The frames, once the canvas is on the page and until this view is gone.
    let gone = Arc::new(AtomicBool::new(false));
    {
        let (stage, gone) = (stage.clone(), gone.clone());
        let started = std::cell::Cell::new(false);
        Effect::new(move |_| {
            let Some(canvas) = canvas_ref.get() else { return };
            if !started.replace(true) {
                start(canvas, stage.clone(), page, said, gone.clone());
            }
        });
    }
    on_cleanup(move || gone.store(true, Ordering::SeqCst));

    // A node that is clicked: its member's card takes the focus. The card
    // is the node's twin, which a keyboard reaches by itself; the click
    // goes nowhere. The point is read in the picture's own space, as the
    // frames draw it (the page's scale), against the members the feed has.
    let on_click = move |event: leptos::ev::MouseEvent| {
        let Some(canvas) = canvas_ref.get_untracked() else { return };
        let rect = canvas.get_bounding_client_rect();
        let s = Letters::from_page().scale;
        let (w, h) = (rect.width() / s, rect.height() / s);
        let (x, y) = ((f64::from(event.client_x()) - rect.left()) / s, (f64::from(event.client_y()) - rect.top()) / s);
        let hit = page.feed.with_untracked(|feed| feed.as_ref().and_then(|feed| node_at(&nodes_of(&feed.state), w, h, x, y)));
        if let Some(n) = hit {
            focus_card(n);
        }
    };

    view! {
        <div class="sw-stage" on:click=on_click>
            <canvas node_ref=canvas_ref class="sw-canvas" role="img" aria-label=move || said.get()></canvas>
        </div>
    }
}

/// Moves the focus to the card of member `n`, as the page has it.
fn focus_card(n: u32) {
    let Some(card) = web_sys::window().and_then(|window| window.document()).and_then(|document| document.get_element_by_id(&super::card_id(n))) else { return };
    if let Ok(card) = card.dyn_into::<web_sys::HtmlElement>() {
        let _ = card.focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_read_as_three_channels_and_anything_else_is_no_colour() {
        assert_eq!(channels("#ece2d8"), Some((0xec, 0xe2, 0xd8)));
        assert_eq!(channels("  #FFF "), Some((255, 255, 255)));
        for not_a_colour in ["", "ece2d8", "#ece2d", "#ece2d8ff", "#gggggg", "rgb(1, 2, 3)"] {
            assert_eq!(channels(not_a_colour), None, "{not_a_colour:?}");
        }
        assert_eq!(paint((1, 2, 3), 2.0), "rgba(1,2,3,1.000)");
        assert_eq!(paint((1, 2, 3), 0.25), "rgba(1,2,3,0.250)");
    }

    /// A kind's colour on the canvas is its slot's, by the same reckoning
    /// as its chip's on the page, and a kind no frame declares has the dim
    /// colour and the hollow mark.
    #[test]
    fn a_kinds_colour_on_the_canvas_is_its_slots() {
        let grey = |v: u8| (v, v, v);
        let ink = Ink {
            bg: grey(0),
            panel_2: grey(1),
            line: grey(2),
            control_line: grey(3),
            txt: grey(4),
            txt_dim: grey(5),
            accent: grey(6),
            accent_2: grey(7),
            good: grey(8),
            bad: grey(9),
            kinds: [grey(20), grey(21), grey(22), grey(23), grey(24)],
            undeclared: grey(30),
        };
        assert_eq!(ink.kind(Some(0)), (grey(20), Mark::Dot));
        assert_eq!(ink.kind(Some(8)), (grey(23), Mark::Ring));
        assert_eq!(ink.kind(Some(29)), (grey(24), Mark::Bar));
        assert_eq!(ink.kind(None), (grey(30), Mark::Hollow));
        assert_eq!((ink.tone(Tone::Good), ink.tone(Tone::Bad), ink.tone(Tone::Kind(Some(1)))), (grey(8), grey(9), grey(21)));
    }

    /// The display console draws soon while an edge is lit or a ring
    /// stands, and looks twice a second otherwise.
    #[test]
    fn the_display_draws_soon_only_while_something_is_marked() {
        let mut scene = Scene::default();
        assert_eq!(display_wait(&scene, 1_000.0), QUIET_FRAME_MS);
        scene.edges.push(Edge { a: 0, b: 1, heat: 0.9, kind: None, lit_until: 0.0, count: 1 });
        assert_eq!(display_wait(&scene, 1_000.0), QUIET_FRAME_MS, "an edge that only cools is looked at twice a second");
        scene.edges[0].lit_until = 1_400.0;
        assert_eq!(display_wait(&scene, 1_000.0), DISPLAY_FRAME_MS_MOVING);
        assert_eq!(display_wait(&scene, 1_500.0), QUIET_FRAME_MS);
    }
}
