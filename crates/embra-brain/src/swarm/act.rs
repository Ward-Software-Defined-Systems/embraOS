//! `/swarm`, carried out: what a planned step does.
//!
//! `command::plan` says what an action comes to; this module does it. What
//! shows is read from the hub, what sets is written to the configuration
//! or to the operator's switch on STATE, and what the swarm service
//! decides is asked of it, whose sentence is then the answer. Two steps
//! are the caller's, because each runs a turn of the intelligence first:
//! an epoch that is formed (the frame is drafted) and a charter that is
//! accepted (the soul is asked). They are handed back.

use std::path::PathBuf;

use embra_boot::net::Card;

use embra_common::proto::swarm as wire;
use embra_common::proto::swarm::control_request::Control;

use super::charter::CharterView;
use super::command::{Accept, Invites, Planned, Show, Step, USAGE};
use super::hub::Hub;
use super::texts::{shown, whole};
use super::{Off, Pause, Role, Standing, ToolPolicy, known};
use crate::db::WardsonDbClient;
use crate::network::Reply;

/// Where the operator's own records of the swarm are. The machine's is
/// [`Paths::in_force`]; a test names its own.
#[derive(Debug, Clone)]
pub(crate) struct Paths {
    /// The switch embrad follows.
    pub settings: PathBuf,
    /// The machines this instance was paired with.
    pub known: PathBuf,
    /// Where the kernel lists the machine's network interfaces: a
    /// link-local address names a card of them.
    pub net: PathBuf,
    /// The network's settings: while mDNS is on the swarm service runs for
    /// it with the swarm off.
    pub network: PathBuf,
}

impl Paths {
    pub(crate) fn in_force() -> Self {
        Paths {
            settings: PathBuf::from(embra_boot::swarm::SETTINGS_PATH),
            known: PathBuf::from(embra_boot::swarm::KNOWN_PATH),
            net: PathBuf::from(embra_boot::net::SYS_CLASS_NET),
            network: PathBuf::from(embra_boot::net_settings::SETTINGS_PATH),
        }
    }

    /// This machine's cards.
    pub(crate) fn cards(&self) -> Vec<Card> {
        embra_boot::net::cards(&self.net)
    }
}

pub(crate) struct Deps<'a> {
    pub hub: &'a Hub,
    pub db: &'a WardsonDbClient,
    pub paths: &'a Paths,
}

/// What a step came to.
#[derive(Debug, PartialEq)]
pub(crate) enum Done {
    Said(Reply),
    /// An epoch is to be formed: the caller has the frame drafted, then
    /// calls [`form`].
    Form { name: String, goal: String, bound: u32 },
    /// The charter before this instance is to be answered: the caller holds
    /// what the soul made of it, and has the soul asked where that is not in.
    Accept(Accept),
    /// This instance's own swarm turns are to pause, or to go on: the
    /// caller keeps the pause where a brain that starts again finds it.
    Pause(bool),
}

fn said(text: impl Into<String>) -> Done {
    Done::Said(Reply::said(text))
}

fn refusal(form: &str, why: impl AsRef<str>) -> Reply {
    Reply::refusal(format!("Not run: /swarm {form}. {}", sentence(why.as_ref())))
}

fn not_run(form: &str, why: impl AsRef<str>) -> Done {
    Done::Said(refusal(form, why))
}

/// A fragment of the service's as a sentence: its first letter a capital,
/// a full stop at its end.
pub(crate) fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else { return String::new() };
    let mut out: String = first.to_uppercase().chain(chars).collect();
    if !out.ends_with(['.', '!', '?', ':']) {
        out.push('.');
    }
    out
}

/// The first eight hex digits of a machine's id: what an operator reads.
fn short_id(id: &[u8]) -> String {
    hex::encode(id).chars().take(8).collect()
}

/// Where a machine is reached, in the spelling the page shares and
/// `/swarm invite` reads back (`swarm::place_shown`): a link-local address
/// with the card of this machine it holds on.
fn address(reach: Option<&wire::Endpoint>, cards: &[Card]) -> String {
    match reach.and_then(|reach| Some((embra_boot::swarm::ip_of(&reach.ip)?, reach))) {
        Some((ip, reach)) => embra_boot::swarm::place_shown(ip, reach.scope, reach.port, cards),
        None => "no address".to_string(),
    }
}

/// An address as the operator writes one (`swarm::place_typed`), or why it
/// is none.
fn place_of(text: &str, cards: &[Card]) -> Result<wire::Endpoint, String> {
    let (ip, scope, port) = embra_boot::swarm::place_typed(text, cards)?;
    let ip = match ip {
        std::net::IpAddr::V4(v4) => v4.octets().to_vec(),
        std::net::IpAddr::V6(v6) => v6.octets().to_vec(),
    };
    Ok(wire::Endpoint { ip, scope, port: u32::from(port) })
}

/// Whether a word is written as an address: no name an instance gives
/// itself, and no id, has a dot, a colon, a percent sign or a bracket. Such
/// a word is read as an address alone, and why it is none is said; a name
/// under `.local` ([`local_name`]) is taken before it is.
fn written_as_address(word: &str) -> bool {
    word.contains(['.', ':', '%', '['])
}

/// A word that is a name under `.local` (mDNS, experimental), in lower
/// case: the service asks for the machine that answers to it on every card
/// when the epoch is formed, and invites the address that answered.
fn local_name(word: &str) -> Option<String> {
    let name = word.to_ascii_lowercase();
    embra_boot::names::local_name_ok(&name).then_some(name)
}

/// A machine's whole id as a word: its sixty-four hex digits. No instance's
/// name is as long (`embra_swarm::charter::INSTANCE_MAX_BYTES`), so nothing
/// a machine calls itself stands in for another's whole id. The swarm page
/// names a machine this way; an operator at a console writes a name or the
/// id's first digits.
fn whole_id(word: &str) -> Option<Vec<u8>> {
    if word.len() != 64 {
        return None;
    }
    hex::decode(word).ok()
}

/// A machine as the operator names one for an invitation: an address, its
/// name under `.local`, the name an instance heard on the network gives
/// itself, the first digits of its id, or its whole id. Refused with the
/// fragment that says why.
fn invite_word(text: &str, cards: &[Card]) -> Result<(), String> {
    if local_name(text).is_some() {
        return Ok(());
    }
    match place_of(text, cards) {
        Ok(_) => Ok(()),
        Err(why) if written_as_address(text) => Err(why),
        Err(_) if whole_id(text).is_some() || embra_swarm::charter::instance_name_ok(text) => Ok(()),
        Err(_) => Err(format!(
            "a machine is named as /swarm peers shows it, by its address, like 192.0.2.17, 192.0.2.17:3400 or fe80::1%eth1, or by its name under .local, like orrery.local: {} is none of them",
            shown(text, 64)
        )),
    }
}

/// Whose soul judged: a machine that was called, or this instance, when
/// the row is the machine that invites it. An answer is said as what came
/// of the judgment: joined on the operator's word where the soul was
/// unsure or no model judged, and a decline as what the soul made of the
/// charter, since a decline is the operator's (its words open the
/// rationale) or the soul's refusal.
fn verdict_words(clearance: Option<&wire::Clearance>, of_this_instance: bool, standing: wire::InviteStanding) -> Option<String> {
    use wire::{InviteStanding as S, Verdict as V};
    let clearance = clearance?;
    let whose = if of_this_instance { "this instance's soul" } else { "its soul" };
    let joined = if of_this_instance { "this instance joined on your word" } else { "it joined on its operator's word" };
    let word = match (clearance.verdict(), standing) {
        (V::Unspecified, _) => return None,
        (V::Allow, S::Declined) => format!("{whose} allowed it"),
        (V::Allow, _) => format!("{whose} allows it"),
        (V::Refuse, _) => format!("{whose} refuses it"),
        (V::Escalate, S::Accepted) => format!("{whose} was unsure, and {joined}"),
        (V::Escalate, S::Declined) => format!("{whose} was unsure"),
        (V::Escalate, _) if of_this_instance => format!("{whose} was unsure, and you decide: /swarm accept confirm accepts it on your word"),
        (V::Escalate, _) => format!("{whose} was unsure, and its operator decides"),
        (V::Unjudged, S::Accepted) => format!("no model judged it, and {joined}"),
        (V::Unjudged, S::Declined) => "no model judged it".to_string(),
        (V::Unjudged, _) if of_this_instance => "no model judged it: /swarm accept asks again, and /swarm accept unjudged accepts it on your word".to_string(),
        (V::Unjudged, _) => "no model judged it: its operator decides".to_string(),
        (V::NotHad, S::Proposed) if of_this_instance => "this instance's soul gave no judgment: /swarm accept asks it again".to_string(),
        (V::NotHad, _) => format!("{whose} gave no judgment"),
        (V::NotAsked, S::Proposed) if of_this_instance => "this instance's soul was asked about a charter of that machine before, and is asked about this one on your word: /swarm accept asks it".to_string(),
        (V::NotAsked, _) => format!("{whose} was not asked"),
    };
    Some(if clearance.rationale.trim().is_empty() { word } else { format!("{word} ({})", shown(&clearance.rationale, embra_tools_core::swarm::VERDICT_REASON_MAX)) })
}

/// One machine of what is being formed. Where this instance forms, the
/// row is a machine it called, and says where that machine stands. Where
/// this instance was invited, the row is the machine that invites it, and
/// the standing and the judgment the service keeps with it are this
/// instance's own: the row says what that machine did and what this
/// instance made of it (on three machines the first wording read as if
/// the inviter had its own charter before it, and its soul had judged).
fn invitation_line(row: &wire::InvitationRow, invites_this_one: bool, cards: &[Card]) -> String {
    let who = if row.name.is_empty() { address(row.reach.as_ref(), cards) } else { format!("{} at {}", shown(&row.name, 64), address(row.reach.as_ref(), cards)) };
    let standing = match row.standing() {
        wire::InviteStanding::Proposed if invites_this_one => "sent its charter".to_string(),
        wire::InviteStanding::Accepted if invites_this_one => "sent its charter, and this instance accepted it".to_string(),
        wire::InviteStanding::Declined if invites_this_one => "sent its charter, and this instance declined it".to_string(),
        wire::InviteStanding::Calling if invites_this_one => "is calling".to_string(),
        wire::InviteStanding::Calling => "is being called".to_string(),
        wire::InviteStanding::Pairing if row.asks_code => format!(
            "shows the code {}: when its page shows the same six digits, /swarm code confirm{}; when it shows others, /swarm code reject",
            shown(&row.code, 12),
            if row.name.is_empty() { String::new() } else { format!(" {}", shown(&row.name, 64)) }
        ),
        // This side knows that machine, or its operator answered: the code
        // is shown all the same, for the operator there to compare.
        wire::InviteStanding::Pairing if !row.code.is_empty() => format!("is being paired: its operator compares the code there with the one here, {}", shown(&row.code, 12)),
        wire::InviteStanding::Pairing => "is being paired".to_string(),
        wire::InviteStanding::Paired => "is paired".to_string(),
        wire::InviteStanding::Proposed => "has the charter before it".to_string(),
        wire::InviteStanding::Accepted => "accepted".to_string(),
        wire::InviteStanding::Declined => "declined".to_string(),
        wire::InviteStanding::Failed => format!("is out ({})", shown(&row.why, 200)),
    };
    match verdict_words(row.clearance.as_ref(), invites_this_one, row.standing()) {
        Some(verdict) => format!("- {who} {standing}; {verdict}"),
        None => format!("- {who} {standing}"),
    }
}

/// What is said before the service's sentence on how a forming or an
/// invitation here ended. The swarm page says it with the same words
/// (`embra_tools_core::swarm_page::NOTE_LEAD`).
const NOTE_LEAD: &str = embra_tools_core::swarm_page::NOTE_LEAD;

/// Where the swarm stands on this instance, for its operator.
/// The sentence the service says of an epoch it holds apart, shown to
/// this length at most.
const HELD_APART_SHOWN: usize = 1024;

/// What this instance's build is, as `/swarm` says it: an epoch's machines
/// all run one build (`embra_swarm::builds`).
fn build_words(build: &str) -> String {
    if build.is_empty() {
        "It does not know its own build (its release stamp did not read): it forms and joins no epoch.".to_string()
    } else {
        format!("It runs build {}: an epoch's machines all run one build.", shown(build, embra_swarm::builds::BUILD_MAX_BYTES))
    }
}

/// What `/swarm` answers: where the swarm stands here, and whatever it
/// stands at, why the service cannot store what it is handed, where it
/// cannot: what this instance writes waits here then.
pub(crate) fn standing_text(hub: &Hub, cards: &[Card]) -> String {
    let mut text = stands(hub, cards);
    if let Some(why) = hub.store_fault() {
        text.push('\n');
        text.push_str(&embra_tools_core::swarm_page::store_fault_word(&shown(&why, embra_tools_core::swarm::REASON_MAX)));
    }
    text
}

