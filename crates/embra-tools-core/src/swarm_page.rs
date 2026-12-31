//! What the swarm page says and asks (embraOS-Epoch-Swarm, experimental):
//! the rules of the page that are no drawing. They are here, beside the
//! feed they read ([`crate::swarm`]), because this crate's tests are run
//! wherever the tree's are, and the page's own are not.
//!
//! The page holds no rule of the swarm. Which form may be asked when is
//! the brain's, and its sentence is shown; what an operator may do in an
//! epoch is the service's list (`can`). What is here is how those are
//! put on a page: which button a word of the list is, what it says for a
//! leader and for a member, which ones ask twice, what a judgment lets an
//! invited operator do, and the request each sends.

use serde::{Deserialize, Serialize};

use crate::swarm::{Doing, End, FrameView, InviteStanding, Invitation, Link, Member, PeerStanding, Phase, Role, Task, TaskState, Text, This, VerdictView, VerdictWord, GOAL_MAX};

/// One form of `/swarm`, in fields: the body of the page's request
/// (`POST /api/swarm`), which the web console reads and hands the brain
/// field for field (`embra.brain.SwarmCommandRequest`). A field that is
/// left out is empty; one the request does not have is refused.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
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
    /// A form of one word.
    pub fn of(verb: &str) -> Self {
        Ask { verb: verb.to_string(), ..Ask::default() }
    }

    /// A form with the word that follows it (`accept confirm`, `tools
    /// read-only`, a reason).
    pub fn with_text(verb: &str, text: &str) -> Self {
        Ask { text: text.to_string(), ..Ask::of(verb) }
    }

    /// A form that takes a second word to be carried out, with it.
    pub fn confirmed(verb: &str) -> Self {
        Ask { confirmed: true, ..Ask::of(verb) }
    }
}

/// The web console's answer to a request (`POST /api/swarm`): the
/// brain's sentence, or the sentence that says why it could not be asked.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Answer {
    pub ok: bool,
    pub message: String,
    /// A turn of the intelligence was started for the form: what follows
    /// is shown as it happens.
    pub started: bool,
}

/// How a request ended, for the line the page shows of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Carried out.
    Done,
    /// The brain refused it, and says why.
    Refused,
    /// It did not reach the brain, or its answer did not read.
    Failed,
}

/// What the page says of a request's end, of the answer's status and its
/// body when one read. Only a 200 whose body says so is a success: a
/// status the page does not know, and a body that does not read, are
/// failures and are said as such, never passed over.
pub fn said_of(status: u16, answer: Option<&Answer>) -> (Outcome, String) {
    let message = answer.map(|answer| answer.message.trim()).filter(|message| !message.is_empty());
    match (status, answer.map(|answer| answer.ok), message) {
        (200, Some(true), Some(message)) => (Outcome::Done, message.to_string()),
        (200, Some(true), None) => (Outcome::Done, "Done.".to_string()),
        (409, _, Some(message)) => (Outcome::Refused, message.to_string()),
        (413, _, _) => (Outcome::Failed, "Not sent: the request is larger than the web console takes.".to_string()),
        (423, _, _) => (Outcome::Failed, "Not sent: the console is locked.".to_string()),
        (_, _, Some(message)) => (Outcome::Failed, message.to_string()),
        (status, _, None) => (Outcome::Failed, format!("The web console answered {status}, and nothing was said with it.")),
    }
}

/// Where the swarm stands on this instance, as the web console's status
/// answer says it (`swarm`) to a page that has no swarm feed of its own:
/// the console's, on the other port.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Standing {
    pub phase: Phase,
    pub role: Role,
    /// The epoch's id, or nothing in none.
    pub epoch: String,
    /// This instance's operator holds its swarm turns (`/swarm pause` at a
    /// member): its own row of the epoch says so.
    pub paused_here: bool,
}

impl Standing {
    /// Of the feed's state.
    pub fn of(state: &crate::swarm::Snapshot) -> Self {
        Self {
            phase: state.phase,
            role: state.this.role,
            epoch: state.epoch.as_ref().map(|epoch| epoch.id.clone()).unwrap_or_default(),
            paused_here: state.epoch.is_some() && state.members.iter().any(|member| member.n == state.this.n && member.paused),
        }
    }
}

/// Where the display console's page goes by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Go {
    Stay,
    /// To the swarm page: this instance's conversation is the epoch's,
    /// and the console takes no message.
    ToSwarm,
    ToConsole,
}

/// Whether an epoch takes this instance's turns: it runs, is paused, or
/// this instance's swarm turns are held.
fn in_epoch(phase: Phase) -> bool {
    matches!(phase, Phase::Running | Phase::Paused | Phase::Suspended)
}

/// Whether this instance's console takes no message of an operator's: it
/// is a member, and its epoch's work goes on here. This is the brain's own
/// gate (`grpc_service/swarm.rs::hold`), which holds a message only while
/// the epoch runs for the instance: a pause of the epoch gives the console
/// back, and so does the operator's own hold of its swarm turns. The
/// service says "suspended" of an instance whose operator holds its turns
/// and of one whose intelligence has not reported yet: the first is told
/// by the instance's own row, and in the second the brain still holds.
pub fn console_is_the_swarms(standing: &Standing) -> bool {
    standing.role == Role::Member && matches!(standing.phase, Phase::Running | Phase::Suspended) && !standing.paused_here
}

/// The display console on the console's page. It goes to the swarm page
/// while its console takes no message of an operator's
/// ([`console_is_the_swarms`]): unless the operator came back from that
/// epoch's page by hand (`held`: the epoch's id), which is kept for that
/// epoch and no other. An invitation takes the display from nobody, the
/// leader's display stays where its operator works, and so does a
/// member's while its console is its operator's.
pub fn console_display_goes(standing: Option<&Standing>, held: Option<&str>) -> Go {
    match standing {
        Some(standing) if console_is_the_swarms(standing) && held != Some(standing.epoch.as_str()) => Go::ToSwarm,
        _ => Go::Stay,
    }
}

/// The display console on the swarm page. Where it came by itself it
/// goes back by itself once this instance is no member of an epoch any
/// more (it took the lead, or the epoch is put away), and when its
/// operator holds its swarm turns: the console is the operator's then, and
/// the page's pane takes no message. A pause of the epoch moves nothing:
/// the leader's to end, and often a moment. An epoch that ended stays
/// shown until its operator puts it away; while the swarm service does not
/// answer, or is starting, nothing is concluded. A display its operator
/// brought here stays.
pub fn swarm_display_goes(came_by_itself: bool, live: bool, standing: &Standing) -> Go {
    if !came_by_itself || !live {
        return Go::Stay;
    }
    match standing.phase {
        Phase::Ended | Phase::Starting => Go::Stay,
        phase if in_epoch(phase) && standing.role == Role::Member => {
            if standing.paused_here {
                Go::ToConsole
            } else {
                Go::Stay
            }
        }
        // An epoch it leads, or none: forming, invited, idle, off.
        _ => Go::ToConsole,
    }
}

/// The port of this machine's other door, as the browser reaches it. A
/// page knows the two doors by the ports the OS listens on (`here` its
/// own, `there` the other's) and the port it was itself reached at
/// (`reached`: the URL's, empty where it names none). Reached at its own
/// port, the other door is at its own too. Reached at another (one a
/// hypervisor or a router forwards: the launcher's second instance is on
/// 3445 and 3446 of its host), the other door is taken to be forwarded the
/// same distance away, which is the launcher's rule and the one guess a
/// page can make: the OS's own port there is another machine's door, or
/// nobody's. A URL without a port says nothing of a distance.
pub fn other_door_port(here: u16, there: u16, reached: &str) -> Option<u16> {
    if there == 0 {
        return None;
    }
    if reached.is_empty() {
        return Some(there);
    }
    let reached: u16 = reached.parse().ok()?;
    u16::try_from(i32::from(there) + i32::from(reached) - i32::from(here)).ok().filter(|port| *port != 0)
}

/// What the display's page was told when it was sent here, in its URL's
/// query: `auto=1` (it came by itself) and `held=<epoch>` (its operator
/// went back from that epoch's page by hand).
pub fn came_by_itself(search: &str) -> bool {
    search.split(['?', '&']).any(|pair| pair == "auto=1")
}

pub fn held_epoch(search: &str) -> Option<String> {
    let held = search.split(['?', '&']).find_map(|pair| pair.strip_prefix("held="))?;
    // An epoch's id as the pages show it: hex digits, and few.
    (!held.is_empty() && held.len() <= 64 && held.bytes().all(|b| b.is_ascii_hexdigit())).then(|| held.to_string())
}

/// What the display's page adds to the other page's URL: that it comes by
/// itself, or the epoch its operator leaves by hand.
pub fn display_extra(by_itself: bool, epoch: &str) -> String {
    if by_itself {
        "&auto=1".to_string()
    } else if epoch.is_empty() || !epoch.bytes().all(|b| b.is_ascii_hexdigit()) {
        String::new()
    } else {
        format!("&held={epoch}")
    }
}

/// What is said before the service's sentence on how the last forming or
/// invitation on an instance ended: on the page, and in `/swarm`.
pub const NOTE_LEAD: &str = "The last forming or invitation here ended without an epoch:";

/// Whether the page shows the note of the last forming or invitation that
/// ended without an epoch: not while this instance drafts a new epoch's
/// frame (`forming_since_ms`), which the page says instead, and an old
/// "ended without an epoch" above it reads as the new one's end.
pub fn note_shown(note: &str, forming_since_ms: u64) -> bool {
    !note.is_empty() && forming_since_ms == 0
}

/// A button of the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    /// The word of the service's list it is for, which names it on the
    /// page (a key, a class).
    pub word: &'static str,
    pub label: &'static str,
    /// What its second click says, for a control that asks twice: one
    /// that ends something, or cannot be taken back.
    pub sure: Option<&'static str>,
    /// It ends something for this instance or for every member: drawn in
    /// the colour that says so. Joining and taking the lead ask twice and
    /// end nothing.
    pub grave: bool,
    pub ask: Ask,
}

fn has(can: &[String], word: &str) -> bool {
    can.iter().any(|have| have == word)
}

