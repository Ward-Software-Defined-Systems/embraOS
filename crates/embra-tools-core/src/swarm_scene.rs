//! The swarm page's picture, as a model (embraOS-Epoch-Swarm,
//! experimental): the constellation of an epoch's members, with nothing
//! of a canvas in it.
//!
//! A scene is what the picture shows at one moment: a node for each
//! member, an edge where two of them exchange entries, a pulse for an
//! entry on its way, a ring where something happened. It is made of the
//! folded feed ([`Scene::sync`]) and of each new entry
//! ([`Scene::message`]), and it moves with the clock it is handed
//! ([`Scene::step`]): it reads none itself. Where each node sits is
//! [`place`]. The page draws what is here and decides nothing: the
//! bounds, the pacing's question ([`Scene::animating`]) and the words for
//! a reader who sees no picture ([`Scene::describe`]) are in this file,
//! where the tree's tests are run.
//!
//! Everything the picture says is said on the page in words as well: the
//! members' cards, the entries, the tasks. The picture is the look of it.

use crate::swarm::{Doing, Link, Phase, Role, Snapshot, WireRow};
use crate::swarm_page::{doing_word, link_word, phase_word};

/// The pulses a scene holds at most, and on one edge. An entry past
/// either warms its edge and travels as nothing: a busy swarm is drawn
/// busy, and the picture's cost does not grow with it.
pub const PULSES_MAX: usize = 96;
pub const PULSES_PER_EDGE: usize = 6;
/// The rings a scene holds at most.
pub const RINGS_MAX: usize = 48;
/// How long a pulse travels its edge, in milliseconds.
pub const PULSE_MS: f64 = 1_400.0;
/// How long an edge stays lit for an entry where pulses do not travel.
pub const LIT_MS: f64 = 600.0;
/// How long a ring is drawn.
pub const RING_MS: f64 = 900.0;
/// An edge's warmth halves in this time.
pub const HEAT_HALF_LIFE_MS: f64 = 8_000.0;
/// Under this an edge is as cool as it gets.
const HEAT_FLOOR: f64 = 0.02;

/// How much of the picture moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fidelity {
    /// A browser: pulses travel, rings spread, a node in a turn breathes.
    Full,
    /// The display console, which draws a few frames a second: an edge
    /// is lit for a moment in place of a pulse, and nothing breathes.
    Stepped,
    /// A reader who asked for less motion: nothing moves. An edge shows
    /// its last kind and how many entries crossed it.
    Still,
}

/// A member of the epoch in the picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// Its number in the charter.
    pub n: u32,
    pub name: String,
    pub leads: bool,
    /// The instance whose page this is.
    pub own: bool,
    pub link: Link,
    pub doing: Doing,
    pub paused: bool,
    pub forked: bool,
}

/// Two members that exchange entries, or the leader and a member.
#[derive(Clone, Debug, PartialEq)]
pub struct Edge {
    /// The lower number first.
    pub a: u32,
    pub b: u32,
    /// From 0 to 1: how lately and how much it carried.
    pub heat: f64,
    /// The number of the last entry's kind, for its colour and mark.
    pub kind: Option<u32>,
    /// Until when the edge is lit (`Fidelity::Stepped`).
    pub lit_until: f64,
    /// The entries that crossed it since the picture was made.
    pub count: u32,
}

/// An entry on its way along an edge.
#[derive(Clone, Debug, PartialEq)]
pub struct Pulse {
    pub from: u32,
    pub to: u32,
    pub kind: Option<u32>,
    pub start: f64,
}

/// What a ring says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// An entry of this kind arrived.
    Kind(Option<u32>),
    /// A member is heard again.
    Good,
    /// An entry that is not in effect, or a member that is lost.
    Bad,
}

/// A moment's emphasis at a node.
#[derive(Clone, Debug, PartialEq)]
pub struct Ring {
    pub at: u32,
    pub tone: Tone,
    pub start: f64,
}

/// The picture at one moment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub pulses: Vec<Pulse>,
    pub rings: Vec<Ring>,
    pub phase: Phase,
    /// The epoch's name.
    pub epoch: String,
    last_step: f64,
}

fn pair(a: u32, b: u32) -> (u32, u32) {
    if a <= b { (a, b) } else { (b, a) }
}

impl Scene {
    fn node(&self, n: u32) -> Option<&Node> {
        self.nodes.iter().find(|node| node.n == n)
    }

    fn edge_mut(&mut self, a: u32, b: u32) -> Option<&mut Edge> {
        let (a, b) = pair(a, b);
        if a == b || self.node(a).is_none() || self.node(b).is_none() {
            return None;
        }
        if !self.edges.iter().any(|edge| (edge.a, edge.b) == (a, b)) {
            self.edges.push(Edge { a, b, heat: 0.0, kind: None, lit_until: 0.0, count: 0 });
        }
        self.edges.iter_mut().find(|edge| (edge.a, edge.b) == (a, b))
    }