fn stands(hub: &Hub, cards: &[Card]) -> String {
    const WHAT: &str = "embraOS-Epoch-Swarm (experimental)";
    let standing = hub.standing();
    let now = std::time::Instant::now();
    match &standing {
        Standing::Off(Off::Switched) => format!(
            "{WHAT} is off on this instance. /swarm on switches it on: the swarm service then runs, and other embraOS instances on the network can find this one and invite it. /swarm help lists the command's forms."
        ),
        Standing::Off(Off::KernelLine) => format!("{WHAT} is switched off on the kernel line for this boot (embra.swarm=0)."),
        Standing::Off(Off::Away(why)) => format!("{WHAT} is switched on, and its service does not answer: {}", sentence(why)),
        Standing::Idle => hub
            .with_view(|view| {
                let heard = view.peers.len();
                let mut text = format!(
                    "{WHAT} is on. This instance is called {} to the others and is in no epoch. {} {heard} other {} heard on the network (/swarm peers).",
                    shown(&view.this.name, 64),
                    build_words(&view.this.build),
                    if heard == 1 { "instance is" } else { "instances are" }
                );
                if view.this.open {
                    text.push_str(" It takes an invitation now.");
                } else {
                    text.push_str(" /swarm open takes an invitation for five minutes; /swarm invite and /swarm form form an epoch here.");
                }
                if !view.note.is_empty() {
                    // The note can carry another machine's words (what it
                    // said as it went): shown as any text of another's.
                    text.push_str(&format!(" {NOTE_LEAD} {}", sentence(&shown(&view.note, embra_tools_core::swarm::REASON_MAX))));
                }
                text
            })
            .map(|mut text| {
                if let Some(epoch) = hub.lost() {
                    text.push_str(&format!(
                        "\nThe epoch {epoch} this instance's session goes on in is not on this machine any more: its swarm directory was lost. A member of the epoch hands it back once this machine has been unheard for five minutes, and this instance reads its own log back from the members before it takes part again. /swarm dismiss lets it go."
                    ));
                }
                // The service's own sentence: why the epoch it holds is not
                // taken up, and what takes it up or puts it away.
                if let Some(why) = hub.held_apart() {
                    text.push('\n');
                    text.push_str(&shown(&why, HELD_APART_SHOWN));
                }
                text
            })
            .unwrap_or_default(),
        Standing::Forming => hub
            .with_view(|view| {
                let mut text = "This instance forms an epoch:".to_string();
                for row in &view.invitations {
                    text.push('\n');
                    text.push_str(&invitation_line(row, false, cards));
                }
                if view.charter.is_empty() {
                    text.push_str("\nIts charter is written once every machine is paired or out.");
                } else if view.can.iter().any(|can| can == "accept") {
                    // What its soul made of it, where that is in: a plain
                    // accept asks the soul only where this brain holds no
                    // judgment, and one that started again holds none.
                    text.push_str(&match verdict_words(view.this.judgment.as_deref(), true, wire::InviteStanding::Proposed) {
                        None => "\nIts charter is written (/swarm charter), and this instance's own soul is asked about it: /swarm accept.".to_string(),
                        Some(words) => {
                            let verdict = view.this.judgment.as_ref().map(|judgment| judgment.verdict());
                            // It is accepted by itself on this judgment: it stands here only where that failed.
                            let accepts = if verdict == Some(wire::Verdict::Allow) { " /swarm accept accepts it." } else { "" };
                            let again = if matches!(verdict, Some(wire::Verdict::Allow | wire::Verdict::Escalate | wire::Verdict::Unjudged)) {
                                " Where the brain started again since, /swarm accept asks the soul first."
                            } else {
                                ""
                            };
                            format!("\nIts charter is written (/swarm charter) and waits for this instance's own answer; {words}.{accepts}{again}")
                        }
                    });
                } else if view.can.iter().any(|can| can == "start") {
                    text.push_str("\n/swarm start begins the epoch with the machines that accepted.");
                } else {
                    text.push_str("\nIts charter is written (/swarm charter) and waits for the machines' answers.");
                }
                text.push_str(" /swarm void ends what is being formed.");
                text
            })
            .unwrap_or_default(),
        Standing::Invited => hub
            .with_view(|view| {
                let mut text = "Another instance invites this one to an epoch:".to_string();
                for row in &view.invitations {
                    text.push('\n');
                    text.push_str(&invitation_line(row, true, cards));
                }
                if view.charter.is_empty() {
                    text.push_str("\nIts charter comes once every machine it invited is paired. /swarm decline ends the invitation here.");
                } else if view.can.iter().any(|can| can == "accept") {
                    text.push_str("\nIts charter is before this instance (/swarm charter). /swarm accept joins what this instance's soul allowed, and asks the soul where no judgment is in or the brain started again since; /swarm decline declines.");
                } else {
                    text.push_str("\nThis instance answered its charter (/swarm charter), and the epoch begins when its leader starts it. Until then /swarm decline takes the answer back.");
                }
                text
            })
            .unwrap_or_default(),
        Standing::Running(place) | Standing::Paused(place, _) | Standing::Ended(place) => {
            let (used, bound) = hub.turns(now);
            // When the bound is reached the epoch looks idle, and nothing
            // else says why: the standing does, with when a turn runs next.
            let full = hub.next_slot(now).map(|free| free.saturating_duration_since(now).as_secs().div_ceil(60).max(1));
            // Read before the view: the hub's lock is held while it is read.
            let taken = hub.taken_back();
            hub.with_view(|view| {
                let Some(epoch) = &view.epoch else { return String::new() };
                let members: Vec<String> = view
                    .members
                    .iter()
                    .map(|row| {
                        let mut words = Vec::new();
                        if row.leads {
                            words.push("leads");
                        }
                        match row.link() {
                            wire::MemberLink::Own => words.push("this instance"),
                            wire::MemberLink::Lost => words.push("not heard"),
                            wire::MemberLink::Out => words.push("out"),
                            wire::MemberLink::Up => {}
                        }
                        if row.paused && row.link() != wire::MemberLink::Out {
                            words.push("paused by its operator");
                        }
                        if words.is_empty() { shown(&row.name, 64) } else { format!("{} ({})", shown(&row.name, 64), words.join(", ")) }
                    })
                    .collect();
                let role = match (&standing, place.role) {
                    (Standing::Ended(_), Role::Leader) => "led",
                    (Standing::Ended(_), Role::Member) => "was a member of",
                    (_, Role::Leader) => "leads",
                    (_, Role::Member) => "is a member of",
                };
                let mut text = format!(
                    "This instance {role} epoch {} \"{}\". Goal: {}\nMembers: {}.\nSwarm turns here in the last hour: {used} of {bound}. The frame is at version {}.",
                    place.epoch,
                    shown(&epoch.name, 64),
                    shown(&epoch.goal, super::texts::GOAL_SHOWN),
                    members.join(", "),
                    view.frame.version
                );
                if let (Some(minutes), false) = (full, matches!(standing, Standing::Ended(_))) {
                    text.push_str(&format!(
                        "\nThe bound is reached: work that arrives waits, and the next swarm turn here runs in about {minutes} {}.",
                        if minutes == 1 { "minute" } else { "minutes" }
                    ));
                }
                if let Some((from, false)) = &taken {
                    text.push_str(&format!(
                        "\nThis instance took the epoch back from {} after its swarm directory was lost, and reads its own log back from the members: it writes nothing and runs no swarm turn until it has. /swarm dismiss puts it away.",
                        shown(from, 64)
                    ));
                }
                match &standing {
                    Standing::Paused(_, Pause::Epoch) => text.push_str("\nThe leader paused the epoch's work."),
                    Standing::Paused(_, Pause::Here) => text.push_str("\nThis instance's swarm turns are paused by its operator: /swarm resume takes them up again."),
                    Standing::Ended(_) => {
                        let how = match epoch.end() {
                            wire::Outcome::Satisfied => "its leader declared the goal satisfied",
                            wire::Outcome::Broken => "its leader declared it broken",
                            wire::Outcome::Voided => "an operator voided it",
                            wire::Outcome::Unspecified => "this instance is no member of it any more",
                        };
                        text.push_str(&format!("\nThe epoch is over: {how}."));
                        if !epoch.reason.is_empty() {
                            text.push_str(&format!(" {}", sentence(&shown(&epoch.reason, 400))));
                        }
                        text.push_str(" /swarm dismiss puts it away.");
                    }
                    _ => {}
                }
                if view.this.held {
                    text.push_str("\nThis instance leads and no majority of the members follows it: it writes nothing a leader alone may write until one does.");
                }
                text
            })
            .unwrap_or_default()
        }
    }
}

fn peers_text(deps: &Deps) -> String {
    let (known, unread) = match known::read(&deps.paths.known) {
        Ok(known) => (known, None),
        Err(why) => (Vec::new(), Some(why)),
    };
    let cards = deps.paths.cards();
    let found = deps.hub.with_view(|view| view.peers.clone()).unwrap_or_default();
    let mut text = String::new();
    if found.is_empty() {
        text.push_str(match deps.hub.standing() {
            Standing::Off(_) => "No instance is heard: the swarm is off on this one.",
            _ => "No other embraOS instance is heard on the network. An instance is heard while its swarm is switched on, on a network that carries multicast between the two; one that is not heard is invited by its address, or by its name under .local.",
        });
    } else {
        text.push_str("Heard on the network (what an instance says of itself is its claim until it is paired):");
        for peer in &found {
            let mut words: Vec<String> = Vec::new();
            // An epoch's machines all run one build: a machine heard on
            // another is named for no epoch formed here.
            if peer.other_build {
                words.push(format!("runs {}: named for no epoch here", embra_swarm::builds::said(&shown(&peer.build, embra_swarm::builds::BUILD_MAX_BYTES))));
            }
            if peer.open {
                words.push("takes an invitation now".to_string());
            }
            if peer.busy {
                words.push("in an epoch".to_string());
            }
            if peer.known {
                words.push("paired with this one before".to_string());
            } else if !peer.known_as.is_empty() {
                words.push(format!("paired with this one before as {}: its code is compared again", shown(&peer.known_as, 64)));
            }
            text.push_str(&format!(
                "\n- {}  {}  {}{}",
                shown(&peer.name, 64),
                short_id(&peer.id),
                address(peer.reach.as_ref(), &cards),
                if words.is_empty() { String::new() } else { format!("  ({})", words.join("; ")) }
            ));
        }
    }
    let unheard: Vec<&known::Known> = known.iter().filter(|known| !found.iter().any(|peer| hex::encode(&peer.id) == known.id)).collect();
    if !unheard.is_empty() {
        text.push_str("\nPaired with this instance before, and not heard now:");
        for known in unheard {
            text.push_str(&format!("\n- {}  {}", known.name, &known.id[..8]));
        }
    }
    if let Some(why) = unread {
        text.push_str(&format!("\nThe machines paired with this instance before are not listed: {}.", sentence(&why).trim_end_matches('.')));
    }
    text
}

fn charter_text(hub: &Hub) -> String {
    let Some((bytes, me)) = hub.with_view(|view| (view.charter.clone(), view.this.member)).filter(|(bytes, _)| !bytes.is_empty()) else {
        return "No charter is before this instance, and it is in no epoch.".to_string();
    };
    match CharterView::read(&bytes) {
        Ok(view) => {
            let names: Vec<String> = view.members.iter().map(|name| shown(name, 64)).collect();
            format!(
                "Epoch \"{}\" ({})\nGoal: {}\nLeader: {}\nMembers, in the order the lead passes in: {}\nBound: {} swarm turns an hour for each instance; work past it waits\nThis instance: {}\nCharter sha256: {}\n{}\n{}",
                whole(&view.name),
                view.epoch,
                whole(&view.goal),
                shown(view.name_of(view.leader()), 64),
                names.join(", "),
                view.bound,
                shown(view.name_of(me), 64),
                view.sha256,
                charter_build(&view.build),
                frame_lines(&view.frame)
            )
        }
        Err(why) => format!("The charter does not read: {}", sentence(&why)),
    }
}

/// The build a charter names, as `/swarm charter` says it: every member
/// runs it.
fn charter_build(build: &str) -> String {
    if build.is_empty() {
        "Build: none named (a release before builds were compared formed it: no machine that knows its own build takes it up)".to_string()
    } else {
        format!("Build: {}, which every member runs", shown(build, embra_swarm::builds::BUILD_MAX_BYTES))
    }
}

/// The order the lead passes in. An epoch that is formed, offered or
/// under way has its charter's; otherwise it is the order of the machines
/// named for the epoch formed next, after this instance.
fn order_text(hub: &Hub) -> String {
    let at_hand = matches!(hub.standing(), Standing::Forming | Standing::Invited | Standing::Running(_) | Standing::Paused(..));
    if at_hand {
        let Some(bytes) = hub.with_view(|view| view.charter.clone()).filter(|bytes| !bytes.is_empty()) else {
            return "No charter is written yet: the lead passes in the order of the charter, which is written once every machine is paired or out. /swarm shows where the forming stands.".to_string();
        };
        return match CharterView::read(&bytes) {
            Ok(view) => {
                let names: Vec<String> = view.order.iter().map(|member| shown(view.name_of(*member), 64)).collect();
                format!("By the charter of the epoch \"{}\" the lead passes in this order: {}.", shown(&view.name, 64), names.join(", "))
            }
            Err(why) => format!("The charter does not read: {}", sentence(&why)),
        };
    }
    let invites = hub.invites();
    if invites.is_empty() {
        "No machine is named for the epoch formed next. /swarm invite <machine>… names them, and the lead passes in the order they are named, after this instance.".to_string()
    } else {
        format!("The lead passes in this order after this instance: {}. /swarm order <machine>… puts them in another order.", invites.join(", "))
    }
}

/// A frame for the operator: its version, terms and kinds, one a line.
fn frame_lines(frame: &wire::Frame) -> String {
    let mut text = format!("Frame, version {}:", frame.version);
    if frame.terms.is_empty() && frame.kinds.is_empty() {
        text.push_str(" no shared term and no kind of message beyond the built-in ones.");
        return text;
    }
    for term in &frame.terms {
        text.push_str(&format!("\n- term {}: {}", whole(&term.term), whole(&term.meaning)));
    }
    for kind in &frame.kinds {
        text.push_str(&format!(
            "\n- kind {} (from {}; {}; at most {} bytes): {}",
            whole(&kind.name),
            if kind.may_send == wire::Sender::Leader as i32 { "the leader" } else { "anyone" },
            if kind.expects_answer { "answered" } else { "not answered" },
            kind.max_bytes,
            whole(&kind.meaning)
        ));
    }
    text
}

async fn settings_of(db: &WardsonDbClient) -> Result<crate::config::SystemConfig, Done> {
    crate::config::load_config(db).await.map_err(|e| unread(&e))
}

fn unread(why: &anyhow::Error) -> Done {
    Done::Said(Reply::refusal(format!("The stored configuration could not be read ({why}). Nothing changed.")))
}

/// Changes a setting of the swarm's where it is stored; `change` gives the
/// words for what holds from here on.
async fn set(db: &WardsonDbClient, change: impl FnOnce(&mut super::SwarmSettings) -> String) -> Done {
    use crate::config::UpdateError;
    match crate::config::update(db, |cfg| change(cfg.swarm.get_or_insert_with(Default::default))).await {
        Ok((_, words)) => said(words),
        Err(UpdateError::Read(e)) => unread(&e),
        Err(UpdateError::Write(e)) => Done::Said(Reply::refusal(format!("The setting could not be stored ({e}). Nothing changed."))),
    }
}

/// Asks the service one thing; its sentence is the answer.
pub(crate) async fn ask(hub: &Hub, form: &str, control: Control) -> Reply {
    let Some(link) = hub.link() else { return refusal(form, "the swarm service does not answer") };
    match link.control(wire::ControlRequest { control: Some(control) }).await {
        Ok(reply) if reply.ok && !reply.waits.is_empty() => {
            Reply::said(format!("{} {}", sentence(&reply.message), embra_tools_core::swarm_page::store_fault_word(&reply.waits)))
        }
        Ok(reply) if reply.ok => Reply::said(sentence(&reply.message)),
        Ok(reply) => refusal(form, reply.message),
        Err(why) => refusal(form, why),
    }
}

/// The epoch's ledger, shown, or a sealed one shared between two machines
/// that were paired: the service is asked, and its sentence is the
/// answer. A grant names its epoch among the ledgers this machine holds;
/// a fetch names one this machine does not hold yet, by its id whole.
async fn ledger_step(hub: &Hub, cards: &[Card], asked: super::command::Ledger) -> Reply {
    use super::command::Ledger;
    use super::ledger;
    use wire::ledger_ask::Ask;
    let form = match &asked {
        Ledger::Show => "ledger",
        Ledger::Grant { .. } => "ledger grant",
        Ledger::Fetch { .. } => "ledger fetch",
    };
    let Some(link) = hub.link() else { return refusal(form, "the swarm service does not answer") };
    let place = |at: &Option<String>| at.as_deref().map(|at| place_of(at, cards)).transpose();
    let ask = match asked {
        Ledger::Show => {
            return match ledger::ask(link.as_ref(), Ask::Status(true)).await {
                Ok(answer) => {
                    let in_an_epoch = matches!(hub.standing(), Standing::Running(_) | Standing::Paused(..) | Standing::Ended(_));
                    let view = in_an_epoch.then(|| hub.with_view(Clone::clone)).flatten();
                    Reply::said(ledger::status_text(&answer.status.unwrap_or_default(), view.as_ref()))
                }
                Err(why) => refusal(form, why),
            };
        }
        Ledger::Grant { machine, epoch, at } => {
            let at = match place(&at) {
                Ok(at) => at,
                Err(why) => return refusal(form, why),
            };
            let status = match ledger::ask(link.as_ref(), Ask::Status(true)).await {
                Ok(answer) => answer.status.unwrap_or_default(),
                Err(why) => return refusal(form, why),
            };
            let epoch_id = match epoch {
                Some(digits) => match ledger::named_among(&status.held, &digits) {
                    Ok(id) => id,
                    Err(why) => return refusal(form, why),
                },
                None if !status.epoch_id.is_empty() => status.epoch_id.clone(),
                None => return refusal(form, "this instance is in no epoch: name the epoch whose ledger is granted, by the first digits of its id (/swarm ledger lists the ledgers this machine holds)"),
            };
            Ask::Grant(wire::LedgerShare { epoch_id, machine, at })
        }
        Ledger::Fetch { machine, epoch, at } => {
            let at = match place(&at) {
                Ok(at) => at,
                Err(why) => return refusal(form, why),
            };
            let epoch_id = match hex::decode(epoch.trim()) {
                Ok(id) if id.len() == 16 => id,
                _ => return refusal(form, format!("a ledger is fetched by its epoch's id whole, thirty-two digits, as the granting machine's /swarm ledger shows it: \"{}\" is none", shown(&epoch, 40))),
            };
            Ask::Fetch(wire::LedgerShare { epoch_id, machine, at })
        }
    };
    match ledger::ask(link.as_ref(), ask).await {
        Ok(answer) => Reply::said(sentence(&answer.said)),
        Err(why) => refusal(form, why),
    }
}