/// The controls of the page as a whole, in the order they are drawn, of
/// what the service says this instance's operator may do now. Not among
/// them, because each is drawn where it belongs: the form of an epoch
/// (`form`), the answer to a charter ([`accept_controls`]), the answer to
/// a code (an invitation's row) and the removal of a member (its card).
pub fn controls(can: &[String], phase: Phase, role: Role) -> Vec<Control> {
    let leads = role == Role::Leader;
    let in_epoch = matches!(phase, Phase::Running | Phase::Paused | Phase::Suspended);
    let mut out = Vec::new();
    let mut add = |word: &'static str, label: &'static str, sure: Option<&'static str>, ask: Ask| {
        if has(can, word) {
            out.push(Control { word, label, sure, grave: matches!(word, "void" | "leave"), ask });
        }
    };
    add("open", "Take an invitation for five minutes", None, Ask::of("open"));
    add("start", "Start the epoch", None, Ask::of("start"));
    if leads {
        add("pause", "Pause the epoch's work", None, Ask::of("pause"));
        add("resume", "Resume the epoch's work", None, Ask::of("resume"));
    } else {
        add("pause", "Hold this instance's swarm turns", None, Ask::of("pause"));
        add("resume", "Take swarm turns again", None, Ask::of("resume"));
    }
    add("promote", "Lead the epoch from here", Some("Lead from here: the leader is gone"), Ask::confirmed("promote"));
    add("decline", "Decline the invitation", None, Ask::of("decline"));
    add("leave", "Leave the epoch", Some("Leave: this instance does not come back to it"), Ask::of("leave"));
    if in_epoch {
        add("void", "Void the epoch", Some("Void the epoch for every member"), Ask::confirmed("void"));
    } else {
        add("void", "Void what is formed", Some("Void it: every invitation ends"), Ask::confirmed("void"));
    }
    add("dismiss", "Put the epoch away", None, Ask::of("dismiss"));
    out
}

/// What an operator may answer a charter with, by what this instance's
/// soul made of it: an invited instance's operator joins the epoch, the
/// forming instance's (`leads`) accepts the charter it forms. A soul that
/// allows is answered with one click (the forming instance accepts that
/// by itself, and its service then lists no `accept`). One that was
/// unsure is answered on the operator's word, which is asked twice and
/// recorded as that. Where a native model was asked and gave no verdict
/// the soul is asked again, or the charter is answered on the operator's
/// word, asked twice as well. A judgment that could not be had is asked
/// for again and nothing else, and so is one that waits for the
/// operator's word. A refusal is not the operator's to waive, and while
/// the soul is being asked there is nothing to answer with.
pub fn accept_controls(can: &[String], verdict: Option<&VerdictView>, leads: bool) -> Vec<Control> {
    let Some(verdict) = verdict.filter(|_| has(can, "accept")) else { return Vec::new() };
    let control = |label: &'static str, sure: Option<&'static str>, ask: Ask| Control { word: "accept", label, sure, grave: false, ask };
    let again = control("Ask the soul again", None, Ask::of("accept"));
    match (verdict.word, leads) {
        (VerdictWord::Allow, false) => vec![control("Join the epoch", None, Ask::of("accept"))],
        (VerdictWord::Allow, true) => vec![control("Accept the charter", None, Ask::of("accept"))],
        (VerdictWord::Escalate, false) => vec![control("Join on my word", Some("The soul was unsure. Join on my word"), Ask::with_text("accept", "confirm"))],
        (VerdictWord::Escalate, true) => vec![control("Accept on my word", Some("The soul was unsure. Accept the charter on my word"), Ask::with_text("accept", "confirm"))],
        (VerdictWord::Unjudged, false) => vec![again, control("Join unjudged", Some("No model judged the charter. Join unjudged"), Ask::with_text("accept", "unjudged"))],
        (VerdictWord::Unjudged, true) => vec![again, control("Accept unjudged", Some("No model judged the charter. Accept it unjudged"), Ask::with_text("accept", "unjudged"))],
        (VerdictWord::NotHad, _) => vec![again],
        (VerdictWord::NotAsked, _) => vec![control("Ask the soul", None, Ask::of("accept"))],
        (VerdictWord::Refuse, _) => Vec::new(),
    }
}

/// What the page says of an invitation this instance accepted, and nothing
/// of any other. The invitation says which it is: what the instance may
/// still do does not, since an answer is taken back until the epoch begins.
pub fn accepted_line(invitation: Option<&Invitation>) -> Option<&'static str> {
    let accepted = invitation.is_some_and(|invitation| invitation.standing == InviteStanding::Accepted);
    accepted.then_some("This instance accepted. The epoch begins when its leader starts it; until then a decline takes the answer back.")
}

/// What the page says of a charter that waits for this instance's
/// answer, by what its soul made of it.
pub fn judgment_line(verdict: Option<&VerdictView>) -> &'static str {
    match verdict.map(|verdict| verdict.word) {
        None => "The charter is before this instance's soul. Its judgment is shown here when it is in.",
        Some(VerdictWord::Allow) => "This instance's soul allows the charter. Joining is yours to decide.",
        Some(VerdictWord::Escalate) => "This instance's soul was unsure of the charter. It is joined only on your word, and the record says so.",
        Some(VerdictWord::Unjudged) => "No model judged the charter: this instance's native model was asked and gave no usable verdict. Ask it again, or join on your word alone, and the record says that it was not judged. /swarm judge names another judge.",
        Some(VerdictWord::NotHad) => "No judgment of the charter came from this instance's soul: its judge could not be asked or gave no verdict, or the judgment was stopped. Nothing is joined without one: ask it again.",
        Some(VerdictWord::NotAsked) => "This instance's soul was not asked about this charter: it was asked about one of that machine's before, and a further one waits for your word. Ask it, or decline the invitation.",
        Some(VerdictWord::Refuse) => "This instance's soul refuses the charter. A refusal is not the operator's to waive: the charter is not joined.",
    }
}

/// What the page of the instance that forms an epoch says of its own
/// soul's judgment of the charter it forms. Where the soul allows or
/// refuses, the answer follows by itself: while the service still lists
/// `accept` it did not take that answer, and what is left to do is the
/// operator's.
pub fn leader_judgment_line(can: &[String], verdict: Option<&VerdictView>) -> &'static str {
    let answered = !has(can, "accept");
    match verdict.map(|verdict| verdict.word) {
        None => "The charter is before this instance's soul. Its judgment is shown here when it is in.",
        Some(VerdictWord::Allow) if answered => "This instance's soul allows the charter: it is accepted here.",
        Some(VerdictWord::Allow) => "This instance's soul allows the charter. It is not accepted yet: accept it here.",
        Some(VerdictWord::Escalate) => "This instance's soul was unsure of the charter. It is accepted only on your word, and the record says so.",
        Some(VerdictWord::Unjudged) => "No model judged the charter: this instance's native model was asked and gave no usable verdict. Ask it again, or accept the charter on your word alone, and the record says that it was not judged. /swarm judge names another judge.",
        Some(VerdictWord::NotHad) => "No judgment of the charter came from this instance's soul: its judge could not be asked or gave no verdict, or the judgment was stopped. Nothing is accepted without one: ask it again.",
        Some(VerdictWord::NotAsked) => "This instance's soul was not asked about the charter. Nothing is accepted without its judgment: ask it.",
        Some(VerdictWord::Refuse) if answered => "This instance's soul refuses the charter. A refusal is not the operator's to waive: what was being formed is ended.",
        Some(VerdictWord::Refuse) => "This instance's soul refuses the charter. A refusal is not the operator's to waive: the charter is not accepted here. Void what is formed.",
    }
}

/// What the start of an epoch this instance forms waits for, said under
/// its controls; None once it can be started. It can be once the charter
/// is written, this instance's own answer is in, and a machine that was
/// called accepted it; it begins with the machines that accepted.
pub fn start_waits_for(can: &[String], judgment: Option<&VerdictView>, charter: bool, any_accepted: bool) -> Option<String> {
    if has(can, "start") {
        return None;
    }
    if !charter {
        return Some("The charter is written once every machine that was called is paired, or out; then this instance's soul judges it.".to_string());
    }
    let own = has(can, "accept").then(|| match judgment.map(|verdict| verdict.word) {
        None => "this instance's soul, which is asked about the charter now",
        Some(VerdictWord::NotHad) => "this instance's soul, which gave no judgment: ask it again above",
        Some(VerdictWord::NotAsked) => "this instance's soul, which was not asked: ask it above",
        Some(_) => "your word on the charter, above",
    });
    let machine = "a machine that was called to accept it. The epoch begins with the machines that accepted";
    match (own, any_accepted) {
        (Some(own), true) => Some(format!("The start waits for {own}.")),
        (Some(own), false) => Some(format!("The start waits for {own}, and for {machine}.")),
        (None, false) => Some(format!("The start waits for {machine}.")),
        (None, true) => None,
    }
}

/// The answer to a pairing code: the machine by its whole id, which no
/// name stands in for, or by the address it was called at while it has
/// no id.
pub fn code_ask(row: &Invitation, same: bool) -> Ask {
    let machine = if row.peer.is_empty() { row.address.clone() } else { row.peer.clone() };
    Ask { verb: "code".to_string(), names: vec![machine], confirmed: same, ..Ask::default() }
}

/// Whether a member's card offers its removal: the leader's page, for a
/// member that is in the epoch and is not the leader's own instance.
pub fn may_expel(can: &[String], this: &This, member: &Member) -> bool {
    has(can, "expel") && this.role == Role::Leader && member.n != this.n && member.link != Link::Out
}

/// The removal of a member, by its name in the charter.
pub fn expel_ask(member: &Member) -> Ask {
    Ask { verb: "expel".to_string(), names: vec![member.name.clone()], confirmed: true, ..Ask::default() }
}

/// What the form of an epoch holds before it is sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Form {
    pub name: String,
    pub goal: String,
    /// Swarm turns an hour for each instance, as typed. Nothing is filled
    /// in: the bound is its operator's number.
    pub bound: String,
    /// The machines, in the order the lead passes in after this
    /// instance: a machine heard by its whole id, one that is not heard
    /// by its address or by its name under `.local`.
    pub machines: Vec<String>,
}

/// The members an epoch has at most, this instance among them
/// (`embra_boot::swarm::MAX_MEMBERS`; the brain refuses more).
pub const FORM_MEMBERS_MAX: usize = 16;