    fn ring(&mut self, at: u32, tone: Tone, start: f64) {
        if self.rings.len() >= RINGS_MAX {
            self.rings.remove(0);
        }
        self.rings.push(Ring { at, tone, start });
    }

    /// The picture of a state: a node for each member that is in the
    /// epoch, the leader's edge to every one of them, and an edge for
    /// every two that the entries held show to have written to each
    /// other. What was moving stays as it was for the members that are
    /// still there; a member that was heard and is not, or the other way
    /// round, has a ring that says so.
    pub fn sync(&mut self, state: &Snapshot, now: f64) {
        let before = std::mem::take(&mut self.nodes);
        self.phase = state.phase;
        self.epoch = state.epoch.as_ref().map(|epoch| epoch.name.clone()).unwrap_or_default();
        self.nodes = nodes_of(state);
        let here: Vec<u32> = self.nodes.iter().map(|node| node.n).collect();
        self.edges.retain(|edge| here.contains(&edge.a) && here.contains(&edge.b));
        self.pulses.retain(|pulse| here.contains(&pulse.from) && here.contains(&pulse.to));
        self.rings.retain(|ring| here.contains(&ring.at));
        if let Some(leader) = self.nodes.iter().find(|node| node.leads).map(|node| node.n) {
            for n in here.clone() {
                let _ = self.edge_mut(leader, n);
            }
        }
        for row in state.wire.iter().filter(|row| row.work && row.refused.is_empty()) {
            for to in &row.to {
                let _ = self.edge_mut(row.from, *to);
            }
        }
        // A change of who is heard is said once, where it happened.
        let changes: Vec<(u32, Tone)> = self
            .nodes
            .iter()
            .filter_map(|node| {
                let was = before.iter().find(|was| was.n == node.n)?;
                let bad = |node: &Node| node.link == Link::Lost || node.forked;
                match (bad(was), bad(node)) {
                    (false, true) => Some((node.n, Tone::Bad)),
                    (true, false) => Some((node.n, Tone::Good)),
                    _ => None,
                }
            })
            .collect();
        for (at, tone) in changes {
            self.ring(at, tone, now);
        }
    }

    /// A new entry of the logs: it travels from its author to each member
    /// it names, or to every member, within the picture's bounds. One
    /// that is not in effect goes nowhere and is marked at its author. A
    /// record of the epoch's own is no message between members.
    pub fn message(&mut self, row: &WireRow, now: f64, fidelity: Fidelity) {
        if !row.work || self.node(row.from).is_none() {
            return;
        }
        if !row.refused.is_empty() {
            self.ring(row.from, Tone::Bad, now);
            return;
        }
        let to: Vec<u32> = if row.to.is_empty() { self.nodes.iter().map(|node| node.n).filter(|n| *n != row.from).collect() } else { row.to.clone() };
        for to in to {
            let Some(edge) = self.edge_mut(row.from, to) else { continue };
            edge.heat = (edge.heat + 0.34).min(1.0);
            edge.kind = row.n;
            edge.count = edge.count.saturating_add(1);
            let (a, b) = (edge.a, edge.b);
            match fidelity {
                Fidelity::Full => {
                    let on_edge = self.pulses.iter().filter(|pulse| pair(pulse.from, pulse.to) == (a, b)).count();
                    if self.pulses.len() < PULSES_MAX && on_edge < PULSES_PER_EDGE {
                        self.pulses.push(Pulse { from: row.from, to, kind: row.n, start: now });
                    } else {
                        // No room for one more on its way: it is there at once.
                        self.ring(to, Tone::Kind(row.n), now);
                    }
                }
                Fidelity::Stepped => {
                    if let Some(edge) = self.edge_mut(a, b) {
                        edge.lit_until = now + LIT_MS;
                    }
                    self.ring(to, Tone::Kind(row.n), now);
                }
                Fidelity::Still => {}
            }
        }
    }

    /// The picture at `now`: a pulse that arrived becomes a ring at its
    /// end, a ring that was drawn long enough goes, and every edge cools.
    pub fn step(&mut self, now: f64) {
        let arrived: Vec<Pulse> = self.pulses.iter().filter(|pulse| now - pulse.start >= PULSE_MS).cloned().collect();
        self.pulses.retain(|pulse| now - pulse.start < PULSE_MS);
        for pulse in arrived {
            self.ring(pulse.to, Tone::Kind(pulse.kind), pulse.start + PULSE_MS);
        }
        self.rings.retain(|ring| now - ring.start < RING_MS);
        let dt = (now - self.last_step).clamp(0.0, 60_000.0);
        if self.last_step > 0.0 && dt > 0.0 {
            let cool = 0.5f64.powf(dt / HEAT_HALF_LIFE_MS);
            for edge in &mut self.edges {
                edge.heat = if edge.heat * cool < HEAT_FLOOR { 0.0 } else { edge.heat * cool };
            }
        }
        self.last_step = now;
    }