/// How many machines are named for the epoch formed next, when each is
/// one that can be called: the error is the sentence `form` refuses with.
pub(crate) fn machines_named(hub: &Hub, paths: &Paths) -> Result<usize, String> {
    invited(hub, &paths.cards()).map(|whom| whom.len())
}

/// Resolves the machines named for an epoch against what is heard.
fn invited(hub: &Hub, cards: &[Card]) -> Result<Vec<wire::InviteWhom>, String> {
    let found = hub.with_view(|view| view.peers.clone()).unwrap_or_default();
    let mut whom = Vec::new();
    for name in hub.invites() {
        // A name under `.local` is the service's to ask for, on every card.
        if let Some(local) = local_name(&name) {
            whom.push(wire::InviteWhom { whom: Some(wire::invite_whom::Whom::Local(local)) });
            continue;
        }
        match place_of(&name, cards) {
            Ok(reach) => {
                whom.push(wire::InviteWhom { whom: Some(wire::invite_whom::Whom::Address(reach)) });
                continue;
            }
            // A card named after an address that is gone since.
            Err(why) if written_as_address(&name) => return Err(why),
            Err(_) => {}
        }
        // A whole id is the machine it is of, whatever any machine is called.
        if let Some(id) = whole_id(&name) {
            if !found.iter().any(|peer| peer.id == id) {
                return Err(format!("no instance heard on the network has the id {}…. /swarm peers lists the ones that are heard", name[..8].to_ascii_lowercase()));
            }
            whom.push(wire::InviteWhom { whom: Some(wire::invite_whom::Whom::Machine(id)) });
            continue;
        }
        let by_name: Vec<&wire::FoundPeer> = found.iter().filter(|peer| peer.name.eq_ignore_ascii_case(&name)).collect();
        let by_id: Vec<&wire::FoundPeer> = found.iter().filter(|peer| name.len() >= 6 && hex::encode(&peer.id).starts_with(&name.to_ascii_lowercase())).collect();
        let machine = match (by_name.as_slice(), by_id.as_slice()) {
            ([one], _) => one,
            ([], [one]) => one,
            ([], []) => return Err(format!("no instance heard on the network is called {name}. /swarm peers lists the ones that are; a machine that is not heard is named by its address, or by its name under .local")),
            _ => return Err(format!("several instances heard are called {name}. Name the one meant by the first digits of its id, which /swarm peers shows")),
        };
        whom.push(wire::InviteWhom { whom: Some(wire::invite_whom::Whom::Machine(machine.id.clone())) });
    }
    Ok(whom)
}

/// Forms the epoch at the service: the machines named are called. `frame`
/// is the one the intelligence drafted, when it drafted one.
pub(crate) async fn form(deps: &Deps<'_>, name: &str, goal: &str, bound: u32, frame: Option<wire::Frame>) -> Reply {
    let invite = match invited(deps.hub, &deps.paths.cards()) {
        Ok(invite) => invite,
        Err(why) => return Reply::refusal(format!("Not run: /swarm form. {}", sentence(&why))),
    };
    let count = invite.len();
    let control = Control::Form(wire::FormEpoch { name: name.to_string(), goal: goal.to_string(), bound, frame, invite });
    let reply = ask(deps.hub, "form", control).await;
    if reply.refused {
        return reply;
    }
    deps.hub.set_invites(Vec::new());
    Reply::said(format!(
        "The epoch \"{}\" is being formed: {count} {} called. A machine this one was not paired with before shows a six-digit code, and so does this one (/swarm): compare the two. /swarm shows where each machine stands.",
        shown(name, 64),
        if count == 1 { "machine is" } else { "machines are" }
    ))
}

/// Carries a planned step out. `form` is the command's word, for the
/// sentences. The second answer: whether an epoch that was over was put
/// away before the step, which the service took whatever became of the
/// step itself. The brain puts that epoch away on its side too, as it does
/// at the operator's own `/swarm dismiss`.
pub(crate) async fn carry_out(planned: Planned, form: &str, deps: &Deps<'_>) -> (Done, bool) {
    // An epoch that is over is put away before a new one is formed or an
    // invitation taken: the operator's word that it is done with.
    if planned.dismiss_first {
        let reply = ask(deps.hub, form, Control::Dismiss(true)).await;
        if reply.refused {
            return (Done::Said(reply), false);
        }
    }
    let dismissed = planned.dismiss_first;
    (step_out(planned, form, deps).await, dismissed)
}

/// The providers a charter's judge is named from.
fn judges() -> Vec<&'static str> {
    crate::provider::ProviderKind::ALL.iter().map(|kind| kind.as_str()).collect()
}