/// The request a form makes, or the sentence that says what it lacks.
/// The page says it beside the form before anything is sent; the brain
/// holds the same rules and more, and what it refuses it says itself.
pub fn form_ask(form: &Form) -> Result<Ask, &'static str> {
    let name = form.name.trim();
    if name.is_empty() {
        return Err("The epoch has no name yet.");
    }
    if name.contains(char::is_whitespace) {
        return Err("An epoch's name is one word.");
    }
    let goal = form.goal.trim();
    if goal.is_empty() {
        return Err("The epoch has no goal yet.");
    }
    if goal.chars().count() > GOAL_MAX {
        return Err("The goal is longer than 2,000 characters.");
    }
    let bound = form.bound.trim();
    if bound.is_empty() {
        return Err("The bound is not set: how many swarm turns an hour each instance may take. It is yours to choose.");
    }
    let Some(bound) = bound.parse::<u32>().ok().filter(|bound| *bound > 0) else {
        return Err("The bound is a whole number of swarm turns an hour, 1 or more.");
    };
    if form.machines.is_empty() {
        return Err("No machine is named for the epoch.");
    }
    if form.machines.len() >= FORM_MEMBERS_MAX {
        return Err("An epoch has 16 members at most, this instance among them.");
    }
    Ok(Ask { verb: "form".to_string(), names: form.machines.clone(), name: name.to_string(), text: goal.to_string(), number: bound, confirmed: false })
}

/// The page's three layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// One column under a bar of tabs; the conversation is one of them.
    Narrow,
    /// Two columns: what the epoch shows, and the conversation beside it.
    Wide,
    /// Three columns: the members, what passes between them, and the
    /// conversation.
    Broad,
}

/// The layout for a window's width, in pixels, and the page's scale of
/// its text (`--font-scale`): narrow when the width holds 768 pixels of
/// text at the default size or fewer, broad when it holds more than
/// 1,500. A stylesheet's own width rule cannot read the scale.
pub fn layout_for(width: f64, scale: f64) -> Layout {
    let scale = if scale.is_finite() && scale >= 1.0 { scale } else { 1.0 };
    let room = width / scale;
    if room <= 768.0 {
        Layout::Narrow
    } else if room <= 1500.0 {
        Layout::Wide
    } else {
        Layout::Broad
    }
}

/// Where the swarm stands on this instance, in a word or two. A state is
/// said in words everywhere on the page; its colour only repeats it.
pub fn phase_word(phase: Phase) -> &'static str {
    match phase {
        Phase::Off => "switched off",
        Phase::Starting => "starting",
        Phase::Idle => "in no epoch",
        Phase::Forming => "forming an epoch",
        Phase::Invited => "invited",
        Phase::Running => "running",
        Phase::Paused => "paused by the leader",
        Phase::Suspended => "held here",
        Phase::Ended => "ended",
    }
}

pub fn role_word(role: Role) -> &'static str {
    match role {
        Role::None => "in no epoch",
        Role::Leader => "leader",
        Role::Member => "member",
    }
}

pub fn link_word(link: Link) -> &'static str {
    match link {
        Link::Own => "this instance",
        Link::Up => "linked",
        Link::Lost => "not heard",
        Link::Out => "out of the epoch",
    }
}

/// What a member's intelligence is doing. `Away` is a brain that does not
/// answer: none is attached, or the one attached says so (its swarm turns'
/// model calls failed), and the word is true of both.
pub fn doing_word(doing: Doing) -> &'static str {
    match doing {
        Doing::Away => "no intelligence answers",
        Doing::Idle => "idle",
        Doing::Turn => "in a turn",
        Doing::Tool => "runs a tool",
    }
}

/// What a member's card says of its clock: nothing within a minute of
/// this machine's.
pub fn clock_word(minutes: i32) -> Option<String> {
    match minutes {
        0 => None,
        ahead if ahead > 0 => Some(format!("its clock is {ahead} min ahead of this machine's")),
        behind => Some(format!("its clock is {} min behind this machine's", behind.unsigned_abs())),
    }
}

/// What the page says of an epoch the brain says goes on, when nothing of
/// it is on this machine: its swarm directory was lost.
pub fn lost_word(epoch: &str) -> String {
    format!(
        "Epoch {epoch} is not on this machine any more: its swarm directory was lost. A member of the epoch hands it back once this machine has been unheard for five minutes, and this instance reads its own log back before it takes part again. Putting it away lets it go."
    )
}

/// What is said of a swarm service that runs and cannot store what it is
/// handed, by its own word `why`: on the page, on its pill, in `/swarm` and
/// to the intelligence.
pub fn store_fault_word(why: &str) -> String {
    format!(
        "The swarm service cannot store what it is handed now: {}. What this instance writes goes to the other members once it is on the disk, and waits here until then.",
        why.trim_end_matches('.')
    )
}

/// What the page says of an epoch this machine took back from `from`
/// after its swarm directory was lost, and while it reads its own log back.
pub fn taken_back_word(from: &str, reading: bool) -> String {
    if reading {
        format!("Taken back from {from} after this machine's swarm directory was lost: this instance reads its own log back from the members, and writes nothing and takes no swarm turn until it has.")
    } else {
        format!("Taken back from {from} after this machine's swarm directory was lost.")
    }
}

/// How many digits of a seal's digest the page's line shows: `/swarm
/// ledger` shows it whole.
pub const DIGEST_SHOWN: usize = 16;

/// The page's one line on the epoch's ledger: where it stands, how many
/// records this machine holds of it and how many of them are settled, and
/// the seal's digest once the ledger is sealed here.
pub fn ledger_word(line: &crate::swarm::LedgerLine) -> String {
    use crate::swarm::LedgerStand;
    let records = |n: u64| if n == 1 { "1 record".to_string() } else { format!("{n} records") };
    let held = format!("{} at this machine, {} settled", records(line.records), line.settled);
    match line.stand {
        LedgerStand::Open => format!("Ledger: open. {held}."),
        LedgerStand::Paused if line.closing => format!("Ledger: this instance closes it. The epoch's end is written once the members' ledgers are gathered. {held}."),
        LedgerStand::Paused => format!("Ledger: paused with the epoch's work, and takes no record. {held}."),
        LedgerStand::Sealed if line.digest.is_empty() => "Ledger: sealed by the epoch's end. This machine's ledger database has not taken the seal yet.".to_string(),
        LedgerStand::Sealed => {
            let digest: String = line.digest.chars().take(DIGEST_SHOWN).collect();
            let more = if line.digest.chars().count() > DIGEST_SHOWN { "\u{2026}" } else { "" };
            format!("Ledger: sealed at {}, the same at every member. Digest {digest}{more} (/swarm ledger shows it whole).", records(line.records))
        }
        LedgerStand::NotClosed => format!("Ledger: not closed. The epoch ended without a close, and each member keeps what it holds: {} at this machine.", records(line.records)),
    }
}

/// What a member's card says when this machine's last call to it failed on
/// its certificate's dates.
pub const DATES_REFUSED: &str = "Its certificate is not good by this machine's clock: one of the two clocks is off.";

/// This instance's build as the page shows it: an epoch's machines all run
/// one build. Where its service knows none, its release, and that it
/// forms and joins no epoch.
pub fn build_shown(build: &str, release: &str) -> String {
    if build.is_empty() { format!("{release}; its build is not known, and it forms and joins no epoch") } else { build.to_string() }
}

pub fn peer_word(standing: PeerStanding) -> &'static str {
    match standing {
        PeerStanding::Found => "heard; not open to an invitation",
        PeerStanding::Open => "takes an invitation now",
        PeerStanding::Known => "paired before: no code is asked here",
        PeerStanding::Busy => "in an epoch",
        PeerStanding::OtherBuild => "runs another build: named for no epoch here",
    }
}

/// Whether a machine that is heard can be named for an epoch now: one in
/// an epoch takes no invitation, and one of another build is named for
/// none (an epoch's machines all run one build). One that is neither open
/// nor known is named all the same: its operator may open it before the
/// epoch is formed, and the service says so when not.
pub fn invitable(standing: PeerStanding) -> bool {
    !matches!(standing, PeerStanding::Busy | PeerStanding::OtherBuild)
}

pub fn standing_word(standing: InviteStanding) -> &'static str {
    match standing {
        InviteStanding::Calling => "being called",
        InviteStanding::Pairing => "pairing",
        InviteStanding::Paired => "paired",
        InviteStanding::Proposed => "has the charter",
        InviteStanding::Accepted => "accepted",
        InviteStanding::Declined => "declined",
        InviteStanding::Failed => "failed",
    }
}

pub fn verdict_word(word: VerdictWord) -> &'static str {
    match word {
        VerdictWord::Allow => "its soul allows it",
        VerdictWord::Escalate => "its soul was unsure; joined on its operator's word",
        VerdictWord::Refuse => "its soul refuses it",
        VerdictWord::Unjudged => "not judged; joined on its operator's word",
        VerdictWord::NotHad => "its soul gave no judgment",
        VerdictWord::NotAsked => "its soul was not asked",
    }
}

/// What a member's card says of the charter. A card is drawn for every
/// machine the charter names: one that is in the epoch joined, and how is
/// said ([`verdict_word`]); one that is out of it declined, left or was
/// removed, and of a machine that declined nothing says "joined": its card
/// says what its soul made of the charter ([`judgment_word`]).
pub fn card_verdict_word(link: Link, word: VerdictWord) -> &'static str {
    if link == Link::Out { judgment_word(word) } else { verdict_word(word) }
}

/// A soul's judgment of a charter that is not answered yet, on the page
/// of the instance whose soul it is. [`verdict_word`] says how a member
/// joined; this says what the soul made of the charter.
pub fn judgment_word(word: VerdictWord) -> &'static str {
    match word {
        VerdictWord::Allow => "The soul allows the charter",
        VerdictWord::Escalate => "The soul is unsure of the charter",
        VerdictWord::Refuse => "The soul refuses the charter",
        VerdictWord::Unjudged => "No model judged the charter",
        VerdictWord::NotHad => "The soul gave no judgment",
        VerdictWord::NotAsked => "The soul was not asked",
    }
}