    /// Whether the next frame would differ from this one: something
    /// travels, spreads, is lit or cools, or (where things breathe) a
    /// member's intelligence works. The display console draws no frame
    /// for a picture that stands still.
    pub fn animating(&self, now: f64, fidelity: Fidelity) -> bool {
        if fidelity == Fidelity::Still {
            return false;
        }
        let working = fidelity == Fidelity::Full && self.phase == Phase::Running && self.nodes.iter().any(|node| matches!(node.doing, Doing::Turn | Doing::Tool));
        working || !self.pulses.is_empty() || !self.rings.is_empty() || self.edges.iter().any(|edge| edge.heat > 0.0 || edge.lit_until > now)
    }

    /// What moved is forgotten and what stands is kept: a page that was
    /// hidden draws the present when it is shown again, and plays nothing
    /// back.
    pub fn settle(&mut self) {
        self.pulses.clear();
        self.rings.clear();
        for edge in &mut self.edges {
            edge.lit_until = 0.0;
        }
    }

    /// The picture in words, for a reader who does not see it.
    pub fn describe(&self) -> String {
        if self.nodes.is_empty() {
            return "The epoch's picture: no member is shown yet.".to_string();
        }
        let members: Vec<String> = self
            .nodes
            .iter()
            .map(|node| {
                let mut said = format!("{}{}", node.name, if node.leads { " leads" } else { "" });
                said.push_str(&format!(", {}", link_word(node.link)));
                if node.link != Link::Lost {
                    said.push_str(&format!(", {}", doing_word(node.doing)));
                }
                if node.paused {
                    said.push_str(", its swarm turns held");
                }
                if node.forked {
                    said.push_str(", its log in two histories");
                }
                said
            })
            .collect();
        let carried: u32 = self.edges.iter().map(|edge| edge.count).sum();
        format!(
            "The epoch {} is {}: {} members. {}. {} entries passed between them since this page opened.",
            self.epoch,
            phase_word(self.phase),
            self.nodes.len(),
            members.join(". "),
            carried
        )
    }
}

/// The picture's nodes of a state: each member that is in the epoch, in
/// the order of their numbers.
pub fn nodes_of(state: &Snapshot) -> Vec<Node> {
    state
        .members
        .iter()
        .filter(|member| member.link != Link::Out)
        .map(|member| Node {
            n: member.n,
            name: member.name.clone(),
            leads: member.role == Role::Leader,
            own: member.link == Link::Own,
            link: member.link,
            doing: member.doing,
            paused: member.paused,
            forked: member.forked,
        })
        .collect()
}

/// The member whose node is at `(x, y)` in a stage of `width` by
/// `height`, where [`place`] draws it: the nearest node whose circle holds
/// the point. A stage under [`STAGE_MIN_W`] by [`STAGE_MIN_H`] draws no
/// node, and has none to be at a point.
pub fn node_at(nodes: &[Node], width: f64, height: f64, x: f64, y: f64) -> Option<u32> {
    if width < STAGE_MIN_W || height < STAGE_MIN_H {
        return None;
    }
    place(nodes, width, height)
        .into_iter()
        .map(|spot| (spot.n, (spot.x - x).hypot(spot.y - y), spot.r))
        .filter(|(_, distance, r)| distance <= r)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(n, _, _)| n)
}

/// Where a node is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub n: u32,
    pub x: f64,
    pub y: f64,
    /// The node's radius.
    pub r: f64,
}

/// The room a node's name and its state take over or under it, and at
/// its sides.
pub const LABEL_ROOM: f64 = 38.0;
pub const LABEL_ASIDE: f64 = 70.0;
pub const LEADER_R: f64 = 20.0;
pub const MEMBER_R: f64 = 14.0;
/// The smallest stage the picture is drawn in. A smaller box shows the
/// picture's words alone.
pub const STAGE_MIN_W: f64 = 300.0;
pub const STAGE_MIN_H: f64 = 240.0;

/// Where each node sits in a stage of `width` by `height`: the leader in
/// the middle and the others around it on an ellipse, in the order of
/// their numbers, clockwise from the top. Every instance of an epoch
/// draws the same constellation. Each node keeps room for its words
/// inside the stage, and nobody sits straight under the middle, where the
/// leader's words are: an even number of members is turned by half a
/// step.
pub fn place(nodes: &[Node], width: f64, height: f64) -> Vec<Spot> {
    let (cx, cy) = (width / 2.0, height / 2.0);
    let rx = (width / 2.0 - LABEL_ASIDE).max(40.0);
    let ry = (height / 2.0 - MEMBER_R - LABEL_ROOM).max(40.0);
    let around: Vec<&Node> = if nodes.len() > 1 { nodes.iter().filter(|node| !node.leads).collect() } else { Vec::new() };
    let step = std::f64::consts::TAU / around.len().max(1) as f64;
    let first = -std::f64::consts::FRAC_PI_2 + if around.len().is_multiple_of(2) { step / 2.0 } else { 0.0 };
    let mut spots = Vec::with_capacity(nodes.len());
    for node in nodes {
        match around.iter().position(|other| other.n == node.n) {
            None => spots.push(Spot { n: node.n, x: cx, y: cy, r: if node.leads { LEADER_R } else { MEMBER_R } }),
            Some(at) => {
                let angle = first + step * at as f64;
                spots.push(Spot { n: node.n, x: cx + rx * angle.cos(), y: cy + ry * angle.sin(), r: MEMBER_R });
            }
        }
    }
    // An epoch nobody leads at the moment has nobody in the middle; two
    // nodes that would share the middle cannot be (one leads at most).
    spots
}