/// The step itself, after what comes before it.
async fn step_out(planned: Planned, form: &str, deps: &Deps<'_>) -> Done {
    let hub = deps.hub;
    match planned.step {
        Step::Show(Show::Standing) => said(standing_text(hub, &deps.paths.cards())),
        Step::Show(Show::Usage) => said(USAGE),
        Step::Show(Show::Peers) => said(peers_text(deps)),
        Step::Show(Show::Charter) => said(charter_text(hub)),
        Step::Show(Show::Frame) => match hub.with_view(|view| view.epoch.is_some().then(|| frame_lines(&view.frame))).flatten() {
            Some(lines) => said(lines),
            None => said("This instance is in no epoch: a frame is an epoch's. The frame an epoch starts with is in its charter (/swarm charter)."),
        },
        Step::Show(Show::Bound) => match settings_of(deps.db).await {
            Ok(cfg) => said(match cfg.swarm.and_then(|swarm| swarm.bound) {
                Some(bound) => format!(
                    "An epoch formed here bounds each instance to {bound} swarm {} an hour; work past the bound waits for the next free slot. /swarm bound <n> sets another number.",
                    if bound == 1 { "turn" } else { "turns" }
                ),
                None => "No bound is set. An epoch bounds the swarm turns each of its instances runs in an hour, and the number is yours to give: /swarm bound <n>. Nothing is formed here without it.".to_string(),
            }),
            Err(done) => done,
        },
        Step::Show(Show::Tools) => match settings_of(deps.db).await {
            Ok(cfg) => said(match cfg.swarm.unwrap_or_default().tool_policy() {
                ToolPolicy::All => "A swarm turn on this instance runs every tool, as your own turns do. /swarm tools read-only keeps a swarm turn from every tool that changes something.",
                ToolPolicy::ReadOnly => "A swarm turn on this instance runs no tool that changes something: it reads, and says in its answer what it would have changed. /swarm tools all lifts that.",
            }),
            Err(done) => done,
        },
        Step::Show(Show::Enrich) => match settings_of(deps.db).await {
            Ok(cfg) => said(if cfg.swarm.unwrap_or_default().enriches() {
                "A swarm turn on this instance is handed what its memory holds of the work's own text, as your own turns are: the nodes of the knowledge graph that the request (on the leader, what arrived) brings up, before the work. They reach another instance only where the intelligence writes them in a message or in the epoch's ledger. /swarm enrich off stops it."
            } else {
                "A swarm turn on this instance is handed none of its memory: the intelligence looks up what it wants with recall and the knowledge tools. /swarm enrich on hands it what its memory holds of the work's own text."
            }),
            Err(done) => done,
        },
        Step::Show(Show::Judge) => match settings_of(deps.db).await {
            Ok(cfg) => said(match cfg.swarm.and_then(|swarm| swarm.judge) {
                Some(judge) => format!("{judge} judges a charter against this instance's soul, whichever model leads. /swarm judge none leaves it to the active model again."),
                None => format!("The active model judges a charter against this instance's soul. /swarm judge <provider> names another, used whichever model leads: one of {}. The soul is then sent to that provider for the judgment. A small local model judges no better than it works: a stronger one can be named here.", judges().join(", ")),
            }),
            Err(done) => done,
        },
        Step::Show(Show::Roll) => match settings_of(deps.db).await {
            Ok(cfg) => {
                let configured = crate::grpc_service::leading_model_id(&cfg);
                let swarm = cfg.swarm.unwrap_or_default();
                said(match (swarm.roll, swarm.roll_auto) {
                    (Some(size), None) => format!(
                        "An epoch's session here goes on in a new one once it holds {size} {}, as /sessions counts them (a message and its answer are two): before the next swarm turn, the epoch goes on in a new session of its own. /swarm roll off ends that.",
                        if size == 1 { "turn" } else { "turns" }
                    ),
                    (size, Some(share)) => {
                        // Where the epoch's session stands, when this
                        // instance is seated in one and a request of it was
                        // read: as the runner measures it before a turn.
                        let now = match hub.seat() {
                            Some(seat) => {
                                let record = crate::sessions::SessionManager::new(deps.db.clone()).store().get_meta(&seat.session).await.ok().flatten();
                                let saved = record.and_then(|meta| meta.last_request);
                                crate::provider::context::fullness_before_a_turn(&seat.session, crate::provider::health::latest().as_ref(), configured.as_deref(), saved.as_ref())
                                    .map(|full| super::texts::session_now(&seat.session, &full, size.is_some()))
                            }
                            None => None,
                        };
                        match size {
                            None => format!("{} /swarm roll off ends that.{}", super::texts::rolls_at_share(share), now.unwrap_or_default()),
                            // Both are set: the session goes on at whichever comes first.
                            Some(size) => format!(
                                "{} {} Whichever comes first moves the session on. /swarm roll off ends both; to end one of the two, end both and set the other again.{}",
                                super::texts::rolls_at_size(size),
                                super::texts::rolls_at_share(share),
                                now.unwrap_or_default()
                            ),
                        }
                    }
                    (None, None) => "No size is set: an epoch's session here goes on in a new one when the model says it no longer fits its context window. /swarm roll <turns> sets a size, as /sessions counts turns (a message and its answer are two); /swarm roll auto moves it on by how full the model's context window is. Both may be set: the session then goes on at whichever comes first.".to_string(),
                })
            }
            Err(done) => done,
        },
        Step::Show(Show::Invites) | Step::Invites(Invites::List) => {
            let invites = hub.invites();
            said(if invites.is_empty() {
                "No machine is named for the epoch formed next. /swarm invite <machine>… names them, by the name /swarm peers shows, by its address or by its name under .local.".to_string()
            } else {
                format!("Named for the epoch formed next, in the order the lead passes in after this instance: {}. /swarm invite clear forgets them.", invites.join(", "))
            })
        }
        Step::Show(Show::Order) => said(order_text(hub)),
        Step::Say(text) => said(text),
        Step::Ledger(asked) => Done::Said(ledger_step(hub, &deps.paths.cards(), asked).await),
        Step::Forget(machine) => match known::forget(&deps.paths.known, &machine) {
            Ok(gone) => {
                hub.known_moved();
                said(format!(
                    "{} ({}) is no longer a machine this instance was paired with. An invitation between the two needs a pairing code again, and one of that machine's is taken only while this instance is open (/swarm open).",
                    gone.name,
                    &gone.id[..8]
                ))
            }
            Err(why) => not_run("forget", why),
        },
        Step::Switch(on) => {
            let switch = if on { embra_boot::swarm::Switch::On } else { embra_boot::swarm::Switch::Off };
            let was = embra_boot::swarm::read_settings(&deps.paths.settings).ok();
            if let Err(e) = embra_boot::swarm::write_settings(&deps.paths.settings, switch) {
                return Done::Said(Reply::refusal(format!("The setting could not be written to {} ({e}). Nothing changed.", deps.paths.settings.display())));
            }
            let kernel_line = matches!(hub.standing(), Standing::Off(Off::KernelLine));
            let mdns = embra_boot::net_settings::read(&deps.paths.network).map(|(network, _)| network.mdns);
            said(match (on, was == Some(switch)) {
                (true, _) if kernel_line => "embraOS-Epoch-Swarm (experimental) is switched on in the settings, and off on the kernel line for this boot (embra.swarm=0): its service runs from a boot without that knob.",
                (true, true) => "embraOS-Epoch-Swarm (experimental) is on already: /swarm shows where it stands.",
                (true, false) => "embraOS-Epoch-Swarm (experimental) is switched on. Its service starts within a few seconds: other embraOS instances on the network can then find this one, and until you open it (/swarm open) or invite them (/swarm form) only a machine it was paired with before under the same name can invite it. /swarm shows where it stands.",
                (false, true) => "embraOS-Epoch-Swarm (experimental) is off already.",
                (false, false) => match mdns {
                    Ok(true) => "embraOS-Epoch-Swarm (experimental) is switched off. Within a few seconds its links and its bus close, and nothing of the swarm listens on the network; its service goes on answering for mDNS, which is on (/network mdns off ends that).",
                    Ok(false) => "embraOS-Epoch-Swarm (experimental) is switched off. Its service stops within a few seconds, and nothing of it listens on the network.",
                    Err(_) => "embraOS-Epoch-Swarm (experimental) is switched off. Within a few seconds its links and its bus close, and nothing of the swarm listens on the network. The network's settings could not be read (/network says why): where mDNS is on, the service goes on answering for it.",
                },
            })
        }
        Step::SetBound(bound) => {
            let in_epoch = hub.standing().place().is_some();
            set(deps.db, |swarm| {
                swarm.bound = Some(bound);
                format!(
                    "An epoch formed here bounds each instance to {bound} swarm {} an hour.{}",
                    if bound == 1 { "turn" } else { "turns" },
                    if in_epoch { " The epoch this instance is in keeps the bound of its own charter." } else { "" }
                )
            })
            .await
        }
        Step::SetTools(policy) => {
            set(deps.db, |swarm| {
                swarm.tools = Some(policy);
                match policy {
                    ToolPolicy::ReadOnly => "From its next swarm turn on, a swarm turn on this instance runs no tool that changes something.".to_string(),
                    ToolPolicy::All => "From its next swarm turn on, a swarm turn on this instance runs every tool.".to_string(),
                }
            })
            .await
        }
        Step::SetEnrich(on) => {
            set(deps.db, |swarm| {
                swarm.enrich = Some(on);
                if on {
                    "From its next swarm turn on, a swarm turn on this instance is handed what its memory holds of the work's own text.".to_string()
                } else {
                    "From its next swarm turn on, a swarm turn on this instance is handed none of its memory: the intelligence looks up what it wants itself.".to_string()
                }
            })
            .await
        }
        Step::SetJudge(judge) => {
            if let Some(name) = &judge
                && !judges().contains(&name.as_str())
            {
                return not_run("judge", format!("a judge is one of {}, and {} is none of them", judges().join(", "), shown(name, 40)));
            }
            set(deps.db, |swarm| {
                swarm.judge.clone_from(&judge);
                match judge {
                    Some(name) => format!("{name} judges a charter from now on, whichever model leads: this instance's soul is sent to it for that judgment."),
                    None => "The active model judges a charter from now on.".to_string(),
                }
            })
            .await
        }
        Step::RollNow(paused) => {
            deps.hub.ask_roll();
            said(super::texts::roll_asked(paused).to_string())
        }
        Step::SetRoll(size) => {
            set(deps.db, |swarm| {
                // A size stands beside a share that is set, and `off` ends both.
                swarm.roll = size;
                let share = if size.is_some() { swarm.roll_auto } else { swarm.roll_auto.take() };
                match (size, share) {
                    (Some(size), None) => super::texts::rolls_at_size(size),
                    (Some(size), Some(share)) => format!(
                        "{} The share of the model's context window ({share}%, /swarm roll auto) stays set: the session goes on at whichever comes first.",
                        super::texts::rolls_at_size(size)
                    ),
                    (None, None) => "No size is set: an epoch's session here goes on in a new one when the model says it no longer fits its context window.".to_string(),
                    (None, Some(_)) => "No size and no share of the model's context window is set any more: an epoch's session here goes on in a new one when the model says it no longer fits its context window.".to_string(),
                }
            })
            .await
        }
        Step::SetRollAuto(share) => {
            set(deps.db, |swarm| {
                // A share stands beside a size that is set.
                swarm.roll_auto = Some(share);
                let beside = match swarm.roll {
                    Some(1) => " The size of 1 turn stays set: the session goes on at whichever comes first.".to_string(),
                    Some(size) => format!(" The size of {size} turns stays set: the session goes on at whichever comes first."),
                    None => String::new(),
                };
                format!("{}{beside}", super::texts::rolls_at_share(share))
            })
            .await
        }
        Step::Invites(Invites::Clear) => {
            hub.set_invites(Vec::new());
            said("No machine is named for the epoch formed next.")
        }
        Step::Invites(Invites::Add(names)) => {
            let mut invites = hub.invites();
            let cards = deps.paths.cards();
            for name in names {
                if let Err(why) = invite_word(&name, &cards) {
                    return not_run("invite", why);
                }
                if invites.iter().any(|held| held.eq_ignore_ascii_case(&name)) {
                    return not_run("invite", format!("a machine is named once, and {name} is named already"));
                }
                invites.push(name);
            }
            if invites.len() >= embra_swarm::MAX_MEMBERS {
                return not_run("invite", format!("an epoch has {} members at most, this instance among them", embra_swarm::MAX_MEMBERS));
            }
            let text = format!("Named for the epoch formed next, in the order the lead passes in after this instance: {}. /swarm form <name> <goal> forms it.", invites.join(", "));
            hub.set_invites(invites);
            said(text)
        }
        Step::Order(names) => {
            // The same machines, each once, by the names they were named
            // with: the order is all that changes.
            let invites = hub.invites();
            if invites.is_empty() {
                return not_run("order", "no machine is named for the epoch formed next: /swarm invite <machine>… names them, in the order the lead passes in");
            }
            let mut ordered: Vec<String> = Vec::with_capacity(invites.len());
            for name in &names {
                let Some(held) = invites.iter().find(|held| held.eq_ignore_ascii_case(name)) else {
                    return not_run("order", format!("no machine called {} is named for the epoch formed next; the machines named are {}", shown(name, 64), invites.join(", ")));
                };
                if ordered.contains(held) {
                    return not_run("order", format!("a machine is named once in the order, and {} is named twice", shown(name, 64)));
                }
                ordered.push(held.clone());
            }
            let left_out: Vec<&str> = invites.iter().filter(|held| !ordered.contains(held)).map(String::as_str).collect();
            if !left_out.is_empty() {
                return not_run("order", format!("the order names every machine named for the epoch formed next, each once, and it leaves out {}", left_out.join(", ")));
            }
            let text = format!("The lead passes in this order after this instance: {}. /swarm form <name> <goal> forms it.", ordered.join(", "));
            hub.set_invites(ordered);
            said(text)
        }
        Step::Form { name, goal, bound } => Done::Form { name, goal, bound },
        Step::Accept(how) => Done::Accept(how),
        Step::Ask(control) => Done::Said(ask(hub, form, control).await),
        Step::Code { same, machine } => {
            let waiting: Vec<wire::InvitationRow> = hub.with_view(|view| view.invitations.iter().filter(|row| row.asks_code).cloned().collect()).unwrap_or_default();
            let row = match (&machine, waiting.as_slice()) {
                (_, []) => return not_run("code", "no code waits to be compared here"),
                (None, [one]) => one.clone(),
                (None, _) => {
                    let names: Vec<String> = waiting.iter().map(|row| shown(&row.name, 64)).collect();
                    return not_run("code", format!("codes wait for {}: name the machine, /swarm code confirm <machine>", names.join(", ")));
                }
                (Some(name), rows) => {
                    // A whole id is the machine it is of, whatever any machine is called.
                    let row = match whole_id(name) {
                        Some(id) => rows.iter().find(|row| row.peer == id),
                        None => rows.iter().find(|row| row.name.eq_ignore_ascii_case(name) || (name.len() >= 6 && hex::encode(&row.peer).starts_with(&name.to_ascii_lowercase()))),
                    };
                    match row {
                        Some(row) => row.clone(),
                        None => return not_run("code", format!("no code waits to be compared with {}", shown(name, 64))),
                    }
                }
            };
            Done::Said(ask(hub, "code", Control::Confirm(wire::ConfirmCode { peer: row.peer, same })).await)
        }
        Step::Expel { member, reason } => {
            let found = hub.with_view(|view| (view.member_named(&member), view.me(), view.names()));
            match found {
                Some((Some(number), me, _)) if number != me => Done::Said(ask(hub, "expel", Control::Expel(wire::ExpelMember { member: number, reason })).await),
                Some((Some(_), _, _)) => not_run("expel", "the leader does not remove itself: /swarm void confirm ends the epoch"),
                Some((None, _, names)) => not_run("expel", format!("no member of the epoch is called {}. Its members are {}", shown(&member, 64), names.join(", "))),
                None => not_run("expel", "the swarm service does not answer"),
            }
        }
        Step::PauseHere(paused) => Done::Pause(paused),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::command::{Facts, parse, plan};
    use crate::swarm::hub::test_support::{FakeLink, event, hub_in_epoch};
    use crate::swarm::view::test_support::running;
    use crate::swarm::SwarmSettings;
    use std::sync::Arc;
    use wire::watch_event::Change;

    struct Rig {
        dir: PathBuf,
        paths: Paths,
        db: WardsonDbClient,
        _server: wiremock::MockServer,
    }

    impl Rig {
        async fn new(tag: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("embra-brain-swarm-act-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let server = wiremock::MockServer::start().await;
            Rig { paths: Paths { settings: dir.join("state/swarm/settings"), known: dir.join("state/swarm/known"), net: dir.join("sys/class/net"), network: dir.join("state/network/settings") }, db: WardsonDbClient::from_url(&server.uri()), dir, _server: server }
        }

        /// Runs `/swarm <line>` on `hub` as an instance whose soul is
        /// sealed, with these settings.
        async fn run_with(&self, hub: &Hub, line: &str, settings: &SwarmSettings) -> Done {
            let action = parse(line).unwrap_or_else(|why| panic!("/swarm {line}: {}", why.0));
            let standing = hub.standing();
            let invites = hub.invites();
            let lost = hub.lost();
            let facts = Facts { standing: &standing, sealed: true, paused_here: hub.paused_here(), settings, invites: &invites, kept: None, lost: lost.as_deref(), reading: hub.reading(), held_apart: hub.held_apart().is_some() };
            match plan(&action, &facts) {
                Ok(planned) => carry_out(planned, action.word(), &Deps { hub, db: &self.db, paths: &self.paths }).await.0,
                Err(reply) => Done::Said(reply),
            }
        }

        async fn run(&self, hub: &Hub, line: &str) -> Reply {
            match self.run_with(hub, line, &SwarmSettings { bound: Some(20), ..Default::default() }).await {
                Done::Said(reply) => reply,
                other => panic!("/swarm {line}: {other:?}"),
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn idle_hub() -> (Arc<Hub>, Arc<FakeLink>) {
        let hub = Hub::new();
        let link = FakeLink::new(0);
        hub.up(link.clone());
        let this = wire::ThisMachine { id: vec![1; 32], name: "atlas".into(), build: BUILD.into(), ..Default::default() };
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(wire::Snapshot { seq: 1, phase: wire::Phase::Idle as i32, this: Some(this), can: vec!["form".into(), "open".into()], ..Default::default() })) });
        (hub, link)
    }

    /// The build the tests' instance runs: made up.
    const BUILD: &str = "0.36.0-phase2 0a1b2c3d4e";

    /// An epoch's machines all run one build (`embra_swarm::builds`):
    /// `/swarm` says this instance's, `/swarm peers` marks a machine heard
    /// on another as named for no epoch here, and an epoch the service holds
    /// apart (it was formed under another build) is said in the service's
    /// words, with `/swarm dismiss` putting it away. An instance whose
    /// service knows no build says so.
    #[tokio::test]
    async fn this_instances_build_is_said_and_a_machine_of_another_is_marked() {
        let rig = Rig::new("builds").await;
        let (hub, link) = idle_hub();
        let later = wire::FoundPeer { build: "0.37.0-phase2 ffffffffff".into(), other_build: true, ..peer(10, "cirrus", 14) };
        let same = wire::FoundPeer { build: BUILD.into(), ..peer(7, "boreas", 11) };
        for (seq, found) in [(2, same), (3, later)] {
            hub.told(event(seq, Change::Peer(found)));
        }
        let idle = rig.run(&hub, "").await.text;
        assert!(idle.contains(&format!("is in no epoch. It runs build {BUILD}: an epoch's machines all run one build. 2 other instances")), "{idle}");
        let peers = rig.run(&hub, "peers").await.text;
        assert!(peers.contains("\n- cirrus  0a0a0a0a  192.0.2.14  (runs build 0.37.0-phase2 ffffffffff: named for no epoch here; takes an invitation now)"), "{peers}");
        assert!(peers.contains("\n- boreas  07070707  192.0.2.11  (takes an invitation now)"), "a machine of this build is not marked: {peers}");
        // One that was paired and calls itself something else now is no machine this one knows by that name.
        hub.told(event(4, Change::Peer(wire::FoundPeer { known_as: "delos".into(), build: BUILD.into(), ..peer(11, "dione", 15) })));
        let peers = rig.run(&hub, "peers").await.text;
        assert!(peers.contains("\n- dione  0b0b0b0b  192.0.2.15  (takes an invitation now; paired with this one before as delos: its code is compared again)"), "{peers}");

        let held = embra_swarm::builds::held_apart(BUILD, "0.37.0-phase2 ffffffffff");
        let this = wire::ThisMachine { id: vec![1; 32], name: "atlas".into(), build: "0.37.0-phase2 ffffffffff".into(), not_taken_up: held.clone(), ..Default::default() };
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(wire::Snapshot { seq: 9, phase: wire::Phase::Idle as i32, this: Some(this), ..Default::default() })) });
        let idle = rig.run(&hub, "").await.text;
        assert!(idle.ends_with(&format!("\n{held}")), "{idle}");
        rig.run(&hub, "dismiss").await;
        let controls = link.controls.lock().unwrap().clone();
        assert!(controls.iter().any(|asked| asked.control == Some(Control::Dismiss(true))), "{controls:?}");

        let this = wire::ThisMachine { id: vec![1; 32], name: "atlas".into(), ..Default::default() };
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(wire::Snapshot { seq: 10, phase: wire::Phase::Idle as i32, this: Some(this), ..Default::default() })) });
        assert!(rig.run(&hub, "").await.text.contains("It does not know its own build (its release stamp did not read): it forms and joins no epoch."));
        assert_eq!(embra_tools_core::swarm::BUILD_MAX, embra_swarm::builds::BUILD_MAX_BYTES, "the page holds a build to the protocol's own bound");
    }

    /// A service that cannot store what it is handed (DATA under its
    /// reserve) is said by `/swarm`, whatever the swarm stands at, for as
    /// long as the service says it: what this instance writes waits here,
    /// and nothing but the service's log said so.
    #[tokio::test]
    async fn a_service_that_stores_nothing_is_said_wherever_the_swarm_stands() {
        let rig = Rig::new("store-fault").await;
        let (hub, _link) = idle_hub();
        let says = |seq: u64, phase: wire::Phase, why: &str| {
            let this = wire::ThisMachine { id: vec![1; 32], name: "atlas".into(), build: BUILD.into(), store_fault: why.into(), ..Default::default() };
            event(seq, Change::Epoch(wire::EpochChange { phase: phase as i32, this: Some(this), epoch: None, charter: Vec::new(), note: String::new() }))
        };
        let word = "\nThe swarm service cannot store what it is handed now: DATA has less than 256 MiB free, and no entry is stored until it has more. What this instance writes goes to the other members once it is on the disk, and waits here until then.";
        assert!(!rig.run(&hub, "").await.text.contains("cannot store"));
        for (seq, phase) in [(20, wire::Phase::Idle), (21, wire::Phase::Forming)] {
            hub.told(says(seq, phase, "DATA has less than 256 MiB free, and no entry is stored until it has more"));
            let said = rig.run(&hub, "").await.text;
            assert!(said.ends_with(word), "{phase:?}: {said}");
        }
        hub.told(says(22, wire::Phase::Idle, ""));
        assert!(!rig.run(&hub, "").await.text.contains("cannot store"));
    }

    fn peer(id: u8, name: &str, last: u8) -> wire::FoundPeer {
        wire::FoundPeer { id: vec![id; 32], name: name.into(), reach: Some(wire::Endpoint { ip: vec![192, 0, 2, last], scope: 0, port: 3347 }), open: true, ..Default::default() }
    }

    /// The operator takes a machine off the ones this instance was paired
    /// with (#81): it is on the list no more, and the link is told to hand
    /// the service the list again. A machine that is on no list is said to
    /// be none, and nothing is handed over.
    #[tokio::test]
    async fn a_paired_machine_is_forgotten_and_the_service_is_handed_the_list_again() {
        let rig = Rig::new("forget").await;
        let (hub, link) = idle_hub();
        for (id, name) in [(7, "boreas"), (9, "cirrus")] {
            known::keep(&rig.paths.known, &wire::PairedMachine { id: vec![id; 32], name: name.into(), ca_certificate: vec![id] }).unwrap();
        }
        let none = rig.run(&hub, "forget atlas").await;
        assert_eq!((none.refused, none.text.as_str()), (true, "Not run: /swarm forget. This instance was paired with no machine named atlas."));
        assert_eq!(hub.known_changed(), 0);
        let gone = rig.run(&hub, "forget boreas").await;
        assert_eq!(
            (gone.refused, gone.text.as_str()),
            (false, "boreas (07070707) is no longer a machine this instance was paired with. An invitation between the two needs a pairing code again, and one of that machine's is taken only while this instance is open (/swarm open).")
        );
        assert_eq!(hub.known_changed(), 1);
        let peers = rig.run(&hub, "peers").await.text;
        assert!(peers.ends_with("Paired with this instance before, and not heard now:\n- cirrus  09090909"), "{peers}");
        assert!(link.controls.lock().unwrap().is_empty(), "the list goes with the greeting, and the service is asked nothing");
        // An instance whose swarm is off forgets one too: the list is the brain's.
        let off = Hub::new();
        assert!(!rig.run(&off, "forget cirrus").await.refused);
    }

    /// A name under `.local` is a machine named for an invitation: kept as
    /// it is typed, and handed to the service in lower case as that name,
    /// which the service asks for on every card when the epoch is formed. A
    /// word with a dot that is no such name is read as an address.
    #[tokio::test]
    async fn a_local_name_is_a_machine_named_for_an_invitation() {
        let rig = Rig::new("local").await;
        let (hub, link) = idle_hub();
        let named = rig.run(&hub, "invite Orrery.local 192.0.2.20").await;
        assert_eq!(named.text, "Named for the epoch formed next, in the order the lead passes in after this instance: Orrery.local, 192.0.2.20. /swarm form <name> <goal> forms it.");
        let Done::Form { name, goal, bound } = rig.run_with(&hub, "form survey Map the three archives.", &SwarmSettings { bound: Some(20), ..Default::default() }).await else { panic!("the plan hands the forming back") };
        let deps = Deps { hub: &hub, db: &rig.db, paths: &rig.paths };
        let formed = form(&deps, &name, &goal, bound, None).await;
        assert!(!formed.refused, "{}", formed.text);
        let Some(Control::Form(sent)) = link.controls.lock().unwrap().last().and_then(|request| request.control.clone()) else { panic!("the epoch was formed") };
        assert_eq!(
            sent.invite.iter().map(|whom| whom.whom.clone().unwrap()).collect::<Vec<_>>(),
            [wire::invite_whom::Whom::Local("orrery.local".into()), wire::invite_whom::Whom::Address(wire::Endpoint { ip: vec![192, 0, 2, 20], scope: 0, port: 3347 })]
        );
        let refused = rig.run(&hub, "invite orrery.lan").await;
        assert!(refused.refused && refused.text.starts_with("Not run: /swarm invite."), "{}", refused.text);
        assert!(hub.invites().is_empty());
    }

    /// The switch is the operator's record on STATE, which embrad follows:
    /// on and off write it, say what follows, and say so when nothing
    /// changed.
    #[tokio::test]
    async fn the_switch_is_written_to_state_and_says_what_follows() {
        let rig = Rig::new("switch").await;
        let hub = Hub::new();
        hub.set_status(Some(embra_boot::swarm::Status::of(embra_boot::swarm::ServiceState::Off)));
        assert!(rig.run(&hub, "").await.text.starts_with("embraOS-Epoch-Swarm (experimental) is off on this instance. /swarm on switches it on"));
        let on = rig.run(&hub, "on").await;
        assert!(!on.refused && on.text.starts_with("embraOS-Epoch-Swarm (experimental) is switched on. Its service starts within a few seconds"), "{}", on.text);
        // As the lobby takes an invitation: from a machine it was paired
        // with, under its name, at any time, from another only while its
        // operator opened it.
        assert!(on.text.contains("until you open it (/swarm open) or invite them (/swarm form) only a machine it was paired with before under the same name can invite it."), "{}", on.text);
        assert_eq!(embra_boot::swarm::read_settings(&rig.paths.settings), Ok(embra_boot::swarm::Switch::On));
        assert_eq!(rig.run(&hub, "on").await.text, "embraOS-Epoch-Swarm (experimental) is on already: /swarm shows where it stands.");
        let off = rig.run(&hub, "off").await;
        assert!(off.text.starts_with("embraOS-Epoch-Swarm (experimental) is switched off. Its service stops within a few seconds"), "{}", off.text);
        assert_eq!(embra_boot::swarm::read_settings(&rig.paths.settings), Ok(embra_boot::swarm::Switch::Off));
        assert_eq!(rig.run(&hub, "off").await.text, "embraOS-Epoch-Swarm (experimental) is off already.");
        // While mDNS is on, the service goes on for it.
        std::fs::create_dir_all(rig.paths.network.parent().unwrap()).unwrap();
        std::fs::write(&rig.paths.network, embra_boot::net_settings::Settings { mdns: true, ..Default::default() }.to_text()).unwrap();
        rig.run(&hub, "on").await;
        let off = rig.run(&hub, "off").await;
        assert!(off.text.contains("Within a few seconds its links and its bus close") && off.text.contains("its service goes on answering for mDNS"), "{}", off.text);
        assert!(!off.text.contains("Its service stops"), "{}", off.text);
        // Settings that cannot be read do not say that it is off.
        std::fs::remove_file(&rig.paths.network).unwrap();
        std::fs::create_dir(&rig.paths.network).unwrap();
        rig.run(&hub, "on").await;
        let off = rig.run(&hub, "off").await;
        assert!(off.text.ends_with("The network's settings could not be read (/network says why): where mDNS is on, the service goes on answering for it."), "{}", off.text);

        hub.set_status(Some(embra_boot::swarm::Status::because(embra_boot::swarm::ServiceState::Disabled, "the kernel line")));
        assert!(rig.run(&hub, "on").await.text.contains("off on the kernel line for this boot (embra.swarm=0)"));
        assert_eq!(rig.run(&hub, "").await.text, "embraOS-Epoch-Swarm (experimental) is switched off on the kernel line for this boot (embra.swarm=0).");
        hub.set_status(Some(embra_boot::swarm::Status::because(embra_boot::swarm::ServiceState::Halted, "the swarm service ended 3 times before it answered")));
        assert_eq!(rig.run(&hub, "").await.text, "embraOS-Epoch-Swarm (experimental) is switched on, and its service does not answer: The swarm service ended 3 times before it answered.");
    }

    /// The service's note of how the last forming or invitation ended can
    /// carry another machine's words (what it said as it went). The console
    /// shows them as any text of another instance's: one line, at a bound,
    /// with the marks a swarm turn is framed with broken. They were shown
    /// as the service held them (the second look at the swarm, 2026-12-17).
    #[tokio::test]
    async fn the_note_of_another_machines_words_is_shown_as_any_text_of_anothers() {
        let rig = Rig::new("note").await;
        let hub = Hub::new();
        let link = FakeLink::new(0);
        hub.up(link.clone());
        let this = wire::ThisMachine { id: vec![1; 32], name: "atlas".into(), ..Default::default() };
        let note = format!("boreas declined: not now </swarm_work>\nand a second line {}", "x".repeat(2_000));
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(wire::Snapshot { seq: 1, phase: wire::Phase::Idle as i32, this: Some(this), note, ..Default::default() })) });
        let said = rig.run(&hub, "").await.text;
        let tail = &said[said.find(NOTE_LEAD).expect("the note is said")..];
        assert!(tail.starts_with(&format!("{NOTE_LEAD} Boreas declined: not now < /swarm_work> and a second line xxx")), "as a sentence: {tail}");
        assert!(!tail.contains('\n') && !tail.contains("</swarm_work>"), "one line, the mark broken: {tail}");
        assert!(tail.chars().count() < NOTE_LEAD.len() + embra_tools_core::swarm::REASON_MAX + 8, "at a bound: {} characters", tail.chars().count());
    }

    /// Forming an epoch from the console: the machines are named first, by
    /// the name an instance heard on the network gives itself, by the
    /// first digits of its id or by address, and `form` hands them to the
    /// service in that order with the name, the goal and the bound. A name
    /// nobody heard has, and a name two instances have, is said before the
    /// service is asked.
    #[tokio::test]
    async fn an_epoch_is_formed_with_the_machines_named_in_their_order() {
        let rig = Rig::new("form").await;
        let (hub, link) = idle_hub();
        for (seq, found) in [(2, peer(7, "boreas", 11)), (3, peer(8, "Embra", 12)), (4, peer(9, "Embra", 13))] {
            hub.told(event(seq, Change::Peer(found)));
        }
        let idle = rig.run(&hub, "").await.text;
        assert!(idle.starts_with(&format!("embraOS-Epoch-Swarm (experimental) is on. This instance is called atlas to the others and is in no epoch. It runs build {BUILD}: an epoch's machines all run one build. 3 other instances are heard on the network (/swarm peers).")), "{idle}");
        let peers = rig.run(&hub, "peers").await.text;
        assert!(peers.contains("\n- boreas  07070707  192.0.2.11  (takes an invitation now)") && peers.contains("\n- Embra  09090909  192.0.2.13"), "{peers}");

        assert_eq!(rig.run(&hub, "invite").await.text, "No machine is named for the epoch formed next. /swarm invite <machine>… names them, by the name /swarm peers shows, by its address or by its name under .local.");
        let named = rig.run(&hub, "invite boreas 192.0.2.20:3447").await;
        assert_eq!(named.text, "Named for the epoch formed next, in the order the lead passes in after this instance: boreas, 192.0.2.20:3447. /swarm form <name> <goal> forms it.");
        assert_eq!(rig.run(&hub, "invite BOREAS").await.text, "Not run: /swarm invite. A machine is named once, and BOREAS is named already.");
        assert_eq!(
            rig.run(&hub, "invite two^words").await.text,
            "Not run: /swarm invite. A machine is named as /swarm peers shows it, by its address, like 192.0.2.17, 192.0.2.17:3400 or fe80::1%eth1, or by its name under .local, like orrery.local: two^words is none of them."
        );
        rig.run(&hub, "invite 090909").await;

        let Done::Form { name, goal, bound } = rig.run_with(&hub, "form survey Map the three archives.", &SwarmSettings { bound: Some(20), ..Default::default() }).await else { panic!("the plan hands the forming back") };
        let deps = Deps { hub: &hub, db: &rig.db, paths: &rig.paths };
        let formed = form(&deps, &name, &goal, bound, None).await;
        assert!(!formed.refused && formed.text.starts_with("The epoch \"survey\" is being formed: 3 machines are called."), "{}", formed.text);
        let controls = link.controls.lock().unwrap().clone();
        let Some(Control::Form(sent)) = controls[0].control.clone() else { panic!("{controls:?}") };
        assert_eq!((sent.name.as_str(), sent.goal.as_str(), sent.bound, sent.frame), ("survey", "Map the three archives.", 20, None));
        assert_eq!(
            sent.invite.iter().map(|whom| whom.whom.clone().unwrap()).collect::<Vec<_>>(),
            [
                wire::invite_whom::Whom::Machine(vec![7; 32]),
                wire::invite_whom::Whom::Address(wire::Endpoint { ip: vec![192, 0, 2, 20], scope: 0, port: 3447 }),
                wire::invite_whom::Whom::Machine(vec![9; 32]),
            ]
        );
        assert!(hub.invites().is_empty(), "the machines named went with the epoch that was formed");

        // A machine's whole id, as the swarm page names one, is that machine: also while another machine
        // calls itself by digits of that id, which a name may be, or claims the whole of it as its name,
        // which no name the service admits is long enough for.
        let digits = "09".repeat(16);
        hub.told(event(5, Change::Peer(peer(6, &digits, 14))));
        let whole = "09".repeat(32);
        hub.told(event(6, Change::Peer(peer(5, &whole, 15))));
        assert!(!rig.run(&hub, &format!("invite {whole} {}", "07".repeat(32).to_uppercase())).await.refused);
        assert!(!form(&deps, "survey", "g", 20, None).await.refused);
        let Some(Control::Form(sent)) = link.controls.lock().unwrap().last().and_then(|request| request.control.clone()) else { panic!("the epoch was formed") };
        assert_eq!(sent.invite.iter().map(|whom| whom.whom.clone().unwrap()).collect::<Vec<_>>(), [wire::invite_whom::Whom::Machine(vec![9; 32]), wire::invite_whom::Whom::Machine(vec![7; 32])]);
        // The same digits as a name are the machine that is called so.
        rig.run(&hub, &format!("invite {digits}")).await;
        assert!(!form(&deps, "survey", "g", 20, None).await.refused);
        let Some(Control::Form(sent)) = link.controls.lock().unwrap().last().and_then(|request| request.control.clone()) else { panic!("the epoch was formed") };
        assert_eq!(sent.invite[0].whom, Some(wire::invite_whom::Whom::Machine(vec![6; 32])));
        // A whole id that no machine heard has, and a word of its length that is no id.
        let asked = link.controls.lock().unwrap().len();
        rig.run(&hub, &format!("invite {}", "0a".repeat(32))).await;
        assert_eq!(form(&deps, "survey", "g", 20, None).await.text, "Not run: /swarm form. No instance heard on the network has the id 0a0a0a0a…. /swarm peers lists the ones that are heard.");
        rig.run(&hub, "invite clear").await;
        assert!(rig.run(&hub, &format!("invite {}", "zz".repeat(32))).await.text.starts_with("Not run: /swarm invite. A machine is named as /swarm peers shows it"));
        assert_eq!(link.controls.lock().unwrap().len(), asked);

        // A name nobody heard has, and one that two have.
        rig.run(&hub, "invite zephyr").await;
        assert_eq!(form(&deps, "survey", "g", 20, None).await.text, "Not run: /swarm form. No instance heard on the network is called zephyr. /swarm peers lists the ones that are; a machine that is not heard is named by its address, or by its name under .local.");
        rig.run(&hub, "invite clear").await;
        rig.run(&hub, "invite embra").await;
        assert_eq!(form(&deps, "survey", "g", 20, None).await.text, "Not run: /swarm form. Several instances heard are called embra. Name the one meant by the first digits of its id, which /swarm peers shows.");
        assert_eq!(link.controls.lock().unwrap().len(), asked, "the service was not asked for an epoch that cannot be formed");
        // What the service refuses is the service's sentence.
        rig.run(&hub, "invite clear").await;
        rig.run(&hub, "invite boreas").await;
        *link.refuse.lock().unwrap() = Some("a machine that was named is not heard on the network any more".into());
        let drafted = wire::Frame { terms: vec![wire::FrameTerm { term: "K7".into(), meaning: "The seventh archive.".into(), by: 0 }], ..Default::default() };
        assert_eq!(form(&deps, "survey", "g", 20, Some(drafted.clone())).await.text, "Not run: /swarm form. A machine that was named is not heard on the network any more.");
        assert_eq!(hub.invites(), ["boreas"], "kept for the next try");
        // The frame the intelligence drafted goes with the epoch.
        assert!(!form(&deps, "survey", "g", 20, Some(drafted.clone())).await.refused);
        let Some(Control::Form(sent)) = link.controls.lock().unwrap().last().and_then(|request| request.control.clone()) else { panic!("the epoch was formed") };
        assert_eq!(sent.frame, Some(drafted));
    }

    /// `/swarm order` puts the machines named into another order: the same
    /// machines, each once, by any case of the names they were named with,
    /// which are kept as they were typed. The epoch formed next calls them,
    /// and passes the lead, in the new order. A machine that was not
    /// named, one named twice and one left out are each said, and nothing
    /// changes.
    #[tokio::test]
    async fn the_machines_named_are_put_into_another_order_and_only_those() {
        let rig = Rig::new("order").await;
        let (hub, link) = idle_hub();
        for (seq, found) in [(2, peer(7, "boreas", 11)), (3, peer(8, "cirrus", 12))] {
            hub.told(event(seq, Change::Peer(found)));
        }
        assert_eq!(rig.run(&hub, "order").await.text, "No machine is named for the epoch formed next. /swarm invite <machine>… names them, and the lead passes in the order they are named, after this instance.");
        assert_eq!(rig.run(&hub, "order boreas").await.text, "Not run: /swarm order. No machine is named for the epoch formed next: /swarm invite <machine>… names them, in the order the lead passes in.");
        rig.run(&hub, "invite boreas 192.0.2.20:3447 Cirrus").await;
        assert_eq!(rig.run(&hub, "order").await.text, "The lead passes in this order after this instance: boreas, 192.0.2.20:3447, Cirrus. /swarm order <machine>… puts them in another order.");

        let put = rig.run(&hub, "order cirrus 192.0.2.20:3447 BOREAS").await;
        assert_eq!(put.text, "The lead passes in this order after this instance: Cirrus, 192.0.2.20:3447, boreas. /swarm form <name> <goal> forms it.");
        assert_eq!(hub.invites(), ["Cirrus", "192.0.2.20:3447", "boreas"], "the names as they were typed, in the new order");

        for (line, said) in [
            ("order cirrus boreas zephyr", "Not run: /swarm order. No machine called zephyr is named for the epoch formed next; the machines named are Cirrus, 192.0.2.20:3447, boreas."),
            ("order cirrus CIRRUS 192.0.2.20:3447 boreas", "Not run: /swarm order. A machine is named once in the order, and CIRRUS is named twice."),
            ("order boreas cirrus", "Not run: /swarm order. The order names every machine named for the epoch formed next, each once, and it leaves out 192.0.2.20:3447."),
        ] {
            assert_eq!(rig.run(&hub, line).await.text, said, "/swarm {line}");
            assert_eq!(hub.invites(), ["Cirrus", "192.0.2.20:3447", "boreas"], "/swarm {line} changed nothing");
        }

        // The epoch formed next calls the machines in that order.
        let deps = Deps { hub: &hub, db: &rig.db, paths: &rig.paths };
        assert!(!form(&deps, "survey", "Map the archives.", 20, None).await.refused);
        let Some(Control::Form(sent)) = link.controls.lock().unwrap().last().and_then(|request| request.control.clone()) else { panic!("the epoch was formed") };
        assert_eq!(
            sent.invite.iter().map(|whom| whom.whom.clone().unwrap()).collect::<Vec<_>>(),
            [
                wire::invite_whom::Whom::Machine(vec![8; 32]),
                wire::invite_whom::Whom::Address(wire::Endpoint { ip: vec![192, 0, 2, 20], scope: 0, port: 3447 }),
                wire::invite_whom::Whom::Machine(vec![7; 32]),
            ]
        );
    }

    /// The operator answers for the charter that is signed: `/swarm
    /// charter` shows each of its texts to the last word, however long the
    /// notes in the place of markup made it, as the judge reads them.
    #[tokio::test]
    async fn the_operator_reads_every_text_of_a_charter_to_its_last_word() {
        use prost::Message as _;
        let rig = Rig::new("charter-whole").await;
        let (hub, _link) = hub_in_epoch(1);
        for (at, (charter, ends)) in super::super::charter::at_the_bounds().into_iter().enumerate() {
            let mut snapshot = running(1);
            snapshot.seq = 60 + at as u64;
            snapshot.charter = charter.encode_to_vec();
            snapshot.frame = charter.frame.clone();
            hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(snapshot)) });
            let text = rig.run(&hub, "charter").await.text;
            for end in &ends {
                assert!(text.contains(end), "the operator does not read the text that ends in {end:?}");
            }
            assert!(!text.contains('…') && !crate::chat_markup::holds(&text));
            let frame = rig.run(&hub, "frame").await.text;
            assert!(ends[2..].iter().all(|end| frame.contains(end)), "{frame}");
        }
    }

    /// Where an epoch is formed, offered or under way, the order the lead
    /// passes in is its charter's, read from the charter's own order of
    /// leaders and not from the order its members are listed in.
    #[tokio::test]
    async fn the_order_shown_in_an_epoch_is_its_charters() {
        use prost::Message as _;
        let rig = Rig::new("order-charter").await;
        let (hub, _link) = hub_in_epoch(1);
        hub.set_invites(vec!["zephyr".into()]);
        let member = |name: &str| wire::Member { instance: name.into(), ca_key_sha256: vec![7; 32], ca_certificate: vec![1], soul_sha256: vec![9; 32] };
        let charter = wire::Charter {
            epoch_id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            name: "survey".into(),
            goal: "Map the three archives.".into(),
            members: vec![member("atlas"), member("boreas"), member("cirrus")],
            order: vec![0, 2, 1],
            turn_bound: 20,
            frame: Some(wire::Frame::default()),
            formed_wall_ms: 0,
            sealed_as_a_set: true,
            build: "0.36.0-phase2 0a1b2c3d4e".into(),
        };
        let mut snapshot = running(1);
        snapshot.seq = 60;
        snapshot.charter = charter.encode_to_vec();
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(snapshot)) });
        assert_eq!(rig.run(&hub, "order").await.text, "By the charter of the epoch \"survey\" the lead passes in this order: atlas, cirrus, boreas.");

        // Over, the next epoch's order is the machines named for it.
        let mut over = running(1);
        over.seq = 70;
        over.phase = wire::Phase::Ended as i32;
        over.charter = charter.encode_to_vec();
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(over)) });
        assert_eq!(rig.run(&hub, "order").await.text, "The lead passes in this order after this instance: zephyr. /swarm order <machine>… puts them in another order.");
    }

    /// The operator's settings of the swarm are stored in the
    /// configuration, each shown as it stands and unset until it is set; a
    /// provider named to judge is one that judges.
    #[tokio::test]
    async fn the_settings_are_stored_and_shown_as_they_stand() {
        use wiremock::matchers::{method, path};
        let rig = Rig::new("settings").await;
        let stored = std::sync::Arc::new(std::sync::Mutex::new(serde_json::json!({
            "_id": "config", "name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "phase2", "created_at": "", "version": "test",
            "kg_temporal_window_secs": 1800, "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50, "api_provider": "native"
        })));
        let read = stored.clone();
        wiremock::Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(move |_: &wiremock::Request| wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": *read.lock().unwrap()}))).mount(&rig._server).await;
        wiremock::Mock::given(method("GET")).and(path("/config.system")).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": {}}))).mount(&rig._server).await;
        let written = stored.clone();
        wiremock::Mock::given(method("POST"))
            .and(path("/config.system/docs"))
            .respond_with(move |request: &wiremock::Request| {
                *written.lock().unwrap() = serde_json::from_slice(&request.body).unwrap();
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": {"_id": "config"}}))
            })
            .mount(&rig._server)
            .await;
        let hub = Hub::new();

        assert!(rig.run(&hub, "bound").await.text.starts_with("No bound is set."));
        assert_eq!(rig.run(&hub, "bound 20").await.text, "An epoch formed here bounds each instance to 20 swarm turns an hour.");
        assert_eq!(rig.run(&hub, "bound 1").await.text, "An epoch formed here bounds each instance to 1 swarm turn an hour.");
        assert!(rig.run(&hub, "bound").await.text.starts_with("An epoch formed here bounds each instance to 1 swarm turn an hour; work past the bound waits"));
        assert!(rig.run(&hub, "tools").await.text.starts_with("A swarm turn on this instance runs every tool"));
        assert_eq!(rig.run(&hub, "tools read-only").await.text, "From its next swarm turn on, a swarm turn on this instance runs no tool that changes something.");
        assert!(rig.run(&hub, "tools").await.text.starts_with("A swarm turn on this instance runs no tool that changes something"));
        assert!(rig.run(&hub, "enrich").await.text.starts_with("A swarm turn on this instance is handed what its memory holds of the work's own text"), "on until it is set");
        assert_eq!(rig.run(&hub, "enrich off").await.text, "From its next swarm turn on, a swarm turn on this instance is handed none of its memory: the intelligence looks up what it wants itself.");
        assert!(rig.run(&hub, "enrich").await.text.starts_with("A swarm turn on this instance is handed none of its memory"));
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": false, "bound": 1}));
        assert_eq!(rig.run(&hub, "enrich on").await.text, "From its next swarm turn on, a swarm turn on this instance is handed what its memory holds of the work's own text.");
        assert!(rig.run(&hub, "judge").await.text.starts_with("The active model judges a charter against this instance's soul. /swarm judge <provider> names another, used whichever model leads: one of anthropic, gemini, openai, ollama, lm_studio, native."));
        assert_eq!(rig.run(&hub, "judge claude").await.text, "Not run: /swarm judge. A judge is one of anthropic, gemini, openai, ollama, lm_studio, native, and claude is none of them.");
        assert_eq!(rig.run(&hub, "judge native").await.text, "native judges a charter from now on, whichever model leads: this instance's soul is sent to it for that judgment.");
        assert_eq!(stored.lock().unwrap()["swarm"]["judge"], "native");
        assert_eq!(rig.run(&hub, "judge anthropic").await.text, "anthropic judges a charter from now on, whichever model leads: this instance's soul is sent to it for that judgment.");
        assert_eq!(rig.run(&hub, "judge").await.text, "anthropic judges a charter against this instance's soul, whichever model leads. /swarm judge none leaves it to the active model again.");
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "judge": "anthropic", "bound": 1}));
        assert_eq!(rig.run(&hub, "judge none").await.text, "The active model judges a charter from now on.");
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1}));
        assert!(rig.run(&hub, "roll").await.text.starts_with("No size is set: an epoch's session here goes on in a new one when the model says it no longer fits its context window."));
        assert_eq!(rig.run(&hub, "roll 40").await.text, "An epoch's session here goes on in a new one once it holds 40 turns, as /sessions counts them, before the next swarm turn.");
        assert!(rig.run(&hub, "roll").await.text.starts_with("An epoch's session here goes on in a new one once it holds 40 turns, as /sessions counts them (a message and its answer are two)"));
        // `/swarm roll now` in no epoch asks nothing of the runner and sets nothing.
        assert!(rig.run(&hub, "roll now").await.text.starts_with("Not run: /swarm roll now. "));
        assert!(!hub.roll_asked());
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1, "roll": 40}));
        assert_eq!(rig.run(&hub, "roll off").await.text, "No size is set: an epoch's session here goes on in a new one when the model says it no longer fits its context window.");
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1}));

        // `/swarm roll auto`: a share of the model's context window, 80 where
        // none is named; a size beside the share, and a share beside the
        // size; `off` ends both.
        const AT_80: &str = "An epoch's session here goes on in a new one by how full the model's context window is: before a swarm turn, once the session's last request was 80% of it or more, where the model's context window is reported; and when a local model server (a native model's, LM Studio, Ollama) refuses a swarm turn's request for its size at a work's first run, where the turn is run once more in the new session.";
        assert!(rig.run(&hub, "roll").await.text.ends_with("/swarm roll auto moves it on by how full the model's context window is. Both may be set: the session then goes on at whichever comes first."));
        assert_eq!(rig.run(&hub, "roll auto").await.text, AT_80);
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1, "roll_auto": 80}));
        assert_eq!(rig.run(&hub, "roll").await.text, format!("{AT_80} /swarm roll off ends that."), "in no epoch there is no session to say anything of");
        assert_eq!(rig.run(&hub, "roll auto 65%").await.text, AT_80.replace("80%", "65%"));
        assert_eq!(stored.lock().unwrap()["swarm"]["roll_auto"], 65);
        const AT_40: &str = "An epoch's session here goes on in a new one once it holds 40 turns, as /sessions counts them, before the next swarm turn.";
        assert_eq!(
            rig.run(&hub, "roll 40").await.text,
            format!("{AT_40} The share of the model's context window (65%, /swarm roll auto) stays set: the session goes on at whichever comes first.")
        );
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1, "roll": 40, "roll_auto": 65}));
        assert_eq!(rig.run(&hub, "roll auto").await.text, format!("{AT_80} The size of 40 turns stays set: the session goes on at whichever comes first."));
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1, "roll": 40, "roll_auto": 80}));
        assert_eq!(
            rig.run(&hub, "roll").await.text,
            format!("{AT_40} {AT_80} Whichever comes first moves the session on. /swarm roll off ends both; to end one of the two, end both and set the other again."),
            "both are shown, and in no epoch there is no session to say anything of"
        );
        assert_eq!(rig.run(&hub, "roll 1").await.text, format!("{} The share of the model's context window (80%, /swarm roll auto) stays set: the session goes on at whichever comes first.", AT_40.replace("40 turns", "1 turn")));
        assert_eq!(rig.run(&hub, "roll auto 70").await.text, format!("{} The size of 1 turn stays set: the session goes on at whichever comes first.", AT_80.replace("80%", "70%")));
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1, "roll": 1, "roll_auto": 70}));
        assert_eq!(
            rig.run(&hub, "roll off").await.text,
            "No size and no share of the model's context window is set any more: an epoch's session here goes on in a new one when the model says it no longer fits its context window."
        );
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1}));
        // A share alone is ended by `off` with the same words, a size alone as before, and
        // `off` with neither set says that none is.
        rig.run(&hub, "roll auto").await;
        assert_eq!(
            rig.run(&hub, "roll off").await.text,
            "No size and no share of the model's context window is set any more: an epoch's session here goes on in a new one when the model says it no longer fits its context window."
        );
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1}));
        assert_eq!(rig.run(&hub, "roll off").await.text, "No size is set: an epoch's session here goes on in a new one when the model says it no longer fits its context window.");
        assert_eq!(stored.lock().unwrap()["swarm"], serde_json::json!({"tools": "read-only", "enrich": true, "bound": 1}));

        // Where the epoch's session stands, as `/swarm roll` says it where a share is set:
        // with the model's window, and without one, where the share moves nothing on.
        let full = |window| crate::provider::context::Fullness { tokens: 30_000, window, model: "a-model".to_string(), refused: false, first: Some(30_000), counted_by: None };
        assert_eq!(super::super::texts::session_now("epoch-1", &full(Some(120_000)), true), " Session 'epoch-1' now: 30000 of 120000 tokens (25%), the last request.");
        assert_eq!(super::super::texts::session_now("epoch-1", &full(Some(120_000)), false), " Session 'epoch-1' now: 30000 of 120000 tokens (25%), the last request.");
        assert_eq!(
            super::super::texts::session_now("epoch-1", &full(None), false),
            " Session 'epoch-1' now: 30000 tokens, the last request (the model's context window is not reported); without a window the share moves nothing on: a request a local model server refuses does."
        );
        assert_eq!(
            super::super::texts::session_now("epoch-1", &full(None), true),
            " Session 'epoch-1' now: 30000 tokens, the last request (the model's context window is not reported); without a window the share moves nothing on: the size and a request a local model server refuses do."
        );
    }

    /// The charter and the frame as the operator reads them.
    #[tokio::test]
    async fn the_charter_and_the_frame_are_shown_to_the_operator() {
        use prost::Message as _;
        let rig = Rig::new("charter").await;
        let (hub, _link) = hub_in_epoch(1);
        assert_eq!(rig.run(&hub, "charter").await.text, "No charter is before this instance, and it is in no epoch.");
        assert_eq!(rig.run(&hub, "frame").await.text, "Frame, version 0: no shared term and no kind of message beyond the built-in ones.");
        let member = |name: &str| wire::Member { instance: name.into(), ca_key_sha256: vec![7; 32], ca_certificate: vec![1], soul_sha256: vec![9; 32] };
        let frame = wire::Frame {
            version: 2,
            terms: vec![wire::FrameTerm { term: "K7".into(), meaning: "The seventh archive.".into(), by: 0 }],
            kinds: vec![wire::KindDecl { name: "challenge".into(), may_send: wire::Sender::Any as i32, expects_answer: true, max_bytes: 2048, meaning: "A member disputes a finding.".into(), ordinal: 1, by: 2 }],
        };
        let charter = wire::Charter {
            epoch_id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            name: "survey".into(),
            goal: "Map the three archives.".into(),
            members: vec![member("atlas"), member("boreas"), member("cirrus")],
            order: vec![0, 1, 2],
            turn_bound: 20,
            frame: Some(wire::Frame::default()),
            formed_wall_ms: 0,
            sealed_as_a_set: true,
            build: "0.36.0-phase2 0a1b2c3d4e".into(),
        };
        let mut snapshot = running(1);
        snapshot.seq = 60;
        snapshot.charter = charter.encode_to_vec();
        snapshot.frame = Some(frame);
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(snapshot)) });
        let shown = rig.run(&hub, "charter").await.text;
        assert!(shown.starts_with("Epoch \"survey\" (3f9a1c2e77b0)\nGoal: Map the three archives.\nLeader: atlas\nMembers, in the order the lead passes in: atlas, boreas, cirrus\nBound: 20 swarm turns an hour for each instance; work past it waits\nThis instance: boreas\nCharter sha256: "), "{shown}");
        assert!(shown.contains("\nBuild: 0.36.0-phase2 0a1b2c3d4e, which every member runs\nFrame, version 0: "), "the build every member runs: {shown}");
        assert!(shown.ends_with("\nFrame, version 0: no shared term and no kind of message beyond the built-in ones."), "{shown}");
        assert_eq!(rig.run(&hub, "frame").await.text, "Frame, version 2:\n- term K7: The seventh archive.\n- kind challenge (from anyone; answered; at most 2048 bytes): A member disputes a finding.");
        let off = Hub::new();
        assert_eq!(rig.run(&off, "frame").await.text, "This instance is in no epoch: a frame is an epoch's. The frame an epoch starts with is in its charter (/swarm charter).");
    }

    /// A machine heard at a link-local address is shown with the card of
    /// this machine it holds on, by the card's name; it is named so, by the
    /// card's number, or with no card, and the epoch is formed with the
    /// card's index. A card this machine does not have, and one named after
    /// an address that is not link-local, are refused with the reason.
    #[tokio::test]
    async fn a_link_local_place_is_shown_and_named_with_a_card_of_this_machine() {
        let rig = Rig::new("link-local").await;
        let card = rig.paths.net.join("eth1");
        std::fs::create_dir_all(card.join("device")).unwrap();
        std::fs::write(card.join("type"), "1\n").unwrap();
        std::fs::write(card.join("ifindex"), "3\n").unwrap();
        let (hub, link) = idle_hub();
        let link_local = |last: u16| std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5300 + last).octets().to_vec();
        let found = wire::FoundPeer { reach: Some(wire::Endpoint { ip: link_local(7), scope: 3, port: 3347 }), ..peer(7, "boreas", 11) };
        hub.told(event(2, Change::Peer(found)));
        let peers = rig.run(&hub, "peers").await.text;
        assert!(peers.contains("\n- boreas  07070707  fe80::200:5eff:fe00:5307%eth1  (takes an invitation now)"), "{peers}");

        let named = rig.run(&hub, "invite fe80::200:5eff:fe00:5307%eth1 [fe80::200:5eff:fe00:5308%3]:3400 fe80::200:5eff:fe00:5309").await;
        assert!(!named.refused, "{}", named.text);
        assert_eq!(rig.run(&hub, "invite fe80::200:5eff:fe00:5310%eth9").await.text, "Not run: /swarm invite. This machine has no card eth9: its cards are eth1 (3).");
        assert_eq!(rig.run(&hub, "invite 2001:db8::10%eth1").await.text, "Not run: /swarm invite. 2001:db8::10%eth1: a card is named after a link-local address alone (fe80::…%<card>).");
        let Done::Form { name, goal, bound } = rig.run_with(&hub, "form survey Map the three archives.", &SwarmSettings { bound: Some(20), ..Default::default() }).await else { panic!("the plan hands the forming back") };
        let deps = Deps { hub: &hub, db: &rig.db, paths: &rig.paths };
        assert!(!form(&deps, &name, &goal, bound, None).await.refused);
        let Some(Control::Form(sent)) = link.controls.lock().unwrap().last().and_then(|request| request.control.clone()) else { panic!("the epoch was formed") };
        assert_eq!(
            sent.invite.iter().map(|whom| whom.whom.clone().unwrap()).collect::<Vec<_>>(),
            [
                wire::invite_whom::Whom::Address(wire::Endpoint { ip: link_local(7), scope: 3, port: 3347 }),
                wire::invite_whom::Whom::Address(wire::Endpoint { ip: link_local(8), scope: 3, port: 3400 }),
                wire::invite_whom::Whom::Address(wire::Endpoint { ip: link_local(9), scope: 0, port: 3347 }),
            ]
        );
        // A card named that is gone when the epoch is formed: said, and nothing is called.
        rig.run(&hub, "invite fe80::200:5eff:fe00:5307%eth1").await;
        std::fs::remove_dir_all(&card).unwrap();
        let asked = link.controls.lock().unwrap().len();
        let refused = form(&deps, "survey", "g", 20, None).await;
        assert!(refused.refused && refused.text.contains("This machine has no card eth1, and no card at all."), "{}", refused.text);
        assert_eq!(link.controls.lock().unwrap().len(), asked);
        // Where the swarm stands names the card as well.
        std::fs::create_dir_all(card.join("device")).unwrap();
        std::fs::write(card.join("type"), "1\n").unwrap();
        std::fs::write(card.join("ifindex"), "3\n").unwrap();
        hub.told(event(3, Change::Epoch(wire::EpochChange { phase: wire::Phase::Forming as i32, this: Some(wire::ThisMachine { name: "atlas".into(), ..Default::default() }), ..Default::default() })));
        let row = wire::InvitationRow { peer: vec![7; 32], name: "boreas".into(), reach: Some(wire::Endpoint { ip: link_local(7), scope: 3, port: 3347 }), standing: wire::InviteStanding::Calling as i32, ..Default::default() };
        hub.told(event(4, Change::Invitation(row)));
        let standing = rig.run(&hub, "").await.text;
        assert!(standing.contains("\n- boreas at fe80::200:5eff:fe00:5307%eth1"), "{standing}");
    }

    /// A pairing code is confirmed with the machine it is shared with: the
    /// one machine when one code waits, the machine named when several do.
    #[tokio::test]
    async fn a_code_is_confirmed_with_the_machine_it_is_shared_with() {
        let rig = Rig::new("code").await;
        let (hub, link) = idle_hub();
        let row = |id: u8, name: &str, code: &str, asks: bool| wire::InvitationRow { peer: vec![id; 32], name: name.into(), reach: Some(wire::Endpoint { ip: vec![192, 0, 2, id], scope: 0, port: 3347 }), code: code.into(), asks_code: asks, standing: wire::InviteStanding::Pairing as i32, ..Default::default() };
        hub.told(event(2, Change::Epoch(wire::EpochChange { phase: wire::Phase::Forming as i32, this: Some(wire::ThisMachine { name: "atlas".into(), ..Default::default() }), ..Default::default() })));
        assert_eq!(rig.run(&hub, "code confirm").await.text, "Not run: /swarm code. No code waits to be compared here.");
        hub.told(event(3, Change::Invitation(row(7, "boreas", "482913", true))));
        let shown = rig.run(&hub, "").await.text;
        assert!(shown.starts_with("This instance forms an epoch:\n- boreas at 192.0.2.7 shows the code 482913: when its page shows the same six digits, /swarm code confirm boreas; when it shows others, /swarm code reject"), "{shown}");
        assert!(shown.ends_with("\nIts charter is written once every machine is paired or out. /swarm void ends what is being formed."), "{shown}");
        assert_eq!(rig.run(&hub, "code confirm").await.text, "Done.");
        hub.told(event(4, Change::Invitation(row(8, "cirrus", "771204", true))));
        assert_eq!(rig.run(&hub, "code confirm").await.text, "Not run: /swarm code. Codes wait for boreas, cirrus: name the machine, /swarm code confirm <machine>.");
        assert_eq!(rig.run(&hub, "code reject cirrus").await.text, "Done.");
        assert_eq!(rig.run(&hub, "code confirm zephyr").await.text, "Not run: /swarm code. No code waits to be compared with zephyr.");
        // By its whole id, as the swarm page names it: the machine of that id, also while another row is
        // called by digits of it.
        hub.told(event(5, Change::Invitation(row(9, &"0a".repeat(32), "300300", true))));
        hub.told(event(6, Change::Invitation(row(10, "delta", "118204", true))));
        // The side that is not asked shows its code too, for the operator at the other to compare.
        hub.told(event(7, Change::Invitation(row(11, "eurus", "640031", false))));
        let shown = rig.run(&hub, "").await.text;
        assert!(shown.contains("
- eurus at 192.0.2.11 is being paired: its operator compares the code there with the one here, 640031"), "{shown}");
        assert_eq!(rig.run(&hub, &format!("code confirm {}", "0a".repeat(32))).await.text, "Done.");
        assert_eq!(rig.run(&hub, &format!("code confirm {}", "0b".repeat(32))).await.text, format!("Not run: /swarm code. No code waits to be compared with {}.", "0b".repeat(32)));
        let sent: Vec<Control> = link.controls.lock().unwrap().iter().filter_map(|request| request.control.clone()).collect();
        assert_eq!(
            sent,
            [
                Control::Confirm(wire::ConfirmCode { peer: vec![7; 32], same: true }),
                Control::Confirm(wire::ConfirmCode { peer: vec![8; 32], same: false }),
                Control::Confirm(wire::ConfirmCode { peer: vec![10; 32], same: true }),
            ]
        );
    }

    /// In an epoch: what the standing says, the leader's removal of a
    /// member by its name, a member's own pause, and the service's own
    /// refusal as the answer.
    #[tokio::test]
    async fn in_an_epoch_the_standing_is_said_and_the_acts_reach_the_service() {
        let rig = Rig::new("epoch").await;
        let (hub, link) = hub_in_epoch(0);
        let standing = rig.run(&hub, "").await.text;
        assert_eq!(
            standing,
            "This instance leads epoch 3f9a1c2e77b0 \"survey\". Goal: Map the three archives and say where they disagree.\nMembers: atlas (leads, this instance), boreas, cirrus.\nSwarm turns here in the last hour: 0 of 20. The frame is at version 0."
        );
        assert_eq!(rig.run(&hub, "expel cirrus confirm it answers nothing").await.text, "Done.");
        assert_eq!(rig.run(&hub, "expel zephyr confirm").await.text, "Not run: /swarm expel. No member of the epoch is called zephyr. Its members are atlas, boreas, cirrus.");
        assert_eq!(rig.run(&hub, "expel atlas confirm").await.text, "Not run: /swarm expel. The leader does not remove itself: /swarm void confirm ends the epoch.");
        *link.refuse.lock().unwrap() = Some("this instance leads and counts no majority".into());
        assert_eq!(rig.run(&hub, "pause").await.text, "Not run: /swarm pause. This instance leads and counts no majority.");
        assert_eq!(rig.run(&hub, "pause").await.text, "Done.");
        let sent: Vec<Control> = link.controls.lock().unwrap().iter().filter_map(|request| request.control.clone()).collect();
        assert_eq!(sent, [Control::Expel(wire::ExpelMember { member: 2, reason: "it answers nothing".into() }), Control::Pause(true)]);

        // A member's own pause is the brain's: the service is asked nothing, and the caller keeps the pause.
        let (member, member_link) = hub_in_epoch(1);
        let bound = SwarmSettings { bound: Some(20), ..Default::default() };
        assert_eq!(rig.run_with(&member, "pause", &bound).await, Done::Pause(true));
        assert!(!member.paused_here() && member_link.controls.lock().unwrap().is_empty());
        member.set_paused_here(true);
        assert!(rig.run(&member, "").await.text.ends_with("\nThis instance's swarm turns are paused by its operator: /swarm resume takes them up again."));
        assert_eq!(rig.run_with(&member, "resume", &bound).await, Done::Pause(false));
        member.set_paused_here(false);

        // Over: said with how, and put away before a new one is formed.
        let mut over = running(1);
        over.seq = 50;
        over.phase = wire::Phase::Ended as i32;
        over.epoch.as_mut().unwrap().end = wire::Outcome::Satisfied as i32;
        over.epoch.as_mut().unwrap().reason = "the map is whole".into();
        member.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(over)) });
        let said = rig.run(&member, "").await.text;
        assert!(said.ends_with("\nThe epoch is over: its leader declared the goal satisfied. The map is whole. /swarm dismiss puts it away."));
        assert!(said.starts_with("This instance was a member of epoch 3f9a1c2e77b0 \"survey\"."), "an epoch that is over is spoken of as over: {said}");
        assert_eq!(rig.run(&member, "open").await.text, "Done.");
        let sent: Vec<Control> = member_link.controls.lock().unwrap().iter().filter_map(|request| request.control.clone()).collect();
        assert_eq!(sent, [Control::Dismiss(true), Control::Open(true)], "the epoch that is over is put away first");
    }

    /// On an invited instance the row is the machine that invites it, and
    /// the standing and the judgment kept with it are this instance's own:
    /// the row says what that machine did and what this instance made of
    /// it. On the instance that forms, the same standing is the machine's
    /// that was called.
    #[test]
    fn an_invited_instances_row_speaks_of_the_inviter_and_of_its_own_soul() {
        let row = |standing: wire::InviteStanding, verdict: wire::Verdict| wire::InvitationRow {
            name: "atlas".into(),
            reach: Some(wire::Endpoint { ip: vec![192, 0, 2, 11], scope: 0, port: 3347 }),
            standing: standing as i32,
            clearance: (verdict != wire::Verdict::Unspecified).then(|| wire::Clearance { verdict: verdict as i32, rationale: "The goal is the operator's own.".into(), ..Default::default() }),
            ..Default::default()
        };
        use wire::{InviteStanding as S, Verdict as V};
        let cases = [
            (S::Proposed, V::Unspecified, "- atlas at 192.0.2.11 sent its charter", "- atlas at 192.0.2.11 has the charter before it"),
            (S::Proposed, V::Allow, "- atlas at 192.0.2.11 sent its charter; this instance's soul allows it (The goal is the operator's own.)", "- atlas at 192.0.2.11 has the charter before it; its soul allows it (The goal is the operator's own.)"),
            (S::Proposed, V::Escalate, "- atlas at 192.0.2.11 sent its charter; this instance's soul was unsure, and you decide: /swarm accept confirm accepts it on your word (The goal is the operator's own.)", "- atlas at 192.0.2.11 has the charter before it; its soul was unsure, and its operator decides (The goal is the operator's own.)"),
            (S::Accepted, V::Unjudged, "- atlas at 192.0.2.11 sent its charter, and this instance accepted it; no model judged it, and this instance joined on your word (The goal is the operator's own.)", "- atlas at 192.0.2.11 accepted; no model judged it, and it joined on its operator's word (The goal is the operator's own.)"),
            (S::Accepted, V::Escalate, "- atlas at 192.0.2.11 sent its charter, and this instance accepted it; this instance's soul was unsure, and this instance joined on your word (The goal is the operator's own.)", "- atlas at 192.0.2.11 accepted; its soul was unsure, and it joined on its operator's word (The goal is the operator's own.)"),
            (S::Declined, V::Refuse, "- atlas at 192.0.2.11 sent its charter, and this instance declined it; this instance's soul refuses it (The goal is the operator's own.)", "- atlas at 192.0.2.11 declined; its soul refuses it (The goal is the operator's own.)"),
            // An operator's decline: what the soul made of the charter, the operator's words opening the rationale (the swarm tracker's #8).
            (S::Declined, V::Allow, "- atlas at 192.0.2.11 sent its charter, and this instance declined it; this instance's soul allowed it (The goal is the operator's own.)", "- atlas at 192.0.2.11 declined; its soul allowed it (The goal is the operator's own.)"),
            (S::Declined, V::Escalate, "- atlas at 192.0.2.11 sent its charter, and this instance declined it; this instance's soul was unsure (The goal is the operator's own.)", "- atlas at 192.0.2.11 declined; its soul was unsure (The goal is the operator's own.)"),
            (S::Declined, V::Unjudged, "- atlas at 192.0.2.11 sent its charter, and this instance declined it; no model judged it (The goal is the operator's own.)", "- atlas at 192.0.2.11 declined; no model judged it (The goal is the operator's own.)"),
            (S::Proposed, V::Unjudged, "- atlas at 192.0.2.11 sent its charter; no model judged it: /swarm accept asks again, and /swarm accept unjudged accepts it on your word (The goal is the operator's own.)", "- atlas at 192.0.2.11 has the charter before it; no model judged it: its operator decides (The goal is the operator's own.)"),
            (S::Proposed, V::NotHad, "- atlas at 192.0.2.11 sent its charter; this instance's soul gave no judgment: /swarm accept asks it again (The goal is the operator's own.)", "- atlas at 192.0.2.11 has the charter before it; its soul gave no judgment (The goal is the operator's own.)"),
            (S::Proposed, V::NotAsked, "- atlas at 192.0.2.11 sent its charter; this instance's soul was asked about a charter of that machine before, and is asked about this one on your word: /swarm accept asks it (The goal is the operator's own.)", "- atlas at 192.0.2.11 has the charter before it; its soul was not asked (The goal is the operator's own.)"),
            (S::Declined, V::NotAsked, "- atlas at 192.0.2.11 sent its charter, and this instance declined it; this instance's soul was not asked (The goal is the operator's own.)", "- atlas at 192.0.2.11 declined; its soul was not asked (The goal is the operator's own.)"),
            (S::Paired, V::Unspecified, "- atlas at 192.0.2.11 is paired", "- atlas at 192.0.2.11 is paired"),
        ];
        for (standing, verdict, invited, forming) in cases {
            assert_eq!(invitation_line(&row(standing, verdict), true, &[]), invited);
            assert_eq!(invitation_line(&row(standing, verdict), false, &[]), forming);
        }
        // The standing of each side words its rows its own way.
        let said = |phase: wire::Phase| {
            let (hub, _link) = idle_hub();
            hub.told(event(2, Change::Epoch(wire::EpochChange { phase: phase as i32, this: Some(wire::ThisMachine { name: "boreas".into(), ..Default::default() }), ..Default::default() })));
            hub.told(event(3, Change::Invitation(row(S::Proposed, V::Allow))));
            standing_text(&hub, &[])
        };
        assert!(said(wire::Phase::Invited).starts_with("Another instance invites this one to an epoch:\n- atlas at 192.0.2.11 sent its charter; this instance's soul allows it"), "{}", said(wire::Phase::Invited));
        assert!(said(wire::Phase::Forming).starts_with("This instance forms an epoch:\n- atlas at 192.0.2.11 has the charter before it; its soul allows it"), "{}", said(wire::Phase::Forming));
    }

    /// While a charter waits for this instance's answer, `/swarm` says what
    /// its soul made of it and what the operator can do about that, at the
    /// instance that forms the epoch as at one that was invited: a plain
    /// accept joins what the soul allowed, asks where nothing is in, and
    /// asks nothing again where a judgment is.
    #[test]
    fn swarm_says_what_this_instances_soul_made_of_the_charter_before_it() {
        use wire::Verdict as V;
        let standing = |phase: wire::Phase, judgment: Option<V>| {
            let (hub, _link) = idle_hub();
            let judgment = judgment.map(|verdict| wire::Clearance { verdict: verdict as i32, rationale: "The goal is the operator's own.".into(), ..Default::default() });
            let this = wire::ThisMachine { name: "boreas".into(), judgment: judgment.map(Box::new), ..Default::default() };
            hub.told(event(2, Change::Epoch(wire::EpochChange { phase: phase as i32, this: Some(this), charter: vec![1], ..Default::default() })));
            hub.told(event(3, Change::Can(wire::CanList { can: vec!["accept".into()] })));
            standing_text(&hub, &[])
        };
        let written = "This instance forms an epoch:\nIts charter is written (/swarm charter)";
        let forming = |judgment, says: &str| assert_eq!(standing(wire::Phase::Forming, judgment), format!("{written}{says} /swarm void ends what is being formed."));
        for none in [None, Some(V::Unspecified)] {
            forming(none, ", and this instance's own soul is asked about it: /swarm accept.");
        }
        forming(Some(V::Allow), " and waits for this instance's own answer; this instance's soul allows it (The goal is the operator's own.). /swarm accept accepts it. Where the brain started again since, /swarm accept asks the soul first.");
        forming(Some(V::Escalate), " and waits for this instance's own answer; this instance's soul was unsure, and you decide: /swarm accept confirm accepts it on your word (The goal is the operator's own.). Where the brain started again since, /swarm accept asks the soul first.");
        forming(Some(V::Unjudged), " and waits for this instance's own answer; no model judged it: /swarm accept asks again, and /swarm accept unjudged accepts it on your word (The goal is the operator's own.). Where the brain started again since, /swarm accept asks the soul first.");
        forming(Some(V::NotHad), " and waits for this instance's own answer; this instance's soul gave no judgment: /swarm accept asks it again (The goal is the operator's own.).");
        assert_eq!(
            standing(wire::Phase::Invited, None),
            "Another instance invites this one to an epoch:\nIts charter is before this instance (/swarm charter). /swarm accept joins what this instance's soul allowed, and asks the soul where no judgment is in or the brain started again since; /swarm decline declines."
        );
    }

    /// When the bound is reached an epoch looks idle. The standing says
    /// so, with when the next swarm turn runs, and says nothing of it
    /// while there is room or once the epoch is over.
    #[tokio::test]
    async fn the_standing_says_when_the_bound_is_reached() {
        let rig = Rig::new("bound").await;
        let (hub, _link) = hub_in_epoch(1);
        let now = std::time::Instant::now();
        assert!(!rig.run(&hub, "").await.text.contains("The bound is reached"));
        for _ in 0..20 {
            assert!(hub.take_turn(now));
        }
        let said = rig.run(&hub, "").await.text;
        assert!(said.contains("\nSwarm turns here in the last hour: 20 of 20."), "{said}");
        assert!(said.ends_with("\nThe bound is reached: work that arrives waits, and the next swarm turn here runs in about 60 minutes."), "{said}");
        let mut over = running(1);
        over.seq = 50;
        over.phase = wire::Phase::Ended as i32;
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(over)) });
        assert!(!rig.run(&hub, "").await.text.contains("The bound is reached"));
    }

    /// A fragment of the service's is said as a sentence.
    #[test]
    fn a_fragment_is_said_as_a_sentence() {
        assert_eq!(sentence("this instance forms an epoch already"), "This instance forms an epoch already.");
        assert_eq!(sentence("  The epoch began. "), "The epoch began.");
        assert_eq!(sentence("leave it, or void it:"), "Leave it, or void it:");
        assert_eq!(sentence(""), "");
        assert_eq!(place_of("192.0.2.12", &[]), Ok(wire::Endpoint { ip: vec![192, 0, 2, 12], scope: 0, port: 3347 }));
        assert_eq!(place_of("192.0.2.12:3447", &[]).map(|reach| reach.port), Ok(3447));
        for bad in ["boreas", "192.0.2", "192.0.2.12:0", "192.0.2.12:port", "192.0.2.300"] {
            assert!(place_of(bad, &[]).is_err(), "{bad}");
        }
    }

    // ----- the epoch's ledger

    fn ledger_answers(link: &FakeLink, answers: Vec<wire::LedgerAnswer>) {
        link.ledger_answers.lock().unwrap().extend(answers.into_iter().map(|answer| wire::LedgerAnswer { ok: true, ..answer }));
    }

    fn asked_of_the_ledger(link: &FakeLink) -> Vec<wire::ledger_ask::Ask> {
        link.ledger_asked.lock().unwrap().drain(..).filter_map(|ask| ask.ask).collect()
    }

    /// `/swarm ledger` asks the service where the ledger stands and says
    /// it; `grant` names its epoch among the ledgers the machine holds, or
    /// takes the one this instance is in; `fetch` names an epoch by its id
    /// whole, since this machine holds nothing of it yet. Where the other
    /// machine is reached goes with either when it is said. The service's
    /// sentence is the answer.
    #[tokio::test]
    async fn the_ledger_is_shown_and_a_sealed_one_is_granted_and_fetched_through_the_service() {
        let rig = Rig::new("ledger").await;
        let (hub, link) = hub_in_epoch(0);
        let this = vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let other = vec![0x32; 16];
        let status = wire::LedgerStatus { kept: true, epoch_id: this.clone(), held: vec![this.clone(), other.clone()], ..Default::default() };
        let stands = || wire::LedgerAnswer { status: Some(status.clone()), ..Default::default() };

        ledger_answers(&link, vec![stands()]);
        let shown = rig.run(&hub, "ledger").await;
        assert!(!shown.refused && shown.text.starts_with("The ledger of epoch 3f9a1c2e77b00102030405060708090a is not kept.") && shown.text.contains(&format!("Ledgers of other epochs this machine holds: {}.", "32".repeat(16))), "{}", shown.text);
        assert_eq!(asked_of_the_ledger(&link), [wire::ledger_ask::Ask::Status(true)]);

        // A grant: the epoch this instance is in, one named by its digits, and where the machine is reached.
        ledger_answers(&link, vec![stands(), wire::LedgerAnswer { said: "boreas may read that epoch's ledger from this machine.".into(), ..Default::default() }]);
        assert_eq!(rig.run(&hub, "ledger grant boreas").await, Reply::said("Boreas may read that epoch's ledger from this machine."));
        assert_eq!(asked_of_the_ledger(&link)[1], wire::ledger_ask::Ask::Grant(wire::LedgerShare { epoch_id: this.clone(), machine: "boreas".into(), at: None }));
        ledger_answers(&link, vec![stands(), wire::LedgerAnswer { said: "done".into(), ..Default::default() }]);
        assert!(!rig.run(&hub, "ledger grant boreas 3232 at 192.0.2.20").await.refused);
        assert_eq!(
            asked_of_the_ledger(&link)[1],
            wire::ledger_ask::Ask::Grant(wire::LedgerShare { epoch_id: other.clone(), machine: "boreas".into(), at: Some(wire::Endpoint { ip: vec![192, 0, 2, 20], scope: 0, port: 3347 }) })
        );
        // Digits that name no ledger this machine holds: nothing is granted.
        ledger_answers(&link, vec![stands()]);
        let none = rig.run(&hub, "ledger grant boreas abcd").await;
        assert!(none.refused && none.text.starts_with("Not run: /swarm ledger grant. This machine holds no ledger of an epoch whose id begins with abcd. It holds: "), "{}", none.text);
        assert_eq!(asked_of_the_ledger(&link), [wire::ledger_ask::Ask::Status(true)]);
        // An address that is none is said before the service is asked.
        let nowhere = rig.run(&hub, "ledger grant boreas at 192.0.2.999").await;
        assert!(nowhere.refused && nowhere.text.starts_with("Not run: /swarm ledger grant. "), "{}", nowhere.text);
        assert!(asked_of_the_ledger(&link).is_empty());
        // What the service refuses is its sentence.
        ledger_answers(&link, vec![stands()]);
        link.ledger_answers.lock().unwrap().push_back(wire::LedgerAnswer { ok: false, said: "that epoch's ledger is not sealed here: a ledger is granted once it is".into(), ..Default::default() });
        assert_eq!(rig.run(&hub, "ledger grant boreas").await, Reply::refusal("Not run: /swarm ledger grant. That epoch's ledger is not sealed here: a ledger is granted once it is."));
        asked_of_the_ledger(&link);

        // A fetch: the id whole, and nothing asked for one that is not.
        ledger_answers(&link, vec![wire::LedgerAnswer { said: "That epoch's ledger is read from atlas: it is here once that machine serves it.".into(), ..Default::default() }]);
        assert_eq!(rig.run(&hub, &format!("ledger fetch atlas {} at 192.0.2.10:3447", "32".repeat(16))).await, Reply::said("That epoch's ledger is read from atlas: it is here once that machine serves it."));
        assert_eq!(
            asked_of_the_ledger(&link),
            [wire::ledger_ask::Ask::Fetch(wire::LedgerShare { epoch_id: other.clone(), machine: "atlas".into(), at: Some(wire::Endpoint { ip: vec![192, 0, 2, 10], scope: 0, port: 3447 }) })]
        );
        for short in ["3232", &"32".repeat(15), &"zz".repeat(16)] {
            let refused = rig.run(&hub, &format!("ledger fetch atlas {short}")).await;
            assert!(refused.refused && refused.text.starts_with("Not run: /swarm ledger fetch. A ledger is fetched by its epoch's id whole, thirty-two digits"), "{}", refused.text);
        }
        assert!(asked_of_the_ledger(&link).is_empty());
    }

    /// In no epoch the ledger is still the service's to show, and a grant
    /// names its epoch: there is none it could mean. With the swarm off
    /// nothing of it is run.
    #[tokio::test]
    async fn in_no_epoch_the_ledgers_held_are_shown_and_a_grant_names_its_epoch() {
        let rig = Rig::new("ledger-idle").await;
        let hub = Hub::new();
        let link = FakeLink::new(0);
        hub.up(link.clone());
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(wire::Snapshot { seq: 1, phase: wire::Phase::Idle as i32, ..Default::default() })) });
        let held = wire::LedgerStatus { kept: true, held: vec![vec![0x32; 16]], ..Default::default() };
        ledger_answers(&link, vec![wire::LedgerAnswer { status: Some(held.clone()), ..Default::default() }]);
        assert_eq!(
            rig.run(&hub, "ledger").await.text,
            format!(
                "This instance is in no epoch.\nLedgers of other epochs this machine holds: {}.\n/swarm ledger grant <machine> <epoch> lets a machine this one was paired with read one that is sealed; that machine reads it with /swarm ledger fetch <machine> <epoch>.",
                "32".repeat(16)
            )
        );
        ledger_answers(&link, vec![wire::LedgerAnswer { status: Some(held), ..Default::default() }]);
        let unnamed = rig.run(&hub, "ledger grant boreas").await;
        assert_eq!(unnamed, Reply::refusal("Not run: /swarm ledger grant. This instance is in no epoch: name the epoch whose ledger is granted, by the first digits of its id (/swarm ledger lists the ledgers this machine holds)."));
        asked_of_the_ledger(&link);

        let off = Hub::new();
        let refused = rig.run(&off, "ledger").await;
        assert!(refused.refused && refused.text.starts_with("Not run: /swarm ledger. "), "{}", refused.text);
    }
}