/// A text the feed holds in part, as the page says it: what is held, then
/// that the whole is longer, in the bytes its sender wrote.
pub fn shortened(text: &Text) -> String {
    if text.cut { format!("{} \u{2026} (shortened here: the whole is {} bytes)", text.text, text.bytes) } else { text.text.clone() }
}

/// The opening of a long text: its first `chars` characters, where it has
/// more. A soul's reason is shown so, its whole a press away.
pub fn opening(text: &str, chars: usize) -> Option<String> {
    (text.chars().count() > chars).then(|| text.chars().take(chars).collect())
}

pub fn task_word(state: TaskState) -> &'static str {
    match state {
        TaskState::Open => "open",
        TaskState::Reported => "reported",
        TaskState::Declined => "declined",
        TaskState::Answered => "answered",
    }
}

/// How many of the charter's machines are in the epoch: a row whose link
/// is out is a machine that left, was removed or never accepted, and is
/// counted with the members no longer.
pub fn members_in(members: &[Member]) -> usize {
    members.iter().filter(|member| member.link != Link::Out).count()
}

/// The members of an epoch that is over, each with its role, and after
/// them the machines the charter names that were out of it at the end. A
/// machine that never joined was listed as a member.
pub fn members_line(members: &[Member]) -> String {
    let named = |out: bool| -> Vec<String> {
        members
            .iter()
            .filter(|member| (member.link == Link::Out) == out)
            .map(|member| if out { member.name.clone() } else { format!("{} ({})", member.name, role_word(member.role)) })
            .collect()
    };
    match (named(false).join(", "), named(true).join(", ")) {
        (inside, out) if out.is_empty() => inside,
        (inside, out) if inside.is_empty() => format!("out of it at the end: {out}"),
        (inside, out) => format!("{inside}; out of it at the end: {out}"),
    }
}

/// The tasks of an epoch that is over, counted by how each stood: every
/// state has its count, so the counts are the tasks listed. A task whose
/// answers differ (`answered`) was in none of them.
pub fn tasks_line(tasks: &[Task]) -> String {
    let count = |state: TaskState| tasks.iter().filter(|task| task.state == state).count();
    format!(
        "{} reported, {} declined, {} answered in more than one way, {} open, of the ones the last entries tell of",
        count(TaskState::Reported),
        count(TaskState::Declined),
        count(TaskState::Answered),
        count(TaskState::Open)
    )
}

/// What became of a task with each member it was given to, in a line:
/// "boreas reported, cirrus declined; waiting for dogwood". None for a task
/// given to one member that has nothing more to say than its state.
pub fn task_answers_line(task: &Task, members: &[Member]) -> Option<String> {
    if task.answers.len() + task.waiting.len() <= 1 {
        return None;
    }
    let answered = task.answers.iter().map(|answer| format!("{} {}", name_of(members, answer.member), task_word(answer.state))).collect::<Vec<_>>().join(", ");
    let waiting = task.waiting.iter().map(|member| name_of(members, *member)).collect::<Vec<_>>().join(", ");
    Some(match (answered.is_empty(), waiting.is_empty()) {
        (false, false) => format!("{answered}; waiting for {waiting}"),
        (false, true) => answered,
        (true, _) => format!("waiting for {waiting}"),
    })
}

pub fn end_word(end: End) -> &'static str {
    match end {
        End::None => "not ended",
        End::Satisfied => "satisfied: the leader declared the goal met",
        End::Broken => "broken: the leader declared that the goal cannot be met",
        End::Voided => "voided by an operator",
    }
}

/// A member's name by its number, for an entry's author and whom it is
/// for: the charter's name, or the number where no row is held of it.
pub fn name_of(members: &[Member], n: u32) -> String {
    members.iter().find(|member| member.n == n).map_or_else(|| format!("member {n}"), |member| member.name.clone())
}

/// Whom an entry is for, as it is read: the members' names, or every
/// member.
pub fn to_whom(members: &[Member], to: &[u32]) -> String {
    if to.is_empty() {
        return "every member".to_string();
    }
    to.iter().map(|n| name_of(members, *n)).collect::<Vec<_>>().join(", ")
}

/// A length of time as it is read on a page: seconds under two minutes,
/// minutes under two hours, then hours, then days. `None` for a moment
/// that lies ahead of `now_ms`, which two machines' clocks can make of a
/// moment that has passed.
pub fn span(now_ms: u64, then_ms: u64) -> Option<String> {
    let ms = now_ms.checked_sub(then_ms)?;
    let s = ms / 1_000;
    Some(match s {
        0..=119 => format!("{s} s"),
        120..=7_199 => format!("{} min", s / 60),
        7_200..=172_799 => format!("{} h", s / 3_600),
        _ => format!("{} days", s / 86_400),
    })
}

/// An id as a page shows it: its first eight digits. The whole of it is
/// what a request names a machine by.
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// A pairing code spelled for a reader of the screen: its digits apart,
/// so that six digits are not read as one number.
pub fn spelled(code: &str) -> String {
    code.chars().map(String::from).collect::<Vec<_>>().join(" ")
}

/// A list of an epoch's tab (the wire, the tasks), which the feed keeps
/// oldest first, as the tab draws it: the newest `shown` of `rows`, the
/// newest on top, so that a row that arrives goes on top; and how many
/// earlier ones are not drawn, those past `shown` and the `dropped` the
/// feed itself left out.
pub fn newest_first<T>(rows: Vec<T>, shown: usize, dropped: u64) -> (Vec<T>, u64) {
    let hidden = rows.len().saturating_sub(shown);
    (rows.into_iter().skip(hidden).rev().collect(), hidden as u64 + dropped)
}