/// Whether a node's words go over it: a node in the stage's upper half.
/// Its edges leave it downwards, towards the middle, and its words are
/// clear of them above; a node in the lower half, and the one in the
/// middle, carry theirs below.
pub fn words_above(spot: Spot, height: f64) -> bool {
    spot.y < height / 2.0 - 1.0
}

/// The bend of an edge between two spots: its control point, for a
/// quadratic curve. An edge to the middle is straight; one between two
/// nodes on the ring bows away from the middle, so that it does not run
/// through the leader.
pub fn bend(a: Spot, b: Spot, width: f64, height: f64) -> (f64, f64) {
    let (mx, my) = ((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
    let (cx, cy) = (width / 2.0, height / 2.0);
    let central = |spot: Spot| (spot.x - cx).abs() < 0.5 && (spot.y - cy).abs() < 0.5;
    if central(a) || central(b) {
        return (mx, my);
    }
    let (dx, dy) = (mx - cx, my - cy);
    let far = (dx * dx + dy * dy).sqrt();
    if far < 1.0 {
        // Two nodes across the middle from each other: bow to one side.
        let (ex, ey) = (b.x - a.x, b.y - a.y);
        let len = (ex * ex + ey * ey).sqrt().max(1.0);
        return (mx - ey / len * 34.0, my + ex / len * 34.0);
    }
    (mx + dx / far * 26.0, my + dy / far * 26.0)
}

/// A point of an edge: `t` from 0 at `a` to 1 at `b`, on the curve whose
/// control point is `c`.
pub fn along(a: (f64, f64), c: (f64, f64), b: (f64, f64), t: f64) -> (f64, f64) {
    let t = t.clamp(0.0, 1.0);
    let u = 1.0 - t;
    (u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0, u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1)
}

/// A pulse's progress along its edge at `now`, eased so that it leaves
/// and arrives gently.
pub fn progress(pulse: &Pulse, now: f64) -> f64 {
    let t = ((now - pulse.start) / PULSE_MS).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The far lights of the constellation: `count` points of a stage, each
/// with a size from 0 to 1, the same for one epoch on every page and at
/// every frame. They say nothing; they are where the picture is.
pub fn stars(seed: &str, count: usize, width: f64, height: f64) -> Vec<(f64, f64, f64)> {
    let mut state = seed.bytes().fold(0x9e37_79b9_7f4a_7c15u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3));
    let mut next = move || {
        // xorshift64*: enough for points that only have to look scattered.
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
    };
    (0..count).map(|_| (next() * width, next() * height, next())).collect()
}

/// A name as the picture has room for it: its first characters, and a
/// sign that there are more.
pub fn label(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    let mut cut: String = name.chars().take(max.saturating_sub(1)).collect();
    cut.push('\u{2026}');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::{Epoch, Member, kind_number};

    fn member(n: u32, name: &str, link: Link, doing: Doing) -> Member {
        Member { n, id: format!("a{n}"), name: name.into(), role: if n == 0 { Role::Leader } else { Role::Member }, link, doing, ..Member::default() }
    }

    fn state(members: Vec<Member>) -> Snapshot {
        Snapshot { phase: Phase::Running, epoch: Some(Epoch { name: "atlas".into(), ..Epoch::default() }), members, ..Snapshot::default() }
    }

    fn three() -> Snapshot {
        state(vec![member(0, "Embra", Link::Own, Doing::Idle), member(1, "Aspen", Link::Up, Doing::Idle), member(2, "Cerulean", Link::Up, Doing::Idle)])
    }

    fn row(from: u32, to: &[u32], kind: &str) -> WireRow {
        WireRow { id: format!("{from}.1"), from, to: to.to_vec(), kind: kind.into(), n: kind_number(kind, None), work: true, ..WireRow::default() }
    }

    fn scene_of(state: &Snapshot) -> Scene {
        let mut scene = Scene::default();
        scene.sync(state, 1_000.0);
        scene
    }

    /// The picture of a state: every member that is in the epoch is a
    /// node, the leader has an edge to each, and two members that the
    /// entries show to have written to each other have one too.
    #[test]
    fn the_picture_has_a_node_for_each_member_and_the_leaders_edge_to_each() {
        let mut state = three();
        state.members.push(Member { link: Link::Out, ..member(3, "Delta", Link::Out, Doing::Away) });
        state.wire = vec![row(1, &[2], "ask"), WireRow { refused: "not in effect".into(), ..row(2, &[3], "ask") }, WireRow { work: false, ..row(2, &[1], "key") }];
        let scene = scene_of(&state);
        assert_eq!(scene.nodes.iter().map(|node| (node.n, node.name.as_str(), node.leads, node.own)).collect::<Vec<_>>(), [(0, "Embra", true, true), (1, "Aspen", false, false), (2, "Cerulean", false, false)]);
        assert_eq!(scene.edges.iter().map(|edge| (edge.a, edge.b)).collect::<Vec<_>>(), [(0, 1), (0, 2), (1, 2)], "a member that is out has no node and no edge");
        assert_eq!((scene.phase, scene.epoch.as_str()), (Phase::Running, "atlas"));
        assert!(scene.pulses.is_empty() && scene.rings.is_empty(), "what was held when the page opened is not played");

        // Synced again with the same state, nothing is added and what an edge carried is kept.
        let mut scene = scene;
        scene.message(&row(0, &[1], "task"), 1_000.0, Fidelity::Still);
        let carried = scene.edges[0].count;
        scene.sync(&state, 2_000.0);
        assert_eq!((scene.edges.len(), scene.edges[0].count, scene.rings.len()), (3, carried, 0));
    }

    /// A member that is heard no longer, and one that is heard again, has
    /// a ring where it is, once: a state that says the same again says
    /// nothing new.
    #[test]
    fn a_member_that_is_lost_or_heard_again_is_marked_once() {
        let mut scene = scene_of(&three());
        let mut lost = three();
        lost.members[2].link = Link::Lost;
        scene.sync(&lost, 5_000.0);
        assert_eq!(scene.rings, [Ring { at: 2, tone: Tone::Bad, start: 5_000.0 }]);
        scene.sync(&lost, 5_100.0);
        assert_eq!(scene.rings.len(), 1);
        scene.step(5_000.0 + RING_MS);
        scene.sync(&three(), 9_000.0);
        assert_eq!(scene.rings, [Ring { at: 2, tone: Tone::Good, start: 9_000.0 }]);
        // A member that leaves takes what was on its way to it with it.
        scene.message(&row(0, &[2], "task"), 9_000.0, Fidelity::Full);
        assert_eq!(scene.pulses.len(), 1);
        let mut gone = three();
        gone.members[2].link = Link::Out;
        scene.sync(&gone, 9_100.0);
        assert!(scene.pulses.is_empty() && scene.rings.is_empty() && scene.edges.iter().all(|edge| edge.b != 2));
    }

    /// An entry travels from its author to whom it names, or to every
    /// member; it arrives as a ring of its kind; one that is not in
    /// effect goes nowhere and is marked at its author; a record of the
    /// epoch's own moves nothing.
    #[test]
    fn an_entry_travels_its_edge_and_arrives_as_a_ring() {
        let mut scene = scene_of(&three());
        scene.message(&row(0, &[1], "task"), 1_000.0, Fidelity::Full);
        assert_eq!(scene.pulses, [Pulse { from: 0, to: 1, kind: Some(0), start: 1_000.0 }]);
        let edge = &scene.edges[0];
        assert!(edge.heat > 0.3 && edge.kind == Some(0) && edge.count == 1);
        // To every member: one pulse an edge, and an edge that was not there before.
        scene.message(&row(1, &[], "finding"), 1_100.0, Fidelity::Full);
        assert_eq!(scene.pulses.iter().map(|pulse| (pulse.from, pulse.to)).collect::<Vec<_>>(), [(0, 1), (1, 0), (1, 2)]);
        assert!(scene.edges.iter().any(|edge| (edge.a, edge.b) == (1, 2)));

        scene.step(1_000.0 + PULSE_MS - 1.0);
        assert_eq!((scene.pulses.len(), scene.rings.len()), (3, 0));
        scene.step(1_000.0 + PULSE_MS);
        assert_eq!(scene.pulses.len(), 2);
        assert_eq!(scene.rings, [Ring { at: 1, tone: Tone::Kind(Some(0)), start: 1_000.0 + PULSE_MS }]);
        scene.step(1_100.0 + PULSE_MS + RING_MS);
        assert!(scene.pulses.is_empty() && scene.rings.is_empty());

        scene.message(&WireRow { refused: "a leader's kind from a member".into(), ..row(1, &[2], "task") }, 9_000.0, Fidelity::Full);
        assert_eq!((scene.pulses.len(), scene.rings.clone()), (0, vec![Ring { at: 1, tone: Tone::Bad, start: 9_000.0 }]));
        let before = scene.clone();
        scene.message(&WireRow { work: false, ..row(0, &[], "pause") }, 9_000.0, Fidelity::Full);
        scene.message(&row(7, &[1], "ask"), 9_000.0, Fidelity::Full);
        scene.message(&row(1, &[1], "ask"), 9_000.0, Fidelity::Full);
        scene.message(&row(1, &[9], "ask"), 9_000.0, Fidelity::Full);
        assert_eq!(scene, before, "an entry of nobody in the picture, to itself, or to nobody in it, draws nothing");
    }

    /// The picture's cost does not grow with the swarm's traffic: six
    /// pulses an edge and ninety-six in all, and a bounded number of
    /// rings; what is past that arrives at once.
    #[test]
    fn the_picture_holds_a_bounded_number_of_pulses_and_rings() {
        let members: Vec<Member> = (0..16).map(|n| member(n, &format!("m{n}"), if n == 0 { Link::Own } else { Link::Up }, Doing::Idle)).collect();
        let mut scene = scene_of(&state(members));
        for _ in 0..20 {
            scene.message(&row(0, &[1], "task"), 1_000.0, Fidelity::Full);
        }
        assert_eq!(scene.pulses.len(), PULSES_PER_EDGE);
        assert_eq!(scene.edges[0].count, 20, "every entry is counted");
        assert_eq!(scene.rings.len(), 20 - PULSES_PER_EDGE, "the ones with no room on the way are there at once");
        for _ in 0..40 {
            scene.message(&row(0, &[], "finding"), 1_000.0, Fidelity::Full);
        }
        assert_eq!(scene.pulses.len(), 15 * PULSES_PER_EDGE, "the leader's fifteen edges are full");
        // Another member's entries to every member fill the picture, and no more than that.
        for _ in 0..40 {
            scene.message(&row(1, &[], "finding"), 1_000.0, Fidelity::Full);
        }
        assert_eq!(scene.pulses.len(), PULSES_MAX);
        assert_eq!(scene.rings.len(), RINGS_MAX);
        assert!(scene.edges.iter().all(|edge| edge.heat <= 1.0));
        let on_edge = |a: u32, b: u32| scene.pulses.iter().filter(|pulse| pair(pulse.from, pulse.to) == (a, b)).count();
        assert!((1..16).all(|n| on_edge(0, n) <= PULSES_PER_EDGE));
    }

    /// The display console and a reader who asked for less motion get no
    /// travelling pulse: an edge is lit for a moment with a ring at the
    /// receiver, or only counts. A picture in which nothing moves asks
    /// for no frame.
    #[test]
    fn the_display_lights_an_edge_and_a_still_picture_only_counts() {
        let mut stepped = scene_of(&three());
        assert!(!stepped.animating(1_000.0, Fidelity::Stepped));
        stepped.message(&row(0, &[1], "task"), 1_000.0, Fidelity::Stepped);
        assert!(stepped.pulses.is_empty());
        assert_eq!((stepped.edges[0].lit_until, stepped.rings.len()), (1_000.0 + LIT_MS, 1));
        assert!(stepped.animating(1_000.0, Fidelity::Stepped));

        let mut still = scene_of(&three());
        still.message(&row(0, &[1], "task"), 1_000.0, Fidelity::Still);
        assert_eq!((still.pulses.len(), still.rings.len(), still.edges[0].count, still.edges[0].kind), (0, 0, 1, Some(0)));
        assert!(!still.animating(1_000.0, Fidelity::Still), "nothing moves for a reader who asked for that");

        // An edge cools to nothing, and then the picture stands still.
        stepped.step(1_000.0);
        let mut now = 1_000.0;
        let mut frames = 0;
        while stepped.animating(now, Fidelity::Stepped) {
            now += 500.0;
            frames += 1;
            stepped.step(now);
            assert!(frames < 400, "the picture comes to rest");
        }
        assert!(stepped.edges[0].heat == 0.0 && frames > 10, "it cooled over many frames: {frames}");
        // A member's work breathes in a browser and stands on the display.
        let mut working = three();
        working.members[1].doing = Doing::Turn;
        let scene = scene_of(&working);
        assert!(scene.animating(1_000.0, Fidelity::Full) && !scene.animating(1_000.0, Fidelity::Stepped));
        let mut paused = working;
        paused.phase = Phase::Paused;
        assert!(!scene_of(&paused).animating(1_000.0, Fidelity::Full), "a paused epoch's picture rests");
    }

    /// A point on a node is that node's member, wherever the node is
    /// placed and however large the epoch; a point beside every node, the
    /// middle of an epoch nobody leads and a stage too small to draw in
    /// are no member's. The nodes are the ones the scene draws.
    #[test]
    fn a_point_on_a_node_is_that_node_and_a_point_beside_them_is_none() {
        for (width, height) in [(STAGE_MIN_W, STAGE_MIN_H), (520.0, 360.0), (1200.0, 700.0)] {
            for count in 1..=16u32 {
                let state = state((0..count).map(|n| member(n, &format!("m{n}"), Link::Up, Doing::Idle)).collect());
                let nodes = nodes_of(&state);
                assert_eq!(nodes, scene_of(&state).nodes, "the nodes are the scene's");
                for spot in place(&nodes, width, height) {
                    assert_eq!(node_at(&nodes, width, height, spot.x, spot.y), Some(spot.n), "{count} in {width}x{height}: the middle of {}", spot.n);
                    assert_eq!(node_at(&nodes, width, height, spot.x + spot.r * 0.7, spot.y - spot.r * 0.7), Some(spot.n), "inside its circle");
                    assert_ne!(node_at(&nodes, width, height, spot.x + spot.r + 1.0, spot.y), Some(spot.n), "beside it: {count} in {width}x{height}");
                    assert_ne!(node_at(&nodes, width, height, spot.x, spot.y - spot.r - 1.0), Some(spot.n), "above it: {count} in {width}x{height}");
                }
                assert_eq!(node_at(&nodes, width, height, 0.0, 0.0), None, "a corner of {width}x{height}");
            }
        }
        let nodes = nodes_of(&three());
        for (width, height) in [(STAGE_MIN_W - 1.0, STAGE_MIN_H), (STAGE_MIN_W, STAGE_MIN_H - 1.0)] {
            let spots = place(&nodes, width, height);
            assert!(spots.iter().all(|spot| node_at(&nodes, width, height, spot.x, spot.y).is_none()), "a stage too small draws nothing: {width}x{height}");
        }
        let mut nobody_leads = three();
        nobody_leads.members[0].role = Role::Member;
        let nodes = nodes_of(&nobody_leads);
        assert_eq!(node_at(&nodes, 600.0, 400.0, 300.0, 200.0), None, "the middle of an epoch nobody leads");
    }

    /// A page that was hidden draws the present when it is shown again.
    #[test]
    fn what_moved_is_forgotten_when_the_page_was_hidden() {
        let mut scene = scene_of(&three());
        scene.message(&row(0, &[1], "task"), 1_000.0, Fidelity::Full);
        scene.message(&row(0, &[2], "task"), 1_000.0, Fidelity::Stepped);
        scene.settle();
        assert!(scene.pulses.is_empty() && scene.rings.is_empty() && scene.edges.iter().all(|edge| edge.lit_until == 0.0));
        assert_eq!(scene.edges.iter().map(|edge| edge.count).sum::<u32>(), 2, "what was carried is kept");
    }

    /// Every node sits inside the stage with room for its name, the
    /// leader in the middle, and no two nodes closer than they are wide:
    /// for every size of epoch, in the smallest stage and in a large one.
    #[test]
    fn every_node_sits_inside_the_stage_and_apart_from_the_others() {
        for (width, height) in [(STAGE_MIN_W, STAGE_MIN_H), (520.0, 360.0), (1200.0, 700.0), (360.0, 900.0)] {
            for count in 1..=16u32 {
                let nodes = scene_of(&state((0..count).map(|n| member(n, &format!("m{n}"), Link::Up, Doing::Idle)).collect())).nodes;
                let spots = place(&nodes, width, height);
                assert_eq!(spots.len(), count as usize);
                let leader = spots.iter().find(|spot| spot.n == 0).unwrap();
                assert!((leader.x - width / 2.0).abs() < 1e-9 && leader.r == LEADER_R, "the leader is in the middle");
                for spot in &spots {
                    assert!(spot.x - spot.r >= 0.0 && spot.x + spot.r <= width, "{count} in {width}x{height}: {spot:?}");
                    // Its two lines of words fit over it or under it, whichever side they are on.
                    if words_above(*spot, height) {
                        assert!(spot.y - spot.r - LABEL_ROOM >= -0.001, "{count} in {width}x{height}: its words fit over it: {spot:?}");
                    } else {
                        assert!(spot.y + spot.r + LABEL_ROOM <= height + 0.001, "{count} in {width}x{height}: its words fit under it: {spot:?}");
                    }
                    // Nobody sits straight under the middle, where the leader's words are.
                    assert!(spot.n == 0 || (spot.x - width / 2.0).abs() > 1.0 || spot.y < height / 2.0, "{count} in {width}x{height}: {spot:?}");
                }
                for (at, a) in spots.iter().enumerate() {
                    for b in &spots[at + 1..] {
                        let apart = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
                        // In the smallest stage sixteen nodes stand shoulder to shoulder; they never overlap.
                        assert!(apart >= a.r + b.r - 0.5, "{count} in {width}x{height}: {a:?} and {b:?} are {apart:.1} apart");
                    }
                }
            }
        }
        // Every instance draws one constellation: the order is the charter's, clockwise from the top.
        // Two members stand at the leader's sides; of three, the first is at the top.
        let spots = place(&scene_of(&three()).nodes, 600.0, 400.0);
        assert!(spots[1].x > spots[0].x && spots[2].x < spots[0].x && (spots[1].y - 200.0).abs() < 1e-9 && (spots[2].y - 200.0).abs() < 1e-9, "{spots:?}");
        assert!(!words_above(spots[0], 400.0) && !words_above(spots[1], 400.0));
        let four = state((0..4).map(|n| member(n, &format!("m{n}"), Link::Up, Doing::Idle)).collect());
        let spots = place(&scene_of(&four).nodes, 600.0, 400.0);
        assert!((spots[1].x - 300.0).abs() < 1e-9 && spots[1].y < 200.0 && words_above(spots[1], 400.0), "the first of three is straight above, its words over it: {spots:?}");
        assert!(spots[2].x > 300.0 && spots[2].y > 200.0 && spots[3].x < 300.0 && spots[3].y > 200.0 && !words_above(spots[2], 400.0));
        // Nobody leads at the moment: nobody is in the middle.
        let mut leaderless = three();
        leaderless.members[0].role = Role::Member;
        let spots = place(&scene_of(&leaderless).nodes, 600.0, 400.0);
        assert!(spots.iter().all(|spot| (spot.x - 300.0).abs() > 1.0 || (spot.y - 200.0).abs() > 1.0));
    }

    #[test]
    fn an_edge_is_a_curve_from_one_node_to_the_other() {
        let (a, b) = (Spot { n: 1, x: 100.0, y: 50.0, r: 14.0 }, Spot { n: 2, x: 500.0, y: 50.0, r: 14.0 });
        let c = bend(a, b, 600.0, 400.0);
        assert!(c.1 < 50.0, "an edge between two nodes on the ring bows away from the middle: {c:?}");
        assert_eq!(along((a.x, a.y), c, (b.x, b.y), 0.0), (100.0, 50.0));
        assert_eq!(along((a.x, a.y), c, (b.x, b.y), 1.0), (500.0, 50.0));
        let mid = along((a.x, a.y), c, (b.x, b.y), 0.5);
        assert!((mid.0 - 300.0).abs() < 1e-9 && mid.1 < 50.0);
        // An edge to the middle is straight.
        let centre = Spot { n: 0, x: 300.0, y: 200.0, r: 20.0 };
        assert_eq!(bend(centre, a, 600.0, 400.0), (200.0, 125.0));
        // Two nodes across the middle from each other do not run through it.
        let (west, east) = (Spot { n: 1, x: 100.0, y: 200.0, r: 14.0 }, Spot { n: 2, x: 500.0, y: 200.0, r: 14.0 });
        let across = bend(west, east, 600.0, 400.0);
        assert!((across.1 - 200.0).abs() > 30.0, "{across:?}");
        // A pulse leaves gently, is half way at half its time, and stays at its end.
        let pulse = Pulse { from: 0, to: 1, kind: None, start: 1_000.0 };
        assert_eq!((progress(&pulse, 1_000.0), progress(&pulse, 1_000.0 + PULSE_MS / 2.0), progress(&pulse, 99_000.0)), (0.0, 0.5, 1.0));
        assert!(progress(&pulse, 1_000.0 + PULSE_MS / 10.0) < 0.1);
    }

    #[test]
    fn the_far_lights_are_one_epochs_on_every_page_and_inside_the_stage() {
        let first = stars("3f9a1c2e77b0", 60, 800.0, 500.0);
        assert_eq!(first, stars("3f9a1c2e77b0", 60, 800.0, 500.0));
        assert_ne!(first, stars("3f9a1c2e77b1", 60, 800.0, 500.0));
        assert_eq!(first.len(), 60);
        assert!(first.iter().all(|(x, y, size)| (0.0..800.0).contains(x) && (0.0..500.0).contains(y) && (0.0..1.0).contains(size)));
        let spread = first.iter().filter(|(x, _, _)| *x < 400.0).count();
        assert!((15..=45).contains(&spread), "scattered over the stage: {spread} of 60 on its left half");
    }

    /// The picture in words: who leads, who is heard, what each does. A
    /// member that is not heard is not said to do anything.
    #[test]
    fn the_picture_is_said_in_words() {
        assert_eq!(Scene::default().describe(), "The epoch's picture: no member is shown yet.");
        let mut state = three();
        state.members[1].doing = Doing::Tool;
        state.members[1].paused = true;
        state.members[2].link = Link::Lost;
        state.members[2].doing = Doing::Turn;
        let mut scene = scene_of(&state);
        scene.message(&row(0, &[1], "task"), 1_000.0, Fidelity::Still);
        assert_eq!(
            scene.describe(),
            "The epoch atlas is running: 3 members. Embra leads, this instance, idle. Aspen, linked, runs a tool, its swarm turns held. Cerulean, not heard. 1 entries passed between them since this page opened."
        );
        assert_eq!((label("Cerulean", 8), label("Borealis-with-a-long-name", 8), label("", 8)), ("Cerulean".to_string(), "Boreali\u{2026}".to_string(), String::new()));
    }
}