/// The frame as its tab draws it, newest first: its kinds of message by
/// the number each was given when it was added, which a kind keeps in
/// every later version of the frame (`embra_swarm::frame::numbered_after`,
/// [`crate::swarm::kind_number`]), the highest on top, whatever order a
/// version names them in; its shared terms, which have no number, in the
/// reverse of the frame's own order.
pub fn frame_newest_first(frame: &FrameView) -> FrameView {
    let mut kinds = frame.kinds.clone();
    kinds.sort_by_key(|kind| std::cmp::Reverse(kind.n));
    FrameView { version: frame.version, terms: frame.terms.iter().rev().cloned().collect(), kinds }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::{FrameKind, FrameTerm, Text};

    /// A task given to several members, or still owed by one, says what
    /// became of it with each: who reported, declined or answered, and
    /// whom it waits for. A task given to one member that answered it says
    /// no more than its state.
    #[test]
    fn each_member_a_task_was_given_to_is_said_by_what_it_answered() {
        use crate::swarm::{Task, TaskAnswer};
        let member = |n: u32, name: &str| Member { n, name: name.into(), ..Member::default() };
        let members = [member(1, "boreas"), member(2, "cirrus"), member(3, "dogwood")];
        let answer = |member: u32, state: TaskState| TaskAnswer { member, id: format!("{member}.4"), state };
        let task = |answers: Vec<TaskAnswer>, waiting: Vec<u32>| Task { id: "0.3".into(), answers, waiting, ..Task::default() };
        assert_eq!(
            task_answers_line(&task(vec![answer(1, TaskState::Reported), answer(2, TaskState::Declined)], vec![3]), &members).as_deref(),
            Some("boreas reported, cirrus declined; waiting for dogwood")
        );
        assert_eq!(task_answers_line(&task(Vec::new(), vec![1, 2]), &members).as_deref(), Some("waiting for boreas, cirrus"));
        assert_eq!(task_answers_line(&task(vec![answer(1, TaskState::Answered), answer(4, TaskState::Reported)], Vec::new()), &members).as_deref(), Some("boreas answered, member 4 reported"));
        assert_eq!(task_answers_line(&task(vec![answer(1, TaskState::Reported)], Vec::new()), &members), None, "one member, said by the state");
        assert_eq!(task_answers_line(&task(Vec::new(), vec![1]), &members), None);
    }

    /// The note of a forming that ended without an epoch gives way while
    /// this instance drafts a new one's frame: above the draft's card it
    /// read as the new forming's end.
    #[test]
    fn an_old_note_gives_way_while_this_instance_drafts() {
        assert!(note_shown("the turn that drafts its frame was stopped.", 0));
        assert!(!note_shown("the turn that drafts its frame was stopped.", 1_800_000_000_000));
        assert!(!note_shown("", 0));
    }

    /// The tabs draw newest first: the wire's newest rows, the newest on
    /// top, with a count of what is not drawn, and a row that arrives on
    /// top; the frame's kinds by their number, the highest on top whatever
    /// order the frame names them in, and its terms in the reverse of the
    /// frame's order.
    #[test]
    fn the_wire_the_tasks_and_the_frame_are_drawn_newest_first() {
        assert_eq!(newest_first(vec![1, 2, 3, 4, 5], 3, 0), (vec![5, 4, 3], 2));
        assert_eq!(newest_first(vec![1, 2], 80, 7), (vec![2, 1], 7), "what the feed left out is counted");
        assert_eq!(newest_first(Vec::<u8>::new(), 80, 0), (Vec::new(), 0));
        let mut rows = vec![1, 2, 3];
        rows.push(4);
        assert_eq!(newest_first(rows, usize::MAX, 0).0.first(), Some(&4), "a row that arrives is drawn on top");
        let kind = |n: u32, name: &str| FrameKind { n, name: name.into(), meaning: String::new(), by: 0, leader_only: false, answered: false, max_bytes: 0 };
        let term = |name: &str| FrameTerm { name: name.into(), meaning: String::new(), by: 0 };
        let frame = FrameView { version: 3, terms: vec![term("K7"), term("L2"), term("M1")], kinds: vec![kind(9, "audit-b"), kind(8, "challenge"), kind(10, "yield")] };
        let drawn = frame_newest_first(&frame);
        assert_eq!(drawn.version, 3);
        assert_eq!(drawn.kinds.iter().map(|kind| kind.n).collect::<Vec<_>>(), [10, 9, 8]);
        assert_eq!(drawn.terms.iter().map(|term| term.name.as_str()).collect::<Vec<_>>(), ["M1", "L2", "K7"]);
    }

    /// A text the feed holds in part says so, with the size of the whole;
    /// a long reason opens with its first characters, and a short one is
    /// all there is.
    #[test]
    fn a_text_held_in_part_says_so_and_a_long_reason_opens_with_its_first_characters() {
        let whole = Text { text: "The charter asks for one Arc.".into(), bytes: 29, cut: false };
        assert_eq!(shortened(&whole), "The charter asks for one Arc.");
        let part = Text { text: "The charter".into(), bytes: 1_055, cut: true };
        assert_eq!(shortened(&part), "The charter \u{2026} (shortened here: the whole is 1055 bytes)");
        assert_eq!(opening("abc", 3), None);
        assert_eq!(opening("abcd", 3).as_deref(), Some("abc"));
        assert_eq!(opening(&"語".repeat(5), 2).as_deref(), Some("語語"), "by characters, never bytes");
    }

    fn can(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    fn verdict(word: VerdictWord) -> VerdictView {
        VerdictView { word, reason: Text::default(), lines: Vec::new(), judge: String::new() }
    }

    /// The request's JSON, as the page writes it and the web console
    /// reads it: the brain's six fields under their own names, a field
    /// left out read as empty, and one the request does not have refused.
    #[test]
    fn the_pages_request_is_the_brains_six_fields_in_json() {
        let ask = Ask { verb: "form".into(), names: vec!["a0".repeat(32), "10.0.2.15:3447".into()], name: "atlas".into(), text: "Map the three archives.".into(), number: 12, confirmed: false };
        let json = serde_json::to_string(&ask).unwrap();
        assert_eq!(json, format!(r#"{{"verb":"form","names":["{}","10.0.2.15:3447"],"name":"atlas","text":"Map the three archives.","number":12,"confirmed":false}}"#, "a0".repeat(32)));
        assert_eq!(serde_json::from_str::<Ask>(&json).unwrap(), ask);
        assert_eq!(serde_json::from_str::<Ask>("{}").unwrap(), Ask::default());
        assert_eq!(serde_json::from_str::<Ask>(r#"{"verb":"pause"}"#).unwrap(), Ask::of("pause"));
        assert!(serde_json::from_str::<Ask>(r#"{"verb":"pause","session":"x"}"#).is_err());
        assert!(serde_json::from_str::<Ask>(r#"{"verb":"bound","number":"12"}"#).is_err());
        assert!(serde_json::from_str::<Ask>(r#"{"verb":"bound","number":-1}"#).is_err());
        assert_eq!(Ask::with_text("accept", "unjudged"), Ask { verb: "accept".into(), text: "unjudged".into(), ..Ask::default() });
        assert_eq!(Ask::confirmed("void"), Ask { verb: "void".into(), confirmed: true, ..Ask::default() });
    }

    /// The line the page shows of a request is the brain's sentence, and
    /// only a 200 that says so is a success: a refusal reads as a
    /// refusal, and what was not answered as that.
    #[test]
    fn only_an_answer_that_says_so_is_a_success() {
        let body = |ok: bool, message: &str| Answer { ok, message: message.into(), started: false };
        assert_eq!(said_of(200, Some(&body(true, "The epoch's work is paused."))), (Outcome::Done, "The epoch's work is paused.".to_string()));
        assert_eq!(said_of(200, Some(&body(true, "  "))), (Outcome::Done, "Done.".to_string()));
        assert_eq!(said_of(409, Some(&body(false, "This instance's soul refused the charter."))), (Outcome::Refused, "This instance's soul refused the charter.".to_string()));
        assert_eq!(said_of(429, Some(&body(false, "Another request is being carried out."))), (Outcome::Failed, "Another request is being carried out.".to_string()));
        assert_eq!(said_of(503, Some(&body(false, "The intelligence could not be asked."))).0, Outcome::Failed);
        // A 200 that does not say ok, or whose body does not read, is no success.
        assert_eq!(said_of(200, Some(&body(false, "Not run."))), (Outcome::Failed, "Not run.".to_string()));
        assert_eq!(said_of(200, None), (Outcome::Failed, "The web console answered 200, and nothing was said with it.".to_string()));
        assert_eq!(said_of(409, None).0, Outcome::Failed);
        assert_eq!(said_of(403, None), (Outcome::Failed, "The web console answered 403, and nothing was said with it.".to_string()));
        assert_eq!(said_of(413, None).1, "Not sent: the request is larger than the web console takes.");
        assert_eq!(said_of(423, None).1, "Not sent: the console is locked.");
        // The answer's JSON is the web console's.
        let read: Answer = serde_json::from_str(r#"{"ok":true,"message":"Done.","started":true}"#).unwrap();
        assert_eq!(read, Answer { ok: true, message: "Done.".into(), started: true });
        assert_eq!(serde_json::from_str::<Answer>("{}").unwrap(), Answer::default());
    }

    /// The display console of a member goes to the swarm page by itself
    /// and comes back by itself; an operator's own way back is kept for
    /// that epoch; an invitation and the leader's display move nothing.
    /// Both pages follow the brain's gate: the console takes no message
    /// while the epoch runs for the instance, and a pause gives it back.
    /// The display went to the swarm page in a paused epoch too, and the
    /// console's page said there that a message is not taken, while the
    /// brain took it (the second look at the swarm, 2026-12-17).
    #[test]
    fn a_members_display_goes_to_the_swarm_page_and_comes_back_with_the_epoch() {
        let standing = |phase: Phase, role: Role| Standing { phase, role, epoch: "3f9a1c2e77b0".into(), paused_here: false };
        let held_here = |phase: Phase| Standing { paused_here: true, ..standing(phase, Role::Member) };
        // Whose the console is.
        for phase in [Phase::Running, Phase::Suspended] {
            assert!(console_is_the_swarms(&standing(phase, Role::Member)), "{phase:?}: the brain holds a message");
            assert!(!console_is_the_swarms(&held_here(phase)), "{phase:?}: its operator holds its turns");
            assert!(!console_is_the_swarms(&standing(phase, Role::Leader)), "{phase:?}: the leader's operator works at the console");
        }
        assert!(!console_is_the_swarms(&standing(Phase::Paused, Role::Member)), "a pause of the epoch gives the console back");
        for phase in [Phase::Off, Phase::Starting, Phase::Idle, Phase::Forming, Phase::Invited, Phase::Ended] {
            assert!(!console_is_the_swarms(&standing(phase, Role::Member)), "{phase:?}");
        }
        // The console's page.
        assert_eq!(console_display_goes(None, None), Go::Stay, "nothing is known of the swarm");
        for phase in [Phase::Running, Phase::Suspended] {
            assert_eq!(console_display_goes(Some(&standing(phase, Role::Member)), None), Go::ToSwarm, "{phase:?}");
            assert_eq!(console_display_goes(Some(&held_here(phase)), None), Go::Stay, "its console is its operator's: {phase:?}");
            assert_eq!(console_display_goes(Some(&standing(phase, Role::Leader)), None), Go::Stay, "the leader's operator works at the console: {phase:?}");
            assert_eq!(console_display_goes(Some(&standing(phase, Role::Member)), Some("3f9a1c2e77b0")), Go::Stay, "its operator came back by hand: {phase:?}");
            assert_eq!(console_display_goes(Some(&standing(phase, Role::Member)), Some("0000aaaa0000")), Go::ToSwarm, "that was another epoch: {phase:?}");
        }
        for phase in [Phase::Off, Phase::Starting, Phase::Idle, Phase::Forming, Phase::Invited, Phase::Paused, Phase::Ended] {
            for role in [Role::None, Role::Member, Role::Leader] {
                assert_eq!(console_display_goes(Some(&standing(phase, role)), None), Go::Stay, "{phase:?} {role:?}");
            }
        }
        // The swarm page, where the display came by itself.
        for phase in [Phase::Running, Phase::Paused, Phase::Suspended] {
            assert_eq!(swarm_display_goes(true, true, &standing(phase, Role::Member)), Go::Stay, "{phase:?}");
            assert_eq!(swarm_display_goes(true, true, &standing(phase, Role::Leader)), Go::ToConsole, "it took the lead: {phase:?}");
        }
        for phase in [Phase::Running, Phase::Suspended] {
            assert_eq!(swarm_display_goes(true, true, &held_here(phase)), Go::ToConsole, "its operator holds its turns, and types at the console: {phase:?}");
        }
        assert_eq!(swarm_display_goes(true, true, &standing(Phase::Ended, Role::Member)), Go::Stay, "an epoch that ended stays shown until it is put away");
        assert_eq!(swarm_display_goes(true, true, &standing(Phase::Starting, Role::None)), Go::Stay, "a service that is starting says nothing of an epoch");
        for phase in [Phase::Idle, Phase::Forming, Phase::Invited, Phase::Off] {
            assert_eq!(swarm_display_goes(true, true, &standing(phase, Role::None)), Go::ToConsole, "the epoch is gone: {phase:?}");
        }
        // Brought here by its operator, or with a service that does not answer: it stays, whatever else is so.
        for phase in [Phase::Idle, Phase::Running, Phase::Ended] {
            for role in [Role::None, Role::Member, Role::Leader] {
                assert_eq!(swarm_display_goes(false, true, &standing(phase, role)), Go::Stay);
                assert_eq!(swarm_display_goes(true, false, &standing(phase, role)), Go::Stay);
            }
        }
        // The two pages never send the display to each other in turn.
        for phase in [Phase::Off, Phase::Starting, Phase::Idle, Phase::Forming, Phase::Invited, Phase::Running, Phase::Paused, Phase::Suspended, Phase::Ended] {
            for role in [Role::None, Role::Member, Role::Leader] {
                for paused_here in [false, true] {
                    let standing = Standing { paused_here, ..standing(phase, role) };
                    let both = (console_display_goes(Some(&standing), None), swarm_display_goes(true, true, &standing));
                    assert_ne!(both, (Go::ToSwarm, Go::ToConsole), "{standing:?}");
                }
            }
        }
        // A standing is read off the feed's state: the instance's own row says its operator's hold.
        let member = |n: u32, paused: bool| Member { n, paused, ..Member::default() };
        let state = crate::swarm::Snapshot {
            phase: Phase::Suspended,
            this: This { role: Role::Member, n: 2, ..This::default() },
            epoch: Some(crate::swarm::Epoch { id: "3f9a1c2e77b0".into(), ..Default::default() }),
            members: vec![member(1, false), member(2, true), member(3, false)],
            ..Default::default()
        };
        assert_eq!(Standing::of(&state), held_here(Phase::Suspended));
        let other = crate::swarm::Snapshot { members: vec![member(1, true), member(2, false)], ..state.clone() };
        assert_eq!(Standing::of(&other), standing(Phase::Suspended, Role::Member), "another member's hold is not this one's");
        assert_eq!(Standing::of(&crate::swarm::Snapshot::default()), Standing::default());
        // What one page tells the other in the URL.
        assert!(came_by_itself("?kiosk=1&auto=1") && came_by_itself("?auto=1") && !came_by_itself("?kiosk=1") && !came_by_itself("?auto=10") && !came_by_itself(""));
        assert_eq!(held_epoch("?kiosk=1&held=3f9a1c2e77b0"), Some("3f9a1c2e77b0".to_string()));
        for none in ["?kiosk=1", "?held=", "?held=not-hex", "?held=<script>", "?xheld=3f9a", ""] {
            assert_eq!(held_epoch(none), None, "{none}");
        }
        assert_eq!((display_extra(true, "3f9a"), display_extra(false, "3f9a"), display_extra(false, ""), display_extra(false, "a b")), ("&auto=1".to_string(), "&held=3f9a".to_string(), String::new(), String::new()));
        assert_eq!(held_epoch(&format!("?kiosk=1{}", display_extra(false, "3f9a1c2e77b0"))).as_deref(), Some("3f9a1c2e77b0"), "what one page writes the other reads");
        // The status answer's JSON.
        let read: Standing = serde_json::from_str(r#"{"phase":"suspended","role":"member","epoch":"3f9a1c2e77b0"}"#).unwrap();
        assert_eq!(read, standing(Phase::Suspended, Role::Member), "a status answer without the field says no hold");
        assert_eq!(serde_json::to_string(&held_here(Phase::Suspended)).unwrap(), r#"{"phase":"suspended","role":"member","epoch":"3f9a1c2e77b0","paused_here":true}"#);
    }

    /// The members' count and the ended view's list are of the machines in
    /// the epoch: a machine that declined, left or was removed has a row
    /// (its link is out), and was counted and listed as a member (the
    /// second look at the swarm, 2026-12-17).
    #[test]
    fn a_machine_that_is_out_is_not_counted_or_listed_as_a_member() {
        let member = |name: &str, role: Role, link: Link| Member { name: name.into(), role, link, ..Member::default() };
        let rows = [member("Embra", Role::Leader, Link::Own), member("Aspen", Role::Member, Link::Up), member("Cerulean", Role::Member, Link::Lost), member("Dorado", Role::Member, Link::Out)];
        assert_eq!(members_in(&rows), 3);
        assert_eq!(members_line(&rows), "Embra (leader), Aspen (member), Cerulean (member); out of it at the end: Dorado");
        assert_eq!(members_line(&rows[..3]), "Embra (leader), Aspen (member), Cerulean (member)");
        assert_eq!(members_line(&rows[3..]), "out of it at the end: Dorado");
        assert_eq!((members_in(&[]), members_line(&[])), (0, String::new()));
    }

    /// The ended view counts every task it lists. A task whose answers
    /// differ was counted nowhere: one task reported and two with a report
    /// and a decline each read "1 reported, 0 declined, 0 open" (the second
    /// look at the swarm, 2026-12-17).
    #[test]
    fn the_ended_views_counts_are_the_tasks_it_lists() {
        let task = |state: TaskState| Task { state, ..Task::default() };
        let tasks = [task(TaskState::Reported), task(TaskState::Answered), task(TaskState::Answered), task(TaskState::Open), task(TaskState::Declined), task(TaskState::Reported)];
        assert_eq!(tasks_line(&tasks), "2 reported, 1 declined, 2 answered in more than one way, 1 open, of the ones the last entries tell of");
        assert_eq!(tasks_line(&[]), "0 reported, 0 declined, 0 answered in more than one way, 0 open, of the ones the last entries tell of");
        // Whatever states a task may stand in, the counts are all of them.
        for state in [TaskState::Open, TaskState::Reported, TaskState::Declined, TaskState::Answered] {
            let line = tasks_line(&[task(state)]);
            let counted: usize = line.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<usize>().ok()).sum();
            assert_eq!(counted, 1, "{state:?}: {line}");
        }
    }

    /// A page links this machine's other door at the port the browser
    /// reaches it at. The link named the port the OS listens on: on the
    /// launcher's second instance, whose doors are 3445 and 3446 of the
    /// host, the swarm page's link to its console opened the first
    /// instance's (the second look at the swarm, 2026-12-17).
    #[test]
    fn the_other_door_is_linked_at_the_port_the_browser_reaches_it_at() {
        // Reached at the OS's own ports, from either door.
        assert_eq!(other_door_port(3346, 3345, "3346"), Some(3345));
        assert_eq!(other_door_port(3345, 3346, "3345"), Some(3346));
        // The launcher's second and third instances.
        assert_eq!(other_door_port(3346, 3345, "3446"), Some(3445));
        assert_eq!(other_door_port(3345, 3346, "3445"), Some(3446));
        assert_eq!(other_door_port(3345, 3346, "3545"), Some(3546));
        // Forwarded down as well as up.
        assert_eq!(other_door_port(3346, 3345, "346"), Some(345));
        // A URL without a port: the OS's own.
        assert_eq!(other_door_port(3346, 3345, ""), Some(3345));
        // No door, and nothing that is no port.
        assert_eq!(other_door_port(3346, 0, "3346"), None);
        assert_eq!(other_door_port(3346, 3345, "https"), None);
        assert_eq!(other_door_port(3345, 3346, "65535"), None, "past the last port");
        assert_eq!(other_door_port(3346, 3345, "1"), None, "port 0 is none");
    }

    /// The page's controls are the service's words, each a button that
    /// says what it does for the instance it is on, and the ones that end
    /// something or cannot be taken back ask twice.
    #[test]
    fn a_control_is_drawn_for_each_word_the_service_lists_and_for_no_other() {
        let of = |words: &[&str], phase: Phase, role: Role| controls(&can(words), phase, role).into_iter().map(|control| (control.word, control.label, control.sure.is_some(), control.ask)).collect::<Vec<_>>();
        assert_eq!(of(&[], Phase::Idle, Role::None), []);
        assert_eq!(of(&["form", "open"], Phase::Idle, Role::None), [("open", "Take an invitation for five minutes", false, Ask::of("open"))]);
        assert_eq!(
            of(&["void", "start"], Phase::Forming, Role::None),
            [("start", "Start the epoch", false, Ask::of("start")), ("void", "Void what is formed", true, Ask::confirmed("void"))]
        );
        // The forming instance's own answer is drawn beside its soul's judgment (`accept_controls`), not here.
        assert_eq!(of(&["void", "accept"], Phase::Forming, Role::None), [("void", "Void what is formed", true, Ask::confirmed("void"))]);
        assert_eq!(of(&["decline", "accept", "code"], Phase::Invited, Role::None), [("decline", "Decline the invitation", false, Ask::of("decline"))]);
        // The leader's page, and a member's: one word, and what it does for each.
        assert_eq!(
            of(&["void", "pause", "expel"], Phase::Running, Role::Leader),
            [("pause", "Pause the epoch's work", false, Ask::of("pause")), ("void", "Void the epoch", true, Ask::confirmed("void"))]
        );
        assert_eq!(of(&["void", "resume", "expel"], Phase::Paused, Role::Leader)[0], ("resume", "Resume the epoch's work", false, Ask::of("resume")));
        assert_eq!(
            of(&["leave", "promote", "void", "pause"], Phase::Running, Role::Member),
            [
                ("pause", "Hold this instance's swarm turns", false, Ask::of("pause")),
                ("promote", "Lead the epoch from here", true, Ask::confirmed("promote")),
                ("leave", "Leave the epoch", true, Ask::of("leave")),
                ("void", "Void the epoch", true, Ask::confirmed("void")),
            ]
        );
        assert_eq!(of(&["leave", "promote", "void", "resume"], Phase::Suspended, Role::Member)[0], ("resume", "Take swarm turns again", false, Ask::of("resume")));
        // A leader that no majority follows may void, and nothing else.
        assert_eq!(of(&["void"], Phase::Running, Role::Leader).len(), 1);
        assert_eq!(of(&["dismiss"], Phase::Ended, Role::Member), [("dismiss", "Put the epoch away", false, Ask::of("dismiss"))]);
        // What ends something is drawn as that: a void and a leave. Taking the lead asks twice and ends nothing.
        let grave = |words: &[&str], phase: Phase, role: Role| controls(&can(words), phase, role).into_iter().filter(|control| control.grave).map(|control| control.word).collect::<Vec<_>>();
        assert_eq!(grave(&["leave", "promote", "void", "pause"], Phase::Running, Role::Member), ["leave", "void"]);
        assert_eq!(grave(&["void", "start"], Phase::Forming, Role::None), ["void"]);
        assert!(controls(&can(&["leave", "promote", "void"]), Phase::Running, Role::Member).iter().all(|control| !control.grave || control.sure.is_some()), "what ends something asks twice");
        // A word of a later release is drawn as nothing, and a word the service does not list as nothing either.
        assert_eq!(of(&["teleport"], Phase::Running, Role::Leader), []);
        assert!(of(&["pause"], Phase::Running, Role::Leader).iter().all(|control| control.0 == "pause"));
    }

    /// An invitation that was accepted says so for as long as the epoch has
    /// not begun, whatever else its operator may still do: a decline takes
    /// the answer back.
    #[test]
    fn an_invitation_this_instance_accepted_says_so_until_the_epoch_begins() {
        let of = |standing| Invitation { standing, ..Invitation::default() };
        assert!(accepted_line(Some(&of(InviteStanding::Accepted))).is_some_and(|line| line.starts_with("This instance accepted.") && line.contains("a decline takes the answer back")));
        for standing in [InviteStanding::Calling, InviteStanding::Pairing, InviteStanding::Paired, InviteStanding::Proposed, InviteStanding::Declined, InviteStanding::Failed] {
            assert_eq!(accepted_line(Some(&of(standing))), None, "{standing:?}");
        }
        assert_eq!(accepted_line(None), None);
    }

    /// What an invited operator may answer with follows the soul's
    /// judgment: a refusal offers nothing, a judgment that is not in yet
    /// offers nothing, and joining without the soul's plain allowance is
    /// asked twice and said to the brain as what it is.
    #[test]
    fn a_charter_is_answered_by_what_the_soul_made_of_it() {
        let may = can(&["decline", "accept"]);
        let offered = |can: &[String], word: Option<VerdictWord>| accept_controls(can, word.map(verdict).as_ref(), false).into_iter().map(|control| (control.label, control.sure.is_some(), control.ask)).collect::<Vec<_>>();
        assert_eq!(offered(&may, None), [], "the soul is being asked");
        assert_eq!(offered(&may, Some(VerdictWord::Refuse)), [], "a refusal is not waived");
        assert_eq!(offered(&may, Some(VerdictWord::Allow)), [("Join the epoch", false, Ask::of("accept"))]);
        assert_eq!(offered(&may, Some(VerdictWord::Escalate)), [("Join on my word", true, Ask::with_text("accept", "confirm"))]);
        assert_eq!(offered(&may, Some(VerdictWord::Unjudged)), [("Ask the soul again", false, Ask::of("accept")), ("Join unjudged", true, Ask::with_text("accept", "unjudged"))]);
        assert_eq!(offered(&may, Some(VerdictWord::NotHad)), [("Ask the soul again", false, Ask::of("accept"))], "a judgment that could not be had is asked for again, and nothing joins without it");
        assert_eq!(offered(&may, Some(VerdictWord::NotAsked)), [("Ask the soul", false, Ask::of("accept"))], "one that waits for the operator's word is asked for, and nothing joins without it");
        // Answered already, or no charter: no button, whatever the judgment.
        assert_eq!(offered(&can(&["decline"]), Some(VerdictWord::Allow)), []);
        // And the line beside it says each case in words.
        let lines: Vec<&str> = [None, Some(VerdictWord::Allow), Some(VerdictWord::Escalate), Some(VerdictWord::Unjudged), Some(VerdictWord::Refuse), Some(VerdictWord::NotHad), Some(VerdictWord::NotAsked)]
            .into_iter()
            .map(|word| judgment_line(word.map(verdict).as_ref()))
            .collect();
        assert!(lines[6].contains("was not asked about this charter") && lines[6].contains("one of that machine's before") && lines[6].contains("Ask it, or decline"), "{}", lines[6]);
        assert!(lines[0].contains("before this instance's soul") && lines[1].contains("allows") && lines[2].contains("unsure") && lines[3].contains("not judged") && lines[4].contains("not the operator's to waive") && lines[5].contains("could not be asked"));
        assert_eq!(lines.iter().collect::<std::collections::BTreeSet<_>>().len(), 7);
    }

    /// The instance that forms an epoch answers its own charter by what
    /// its soul made of it, in its own words: accepted by itself where the
    /// soul allows, on its operator's word, asked twice, where the soul was
    /// unsure or no model judged, asked for again where the judgment could
    /// not be had, and never where the soul refuses. The line beside it
    /// says each case, and the hint what the start waits for.
    #[test]
    fn the_leaders_charter_is_answered_by_what_its_soul_made_of_it() {
        let may = can(&["void", "accept"]);
        let offered = |can: &[String], word: Option<VerdictWord>| accept_controls(can, word.map(verdict).as_ref(), true).into_iter().map(|control| (control.label, control.sure, control.ask)).collect::<Vec<_>>();
        assert_eq!(offered(&may, None), [], "the soul is being asked");
        assert_eq!(offered(&may, Some(VerdictWord::Refuse)), [], "a refusal is not waived");
        assert_eq!(offered(&may, Some(VerdictWord::Escalate)), [("Accept on my word", Some("The soul was unsure. Accept the charter on my word"), Ask::with_text("accept", "confirm"))]);
        assert_eq!(
            offered(&may, Some(VerdictWord::Unjudged)),
            [("Ask the soul again", None, Ask::of("accept")), ("Accept unjudged", Some("No model judged the charter. Accept it unjudged"), Ask::with_text("accept", "unjudged"))]
        );
        assert_eq!(offered(&may, Some(VerdictWord::NotHad)), [("Ask the soul again", None, Ask::of("accept"))]);
        assert_eq!(offered(&may, Some(VerdictWord::NotAsked)), [("Ask the soul", None, Ask::of("accept"))]);
        assert_eq!(offered(&may, Some(VerdictWord::Allow)), [("Accept the charter", None, Ask::of("accept"))], "listed only where accepting by itself failed");
        // Answered: the service lists no accept, and nothing is drawn.
        assert_eq!(offered(&can(&["void"]), Some(VerdictWord::Unjudged)), []);

        let lines: Vec<&str> = [None, Some(VerdictWord::Allow), Some(VerdictWord::Escalate), Some(VerdictWord::Unjudged), Some(VerdictWord::NotHad), Some(VerdictWord::Refuse), Some(VerdictWord::NotAsked)]
            .into_iter()
            .map(|word| leader_judgment_line(&can(&["void"]), word.map(verdict).as_ref()))
            .collect();
        assert!(lines[3].contains("not judged") && lines[3].contains("/swarm judge") && lines[3].contains("your word"), "{}", lines[3]);
        assert!(lines[1].contains("accepted here") && lines[4].contains("ask it again") && lines[5].contains("ended") && lines[6].contains("was not asked"));
        assert_eq!(lines.iter().collect::<std::collections::BTreeSet<_>>().len(), 7);
        // The answer that follows by itself is not in while the service lists `accept`: nothing is accepted then, and nothing ended.
        let open = |word| leader_judgment_line(&may, Some(&verdict(word)));
        assert!(open(VerdictWord::Allow).ends_with("It is not accepted yet: accept it here."));
        assert!(open(VerdictWord::Refuse).ends_with("the charter is not accepted here. Void what is formed."));

        // What the start waits for, by state.
        assert_eq!(start_waits_for(&can(&["void", "start"]), Some(&verdict(VerdictWord::Allow)), true, true), None);
        assert_eq!(start_waits_for(&can(&["void"]), None, false, false).unwrap(), "The charter is written once every machine that was called is paired, or out; then this instance's soul judges it.");
        assert_eq!(start_waits_for(&may, None, true, true).unwrap(), "The start waits for this instance's soul, which is asked about the charter now.");
        assert_eq!(
            start_waits_for(&may, Some(&verdict(VerdictWord::Unjudged)), true, false).unwrap(),
            "The start waits for your word on the charter, above, and for a machine that was called to accept it. The epoch begins with the machines that accepted."
        );
        assert!(start_waits_for(&may, Some(&verdict(VerdictWord::NotHad)), true, true).unwrap().contains("ask it again"));
        assert!(start_waits_for(&may, Some(&verdict(VerdictWord::NotAsked)), true, true).unwrap().contains("was not asked: ask it above"));
        assert_eq!(start_waits_for(&can(&["void"]), Some(&verdict(VerdictWord::Allow)), true, false).unwrap(), "The start waits for a machine that was called to accept it. The epoch begins with the machines that accepted.");
    }

    /// A code is answered for the machine it is shared with, named by its
    /// whole id; a member is removed by its name in the charter, from the
    /// leader's page alone, and never the leader's own instance.
    #[test]
    fn a_row_names_its_machine_and_a_card_its_member() {
        let row = Invitation { peer: "a1".repeat(32), name: "Aspen".into(), address: "192.0.2.111".into(), code: "042917".into(), asks_code: true, ..Invitation::default() };
        assert_eq!(code_ask(&row, true), Ask { verb: "code".into(), names: vec!["a1".repeat(32)], confirmed: true, ..Ask::default() });
        assert!(!code_ask(&row, false).confirmed);
        let by_address = Invitation { peer: String::new(), address: "10.0.2.15:3447".into(), ..row.clone() };
        assert_eq!(code_ask(&by_address, true).names, ["10.0.2.15:3447"]);

        let this = This { role: Role::Leader, n: 0, ..This::default() };
        let member = |n: u32, link: Link| Member { n, name: format!("m{n}"), link, ..Member::default() };
        let may = can(&["void", "pause", "expel"]);
        assert!(may_expel(&may, &this, &member(1, Link::Up)));
        assert!(may_expel(&may, &this, &member(2, Link::Lost)), "a member that is not heard is the one to remove");
        assert!(!may_expel(&may, &this, &member(0, Link::Own)), "the leader does not remove itself");
        assert!(!may_expel(&may, &this, &member(3, Link::Out)), "it is out already");
        assert!(!may_expel(&can(&["void"]), &this, &member(1, Link::Up)), "a leader that no majority follows removes nobody");
        assert!(!may_expel(&may, &This { role: Role::Member, n: 2, ..This::default() }, &member(1, Link::Up)));
        assert_eq!(expel_ask(&member(1, Link::Up)), Ask { verb: "expel".into(), names: vec!["m1".into()], confirmed: true, ..Ask::default() });
    }

    /// The form says what it lacks before anything is sent, and the bound
    /// is never filled in for its operator.
    #[test]
    fn the_form_of_an_epoch_asks_for_every_part_and_fills_in_none() {
        let whole = Form { name: " atlas ".into(), goal: "  Map the three archives.\nSay where they disagree. ".into(), bound: " 12 ".into(), machines: vec!["a1".repeat(32), "10.0.2.15".into()] };
        assert_eq!(
            form_ask(&whole),
            Ok(Ask { verb: "form".into(), names: vec!["a1".repeat(32), "10.0.2.15".into()], name: "atlas".into(), text: "Map the three archives.\nSay where they disagree.".into(), number: 12, confirmed: false })
        );
        let lacking = |change: &dyn Fn(&mut Form)| {
            let mut form = whole.clone();
            change(&mut form);
            form_ask(&form).unwrap_err()
        };
        assert_eq!(form_ask(&Form::default()).unwrap_err(), "The epoch has no name yet.");
        assert_eq!(lacking(&|form| form.name = "two words".into()), "An epoch's name is one word.");
        assert_eq!(lacking(&|form| form.goal = " \n ".into()), "The epoch has no goal yet.");
        assert_eq!(lacking(&|form| form.goal = "語".repeat(GOAL_MAX + 1)), "The goal is longer than 2,000 characters.");
        assert!(form_ask(&Form { goal: "語".repeat(GOAL_MAX), ..whole.clone() }).is_ok());
        assert!(lacking(&|form| form.bound = String::new()).starts_with("The bound is not set"));
        for no_number in ["0", "-3", "twelve", "1.5", "99999999999"] {
            assert_eq!(lacking(&|form| form.bound = no_number.into()), "The bound is a whole number of swarm turns an hour, 1 or more.", "{no_number}");
        }
        assert_eq!(lacking(&|form| form.machines.clear()), "No machine is named for the epoch.");
        assert_eq!(lacking(&|form| form.machines = (0..16).map(|n| format!("10.0.0.{n}")).collect()), "An epoch has 16 members at most, this instance among them.");
        assert!(form_ask(&Form { machines: (0..15).map(|n| format!("10.0.0.{n}")).collect(), ..whole }).is_ok());
        assert_eq!(Form::default().bound, "", "nothing is filled in");
    }

    /// The layout follows the room there is for text: the width over the
    /// page's scale.
    #[test]
    fn the_layout_is_narrow_where_the_width_holds_768_pixels_of_text_or_fewer() {
        assert_eq!(layout_for(1920.0, 1.0), Layout::Broad);
        assert_eq!(layout_for(1501.0, 1.0), Layout::Broad);
        assert_eq!(layout_for(1500.0, 1.0), Layout::Wide);
        assert_eq!(layout_for(769.0, 1.0), Layout::Wide);
        assert_eq!(layout_for(768.0, 1.0), Layout::Narrow);
        assert_eq!(layout_for(390.0, 1.0), Layout::Narrow);
        // Larger text needs more room: a window of 1100 pixels at a scale of 1.6 is 687 of text,
        // and one of 1920 is 1200.
        assert_eq!(layout_for(1100.0, 1.6), Layout::Narrow);
        assert_eq!(layout_for(1300.0, 1.6), Layout::Wide);
        assert_eq!(layout_for(1920.0, 1.6), Layout::Wide);
        // The scale is never under 1, and one that does not read is 1.
        for scale in [0.5, 0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(layout_for(800.0, scale), Layout::Wide, "{scale}");
        }
    }

    /// Every state has a word of its own on the page: a reader who sees
    /// no colour is told the same.
    #[test]
    fn every_state_is_said_in_a_word_of_its_own() {
        fn distinct<const N: usize>(words: [&str; N]) {
            assert!(words.iter().all(|word| !word.is_empty()));
            assert_eq!(words.iter().collect::<std::collections::BTreeSet<_>>().len(), N, "{words:?}");
        }
        distinct([Phase::Off, Phase::Starting, Phase::Idle, Phase::Forming, Phase::Invited, Phase::Running, Phase::Paused, Phase::Suspended, Phase::Ended].map(phase_word));
        distinct([Role::None, Role::Leader, Role::Member].map(role_word));
        distinct([Link::Own, Link::Up, Link::Lost, Link::Out].map(link_word));
        distinct([Doing::Away, Doing::Idle, Doing::Turn, Doing::Tool].map(doing_word));
        // A brain that is attached and does not answer is away too: the word is true of both.
        assert_eq!(doing_word(Doing::Away), "no intelligence answers");
        distinct([PeerStanding::Found, PeerStanding::Open, PeerStanding::Known, PeerStanding::Busy, PeerStanding::OtherBuild].map(peer_word));
        distinct(
            [InviteStanding::Calling, InviteStanding::Pairing, InviteStanding::Paired, InviteStanding::Proposed, InviteStanding::Accepted, InviteStanding::Declined, InviteStanding::Failed].map(standing_word),
        );
        const VERDICTS: [VerdictWord; 6] = [VerdictWord::Allow, VerdictWord::Escalate, VerdictWord::Refuse, VerdictWord::Unjudged, VerdictWord::NotHad, VerdictWord::NotAsked];
        distinct(VERDICTS.map(verdict_word));
        distinct(VERDICTS.map(judgment_word));
        // A judgment that is not answered yet says nothing of joining.
        assert!(VERDICTS.into_iter().all(|word| !judgment_word(word).contains("joined")));
        // Nor does the card of a machine that is out of the epoch: it may have declined. A member's says how it joined.
        for word in VERDICTS {
            assert!(!card_verdict_word(Link::Out, word).contains("joined"), "{word:?}");
            for link in [Link::Own, Link::Up, Link::Lost] {
                assert_eq!(card_verdict_word(link, word), verdict_word(word), "{link:?} {word:?}");
            }
        }
        distinct([TaskState::Open, TaskState::Reported, TaskState::Declined, TaskState::Answered].map(task_word));
        distinct([End::None, End::Satisfied, End::Broken, End::Voided].map(end_word));
        assert!([PeerStanding::Found, PeerStanding::Open, PeerStanding::Known].into_iter().all(invitable) && !invitable(PeerStanding::Busy));
        // An epoch's machines all run one build: one of another is named
        // for none, and this instance's build is said, or that it knows
        // none and forms nothing.
        assert!(!invitable(PeerStanding::OtherBuild));
        assert_eq!(build_shown("0.36.0-phase2 0a1b2c3d4e", "0.36.0-phase2"), "0.36.0-phase2 0a1b2c3d4e");
        assert_eq!(build_shown("", "0.36.0-phase2"), "0.36.0-phase2; its build is not known, and it forms and joins no epoch");
    }

    /// A clock that is apart is said in whole minutes, ahead or behind,
    /// and one within a minute of this machine's is not said.
    #[test]
    fn a_clock_that_is_apart_is_said_in_whole_minutes() {
        assert_eq!(clock_word(0), None);
        assert_eq!(clock_word(3).as_deref(), Some("its clock is 3 min ahead of this machine's"));
        assert_eq!(clock_word(-1).as_deref(), Some("its clock is 1 min behind this machine's"));
        assert_eq!(clock_word(i32::MIN).as_deref(), Some("its clock is 2147483648 min behind this machine's"));
    }

    /// An epoch lost here, and one taken back, are said in the page's own
    /// words: what comes next, and what the operator may do.
    #[test]
    fn a_lost_epoch_and_one_taken_back_are_said_with_what_comes_next() {
        assert!(lost_word("3f9a1c2e77b0").starts_with("Epoch 3f9a1c2e77b0 is not on this machine any more: its swarm directory was lost. A member of the epoch hands it back once this machine has been unheard for five minutes"));
        assert!(lost_word("3f9a1c2e77b0").ends_with("Putting it away lets it go."));
        assert_eq!(taken_back_word("Aspen", false), "Taken back from Aspen after this machine's swarm directory was lost.");
        assert!(taken_back_word("Aspen", true).ends_with("writes nothing and takes no swarm turn until it has."));
    }

    #[test]
    fn names_spans_and_ids_read_as_an_operator_reads_them() {
        let members = vec![Member { n: 0, name: "Embra".into(), ..Member::default() }, Member { n: 2, name: "Cerulean".into(), ..Member::default() }];
        assert_eq!((name_of(&members, 2), name_of(&members, 1)), ("Cerulean".to_string(), "member 1".to_string()));
        assert_eq!(to_whom(&members, &[]), "every member");
        assert_eq!(to_whom(&members, &[2, 0, 5]), "Cerulean, Embra, member 5");

        let at = |seconds: u64| span(1_000_000_000, 1_000_000_000 - seconds * 1_000).unwrap();
        assert_eq!([at(0), at(59), at(119), at(120), at(7_199), at(7_200), at(172_799), at(172_800)], ["0 s", "59 s", "119 s", "2 min", "119 min", "2 h", "47 h", "2 days"]);
        assert_eq!(span(1_000, 2_000), None, "a moment another machine's clock puts ahead of this one's");

        assert_eq!(short_id(&"a1b2c3d4e5".repeat(6)), "a1b2c3d4");
        assert_eq!(short_id("a1"), "a1");
        assert_eq!(spelled("042917"), "0 4 2 9 1 7");
        assert_eq!(spelled(""), "");
    }

    /// The page's line on the epoch's ledger: where it stands, how many
    /// records this machine holds and how many are settled, a close that
    /// is under way, and the seal's digest cut to its first digits.
    #[test]
    fn the_ledgers_line_says_where_it_stands_what_is_held_and_the_seals_digest() {
        use crate::swarm::{LedgerLine, LedgerStand};
        let line = |stand: LedgerStand, closing: bool, records: u64, settled: u64, digest: &str| LedgerLine { stand, closing, records, settled, digest: digest.to_string(), ..Default::default() };
        assert_eq!(ledger_word(&line(LedgerStand::Open, false, 7, 5, "")), "Ledger: open. 7 records at this machine, 5 settled.");
        assert_eq!(ledger_word(&line(LedgerStand::Open, false, 1, 0, "")), "Ledger: open. 1 record at this machine, 0 settled.");
        assert_eq!(ledger_word(&line(LedgerStand::Paused, false, 7, 7, "")), "Ledger: paused with the epoch's work, and takes no record. 7 records at this machine, 7 settled.");
        assert_eq!(
            ledger_word(&line(LedgerStand::Paused, true, 7, 7, "")),
            "Ledger: this instance closes it. The epoch's end is written once the members' ledgers are gathered. 7 records at this machine, 7 settled."
        );
        let digest = "2d35a2a8c8be0123456789abcdef0123456789abcdef0123456789abcdef0123";
        assert_eq!(ledger_word(&line(LedgerStand::Sealed, false, 7, 7, digest)), "Ledger: sealed at 7 records, the same at every member. Digest 2d35a2a8c8be0123\u{2026} (/swarm ledger shows it whole).");
        assert_eq!(ledger_word(&line(LedgerStand::Sealed, false, 1, 1, "2d35")), "Ledger: sealed at 1 record, the same at every member. Digest 2d35 (/swarm ledger shows it whole).");
        assert_eq!(ledger_word(&line(LedgerStand::Sealed, false, 7, 7, "")), "Ledger: sealed by the epoch's end. This machine's ledger database has not taken the seal yet.");
        assert_eq!(ledger_word(&line(LedgerStand::NotClosed, false, 4, 2, "")), "Ledger: not closed. The epoch ended without a close, and each member keeps what it holds: 4 records at this machine.");
    }
}
