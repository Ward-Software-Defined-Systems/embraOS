//! `/swarm`: what the operator asks, read into one type, and what it comes
//! to where the swarm stands.
//!
//! The console's line and the swarm page's controls both become an
//! [`Action`] ([`parse`], [`from_request`]); [`plan`] then says what an
//! action comes to on this instance now: a [`Step`] for
//! `grpc_service/swarm.rs` to carry out, or the sentence that says why it
//! is not run and what to do instead. Both are pure. What the swarm
//! service itself refuses (a machine that cannot be reached, a code that
//! was confirmed already) is the service's to say: the plan passes the act
//! on and the service's sentence is the answer.

use embra_common::proto::swarm::control_request::Control;

use super::{Off, Pause, Place, Role, Standing, SwarmSettings, ToolPolicy};
use crate::network::Reply;

/// The command's forms, as `/swarm help` and a line that is none of them
/// are answered.
pub(crate) const USAGE: &str = "/swarm                      Where the swarm stands on this instance.\n\
  /swarm on | off            Switch embraOS-Epoch-Swarm (experimental) on or off here: the swarm's links and bus run only while it is on.\n\
  /swarm peers               The embraOS instances heard on the network, and the machines this one was paired with.\n\
  /swarm forget <machine>    Take a machine off the ones this instance was paired with, by its name or the first digits of its id: an invitation between the two needs a pairing code again.\n\
  /swarm open                Take an invitation for the next five minutes.\n\
  /swarm bound [<n>]         The swarm turns an hour each instance runs in an epoch formed here. Nothing is formed without it.\n\
  /swarm invite <machine>…   Name the machines for the epoch formed next, by the name /swarm peers shows, by its address or by its name under .local; blank lists them, clear forgets them. The lead passes in this order.\n\
  /swarm order [<machine>…]  Put the machines named into another order, the one the lead passes in after this instance; blank shows the order.\n\
  /swarm form <name> <goal>  Form an epoch with this instance as its leader: the intelligence drafts the frame, then the machines are called.\n\
  /swarm code confirm|reject [<machine>]   The pairing code is the same on both machines' pages, or it is not.\n\
  /swarm charter | frame     The charter before this instance or of its epoch; the epoch's frame.\n\
  /swarm accept | decline    Answer the charter: accept joins what this instance's soul allowed, and asks the soul where no judgment is in. accept confirm joins after the soul was unsure; accept unjudged joins where a native model was asked and gave no usable verdict. decline takes an acceptance back until the epoch begins.\n\
  /swarm start               Begin the epoch with the machines that accepted.\n\
  /swarm pause | resume      The leader: the epoch's work. A member: this instance's own swarm turns, which gives its consoles back.\n\
  /swarm leave [<reason>]    A member leaves the epoch.\n\
  /swarm promote confirm     At a member: this instance takes the lead on its operator's word.\n\
  /swarm expel <member> confirm [<reason>]   The leader removes a member.\n\
  /swarm void confirm [<note>]   End the epoch for every member. Without an epoch: end what is being formed.\n\
  /swarm dismiss             Put an ended epoch away.\n\
  /swarm ledger              Where the epoch's ledger stands: its streams, each member's database, the ledgers this machine holds.\n\
  /swarm ledger grant <machine> [<epoch>] [at <address>]   A machine this one was paired with may read a sealed ledger this machine holds: the epoch by the first digits of its id, or the one this instance is in.\n\
  /swarm ledger fetch <machine> <epoch> [at <address>]     Read a sealed ledger that machine granted this one: the epoch by its id whole, as that machine's /swarm ledger shows it.\n\
  /swarm tools [read-only|all]   What a swarm turn's tools may do on this instance.\n\
  /swarm enrich [on|off]     Whether a swarm turn here is handed what this instance's memory holds of its work.\n\
  /swarm judge [<provider>|none]   The provider that judges a charter, whichever model leads; with none named, the active one.\n\
  /swarm roll [<turns>|auto [<share>]|off|now]  An epoch's session here goes on in a new one once it holds this many turns, as /sessions counts them, and with auto by how full the model's context window is (at 80% of it, or the share named, and when a local model server refuses a request for its size): at whichever comes first where both are set. off ends both; now moves it on at once.";

/// How a charter is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Accept {
    /// Join what the soul allowed; where no judgment is in, have the soul
    /// asked.
    Judged,
    /// Join after the soul was unsure: the operator's word.
    Confirm,
    /// Join where a native model was asked and gave no usable verdict: the
    /// operator's word, recorded as such.
    Unjudged,
}

/// The machines named for the epoch that is formed next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Invites {
    List,
    Add(Vec<String>),
    Clear,
}

/// A setting that is shown (`None`) or set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Judge {
    Show,
    /// No provider is named any more.
    Clear,
    Name(String),
}

/// The size at which an epoch's session goes on in a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Roll {
    Show,
    /// None is set any more: only the model's context window rolls it over.
    Off,
    /// At this many turns, as `/sessions` counts them.
    At(u32),
    /// No size: the epoch's session goes on in a new one at once, by its
    /// operator's word. What is set stays as it is.
    Now,
    /// By how full the model's context window is: at this share of it, in
    /// hundredths, and when the model server refuses a request for its
    /// size. Beside a size where one is set.
    Auto(u32),
}

/// What is asked of the epoch's ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ledger {
    /// Where it stands.
    Show,
    /// A machine this one was paired with may read a sealed ledger this
    /// machine holds: the epoch by the first digits of its id, or none for
    /// the one this instance is in; `at` where the machine is reached when
    /// it is not heard here.
    Grant { machine: String, epoch: Option<String>, at: Option<String> },
    /// A sealed ledger that machine granted this one is read from it: the
    /// epoch by its id whole.
    Fetch { machine: String, epoch: String, at: Option<String> },
}

/// What follows `grant` or `fetch`: the machine, the epoch when one is
/// named, and where the machine is reached when that is said.
fn shared(rest: &str) -> Result<(String, Option<String>, Option<String>), &'static str> {
    let mut words = rest.split_whitespace();
    let Some(machine) = words.next() else { return Err("it names the machine") };
    let mut next = words.next();
    let epoch = match next {
        Some(word) if word != "at" => {
            next = words.next();
            Some(word.to_string())
        }
        _ => None,
    };
    let at = match next {
        None => None,
        Some("at") => match (words.next(), words.next()) {
            (Some(address), None) => Some(address.to_string()),
            _ => return Err("at takes one address after it"),
        },
        Some(_) => return Err("after the epoch comes at <address>, or nothing"),
    };
    Ok((machine.to_string(), epoch, at))
}

/// What the operator asks of the swarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Show,
    Help,
    /// On, or off; off in an epoch takes its `confirm`.
    Switch { on: bool, confirmed: bool },
    Peers,
    /// A machine this instance was paired with is one no more.
    Forget(String),
    Open,
    Bound(Option<u32>),
    Tools(Option<ToolPolicy>),
    /// Whether a swarm turn is enriched; none shows it.
    Enrich(Option<bool>),
    Judge(Judge),
    Roll(Roll),
    Invite(Invites),
    /// The machines named for the epoch formed next, in another order;
    /// none shows the order.
    Order(Vec<String>),
    Form { name: String, goal: String },
    Code { same: bool, machine: Option<String> },
    Charter,
    Frame,
    Accept(Accept),
    Decline(String),
    Start,
    Pause,
    Resume,
    Leave(String),
    Promote { confirmed: bool },
    Expel { member: String, confirmed: bool, reason: String },
    Void { confirmed: bool, note: String },
    Dismiss,
    Ledger(Ledger),
}

/// Why a line is no form of the command: the sentence, which the usage
/// follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotAForm(pub String);

const FORGETS_ONE: &str = "/swarm forget takes one machine: its name, or the first digits of its id, as /swarm peers shows them";

fn not(text: impl Into<String>) -> Result<Action, NotAForm> {
    Err(NotAForm(text.into()))
}

/// The first word of `text` and what follows it.
fn word(text: &str) -> (&str, &str) {
    let text = text.trim();
    match text.split_once(char::is_whitespace) {
        Some((first, rest)) => (first, rest.trim()),
        None => (text, ""),
    }
}

/// `text` without a leading `confirm`, and whether it had one.
fn confirmed(text: &str) -> (bool, &str) {
    match word(text) {
        ("confirm", rest) => (true, rest),
        _ => (false, text.trim()),
    }
}

/// What the words after `/swarm` ask.
pub(crate) fn parse(args: &str) -> Result<Action, NotAForm> {
    let (first, rest) = word(args);
    let alone = |action: Action| if rest.is_empty() { Ok(action) } else { not(format!("/swarm {first} takes nothing after it")) };
    match first {
        "" => Ok(Action::Show),
        "help" => alone(Action::Help),
        "on" => alone(Action::Switch { on: true, confirmed: false }),
        "off" => match rest {
            "" => Ok(Action::Switch { on: false, confirmed: false }),
            "confirm" => Ok(Action::Switch { on: false, confirmed: true }),
            _ => not("/swarm off takes confirm after it, or nothing"),
        },
        "peers" => alone(Action::Peers),
        "forget" => match rest {
            machine if !machine.is_empty() && !machine.contains(char::is_whitespace) => Ok(Action::Forget(machine.to_string())),
            _ => not(FORGETS_ONE),
        },
        "open" => alone(Action::Open),
        "bound" => match rest {
            "" => Ok(Action::Bound(None)),
            number => match number.parse::<u32>() {
                Ok(n) if n >= 1 && number.bytes().all(|b| b.is_ascii_digit()) => Ok(Action::Bound(Some(n))),
                _ => not("the bound is a number of swarm turns an hour, 1 or more: /swarm bound 20"),
            },
        },
        "tools" => match rest {
            "" => Ok(Action::Tools(None)),
            policy => match ToolPolicy::parse(policy) {
                Some(policy) => Ok(Action::Tools(Some(policy))),
                None => not("/swarm tools takes read-only or all"),
            },
        },
        "enrich" => match rest {
            "" => Ok(Action::Enrich(None)),
            "on" => Ok(Action::Enrich(Some(true))),
            "off" => Ok(Action::Enrich(Some(false))),
            _ => not("/swarm enrich takes on or off"),
        },
        "judge" => match rest {
            "" => Ok(Action::Judge(Judge::Show)),
            "none" => Ok(Action::Judge(Judge::Clear)),
            name if !name.contains(char::is_whitespace) => Ok(Action::Judge(Judge::Name(name.to_string()))),
            _ => not("/swarm judge takes one provider's name, or none"),
        },
        "roll" => match rest {
            "" => Ok(Action::Roll(Roll::Show)),
            "off" => Ok(Action::Roll(Roll::Off)),
            "now" => Ok(Action::Roll(Roll::Now)),
            "auto" => Ok(Action::Roll(Roll::Auto(super::ROLL_AUTO_DEFAULT))),
            auto if auto.split_whitespace().next() == Some("auto") => {
                // The share, with or without its sign: `auto 70`, `auto 70%`.
                let share = auto["auto".len()..].trim();
                let share = share.strip_suffix('%').unwrap_or(share).trim_end();
                match share.parse::<u32>() {
                    Ok(n) if super::ROLL_AUTO_SHARES.contains(&n) && share.bytes().all(|b| b.is_ascii_digit()) => Ok(Action::Roll(Roll::Auto(n))),
                    _ => not("the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
                }
            }
            number => match number.parse::<u32>() {
                Ok(n) if n >= 1 && number.bytes().all(|b| b.is_ascii_digit()) => Ok(Action::Roll(Roll::At(n))),
                _ => not("the size is a number of turns as /sessions counts them, 1 or more, or off: /swarm roll 40. /swarm roll now moves the epoch's session on at once, and /swarm roll auto moves it on by how full the model's context window is"),
            },
        },
        "invite" => match rest {
            "" => Ok(Action::Invite(Invites::List)),
            "clear" => Ok(Action::Invite(Invites::Clear)),
            names => Ok(Action::Invite(Invites::Add(names.split_whitespace().map(str::to_string).collect()))),
        },
        "order" => Ok(Action::Order(rest.split_whitespace().map(str::to_string).collect())),
        "form" => match word(rest) {
            ("", _) | (_, "") => not("/swarm form takes the epoch's name, one word, and then its goal: /swarm form survey Map the three archives"),
            (name, goal) => Ok(Action::Form { name: name.to_string(), goal: goal.to_string() }),
        },
        "code" => {
            let (verdict, machine) = word(rest);
            let same = match verdict {
                "confirm" => true,
                "reject" => false,
                _ => return not("/swarm code takes confirm or reject: confirm when both machines' pages show the same six digits"),
            };
            if machine.contains(char::is_whitespace) {
                return not("/swarm code takes one machine after confirm or reject, or none");
            }
            Ok(Action::Code { same, machine: (!machine.is_empty()).then(|| machine.to_string()) })
        }
        "charter" => alone(Action::Charter),
        "frame" => alone(Action::Frame),
        "accept" => match rest {
            "" => Ok(Action::Accept(Accept::Judged)),
            "confirm" => Ok(Action::Accept(Accept::Confirm)),
            "unjudged" => Ok(Action::Accept(Accept::Unjudged)),
            _ => not("/swarm accept takes confirm or unjudged after it, or nothing"),
        },
        "decline" => Ok(Action::Decline(rest.to_string())),
        "start" => alone(Action::Start),
        "pause" => alone(Action::Pause),
        "resume" => alone(Action::Resume),
        "leave" => Ok(Action::Leave(rest.to_string())),
        "promote" => match rest {
            "" => Ok(Action::Promote { confirmed: false }),
            "confirm" => Ok(Action::Promote { confirmed: true }),
            _ => not("/swarm promote takes confirm after it, or nothing: it is typed at the member that takes the lead"),
        },
        "expel" => match word(rest) {
            ("", _) => not("/swarm expel takes the member's name: /swarm expel boreas confirm"),
            (member, rest) => {
                let (confirmed, reason) = confirmed(rest);
                Ok(Action::Expel { member: member.to_string(), confirmed, reason: reason.to_string() })
            }
        },
        "void" => {
            let (confirmed, note) = confirmed(rest);
            Ok(Action::Void { confirmed, note: note.to_string() })
        }
        "dismiss" => alone(Action::Dismiss),
        "ledger" => match word(rest) {
            ("", _) => Ok(Action::Ledger(Ledger::Show)),
            ("grant", rest) => match shared(rest) {
                Ok((machine, epoch, at)) => Ok(Action::Ledger(Ledger::Grant { machine, epoch, at })),
                Err(why) => not(format!("/swarm ledger grant <machine> [<epoch>] [at <address>]: {why}")),
            },
            ("fetch", rest) => match shared(rest) {
                Ok((machine, Some(epoch), at)) => Ok(Action::Ledger(Ledger::Fetch { machine, epoch, at })),
                Ok((_, None, _)) => not("/swarm ledger fetch <machine> <epoch> [at <address>]: it names the epoch by its id whole, as the granting machine's /swarm ledger shows it"),
                Err(why) => not(format!("/swarm ledger fetch <machine> <epoch> [at <address>]: {why}")),
            },
            _ => not("/swarm ledger takes grant or fetch after it, or nothing"),
        },
        other => not(format!("/swarm has no form \"{}\"", super::texts::shown(other, 40))),
    }
}

/// What a request of the swarm page's asks: `/swarm` in fields
/// (`embra.brain.SwarmCommandRequest`). The page's form for an epoch gives
/// its bound and its machines with it; the caller sets those first, as the
/// forms of their own that they are.
pub(crate) fn from_request(request: &embra_common::proto::brain::SwarmCommandRequest) -> Result<Action, NotAForm> {
    let text = request.text.trim();
    let one = || request.names.iter().map(|name| name.trim()).find(|name| !name.is_empty()).map(str::to_string);
    match request.verb.trim() {
        "" | "show" => Ok(Action::Show),
        "help" => Ok(Action::Help),
        "on" => Ok(Action::Switch { on: true, confirmed: false }),
        "off" => Ok(Action::Switch { on: false, confirmed: request.confirmed }),
        "peers" => Ok(Action::Peers),
        "forget" => match one() {
            Some(machine) if !machine.contains(char::is_whitespace) => Ok(Action::Forget(machine)),
            _ => not(FORGETS_ONE),
        },
        "open" => Ok(Action::Open),
        "bound" => Ok(Action::Bound((request.number > 0).then_some(request.number))),
        "tools" if text.is_empty() => Ok(Action::Tools(None)),
        "tools" => ToolPolicy::parse(text).map(|policy| Action::Tools(Some(policy))).ok_or_else(|| NotAForm("/swarm tools takes read-only or all".to_string())),
        "enrich" => match text {
            "" => Ok(Action::Enrich(None)),
            "on" => Ok(Action::Enrich(Some(true))),
            "off" => Ok(Action::Enrich(Some(false))),
            _ => Err(NotAForm("/swarm enrich takes on or off".to_string())),
        },
        "judge" => Ok(Action::Judge(match text {
            "" => Judge::Show,
            "none" => Judge::Clear,
            name => Judge::Name(name.to_string()),
        })),
        "roll" => Ok(Action::Roll(match (request.number, text) {
            (0, "off") => Roll::Off,
            (0, "now") => Roll::Now,
            (0, "auto") => Roll::Auto(super::ROLL_AUTO_DEFAULT),
            (n, "auto") if super::ROLL_AUTO_SHARES.contains(&n) => Roll::Auto(n),
            (_, "auto") => return Err(NotAForm("/swarm roll auto takes a share of 1 to 100".to_string())),
            (0, _) => Roll::Show,
            (n, _) => Roll::At(n),
        })),
        verb @ ("invite" | "order") => {
            let names: Vec<String> = request.names.iter().map(|name| name.trim().to_string()).filter(|name| !name.is_empty()).collect();
            if names.iter().any(|name| name.contains(char::is_whitespace)) {
                return not("a machine is named by one word: its name, the first digits of its id, or its address");
            }
            if verb == "order" {
                return Ok(Action::Order(names));
            }
            Ok(Action::Invite(match (names.is_empty(), text) {
                (true, "clear") => Invites::Clear,
                (true, _) => Invites::List,
                (false, _) => Invites::Add(names),
            }))
        }
        "form" => {
            let name = request.name.trim();
            if name.is_empty() || name.contains(char::is_whitespace) || text.is_empty() {
                return not("an epoch is formed with a name of one word and a goal");
            }
            Ok(Action::Form { name: name.to_string(), goal: text.to_string() })
        }
        "code" => Ok(Action::Code { same: request.confirmed, machine: one() }),
        "charter" => Ok(Action::Charter),
        "frame" => Ok(Action::Frame),
        "accept" => match text {
            "" => Ok(Action::Accept(Accept::Judged)),
            "confirm" => Ok(Action::Accept(Accept::Confirm)),
            "unjudged" => Ok(Action::Accept(Accept::Unjudged)),
            _ => not("/swarm accept takes confirm or unjudged after it, or nothing"),
        },
        "decline" => Ok(Action::Decline(text.to_string())),
        "start" => Ok(Action::Start),
        "pause" => Ok(Action::Pause),
        "resume" => Ok(Action::Resume),
        "leave" => Ok(Action::Leave(text.to_string())),
        "promote" => Ok(Action::Promote { confirmed: request.confirmed }),
        "expel" => match one() {
            Some(member) => Ok(Action::Expel { member, confirmed: request.confirmed, reason: text.to_string() }),
            None => not("/swarm expel takes the member's name"),
        },
        "void" => Ok(Action::Void { confirmed: request.confirmed, note: text.to_string() }),
        "dismiss" => Ok(Action::Dismiss),
        other => not(format!("/swarm has no form \"{}\"", super::texts::shown(other, 40))),
    }
}

/// What the plan rests on: where the swarm stands here and what the
/// operator has set.
pub(crate) struct Facts<'a> {
    pub standing: &'a Standing,
    /// This instance's soul is sealed.
    pub sealed: bool,
    /// The operator's own pause of this instance's swarm turns.
    pub paused_here: bool,
    pub settings: &'a SwarmSettings,
    /// The machines named for the epoch that is formed next.
    pub invites: &'a [String],
    /// The epoch this instance is in as far as the brain knows, while the
    /// service does not answer: an operator holds its own instance's swarm
    /// turns without the service.
    pub kept: Option<&'a Place>,
    /// The epoch the brain's open session goes on in, when the service holds
    /// nothing of it: its swarm directory was lost (`Hub::lost`).
    pub lost: Option<&'a str>,
    /// The service took the epoch back and reads its own log back
    /// (`Hub::reading`).
    pub reading: bool,
    /// The service holds an epoch apart that it did not take up at its
    /// start: another build's (`Hub::held_apart`).
    pub held_apart: bool,
}

/// What is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Show {
    Standing,
    Usage,
    Peers,
    Charter,
    Frame,
    Bound,
    Tools,
    Enrich,
    Judge,
    Roll,
    Invites,
    /// The order the lead passes in.
    Order,
}

/// What an action comes to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Step {
    Show(Show),
    /// A sentence, and nothing done.
    Say(String),
    /// The operator's switch on STATE, which embrad follows.
    Switch(bool),
    SetBound(u32),
    SetTools(ToolPolicy),
    /// Whether a swarm turn here is handed what this instance's memory
    /// holds of its work.
    SetEnrich(bool),
    /// The provider that judges a charter, whichever model leads; `None`
    /// names none any more, and the active one judges.
    SetJudge(Option<String>),
    /// The size at which an epoch's session goes on in a new one, beside
    /// a share where one is set; `None` sets none any more, and no share
    /// either.
    SetRoll(Option<u32>),
    /// The share of the model's context window at which it does, in
    /// hundredths, beside a size where one is set.
    SetRollAuto(u32),
    /// The epoch's session goes on in a new one at once: asked of the
    /// runner, which does it between two turns. `Some`: the pause it
    /// waits out first.
    RollNow(Option<Pause>),
    Invites(Invites),
    /// The machines named for the epoch formed next, put into this order.
    Order(Vec<String>),
    /// An epoch is formed here: the machines named are called.
    Form { name: String, goal: String, bound: u32 },
    /// The charter before this instance is answered, on what its soul made
    /// of it.
    Accept(Accept),
    /// The swarm service is asked, and its sentence is the answer.
    Ask(Control),
    /// The pairing code with a machine is the same on both pages, or not.
    Code { same: bool, machine: Option<String> },
    /// The leader removes a member, by its name.
    Expel { member: String, reason: String },
    /// This instance's own swarm turns pause, or go on.
    PauseHere(bool),
    /// The epoch's ledger: shown, or a sealed one granted or fetched.
    Ledger(Ledger),
    /// A machine is taken off the ones this instance was paired with.
    Forget(String),
}

/// A step, and whether an epoch that is over is put away before it: an
/// instance is in one epoch at a time, and forming a new one or opening to
/// an invitation is its operator's word that the last one is done with.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Planned {
    pub step: Step,
    pub dismiss_first: bool,
}

fn not_run(form: &str, why: impl AsRef<str>) -> Reply {
    Reply::refusal(format!("Not run: /swarm {form}. {}", why.as_ref()))
}

/// Why nothing of the swarm is run while it is off, by why it is off.
fn while_off(form: &str, off: &Off) -> Reply {
    not_run(form, off_words(off))
}

/// Why the swarm is off here, and what switches it on where a switch is off.
pub(crate) fn off_words(off: &Off) -> String {
    match off {
        Off::Switched => "embraOS-Epoch-Swarm is switched off on this instance: /swarm on switches it on.".to_string(),
        Off::KernelLine => "The swarm is switched off on the kernel line for this boot (embra.swarm=0): it runs from a boot without that knob.".to_string(),
        Off::Away(why) => format!("The swarm service does not answer ({why})."),
    }
}

fn epoch_words(standing: &Standing) -> String {
    standing.place().map_or_else(|| "an epoch".to_string(), |place| format!("epoch {}", place.epoch))
}

/// What `action` comes to where the swarm stands: the step to carry out,
/// or the sentence that says why not and what to do instead.
pub(crate) fn plan(action: &Action, facts: &Facts) -> Result<Planned, Reply> {
    use Standing::{Ended, Forming, Idle, Invited, Paused, Running};
    let standing = facts.standing;
    let now = |step: Step| Ok(Planned { step, dismiss_first: false });
    let after_dismissal = |step: Step| Ok(Planned { step, dismiss_first: true });
    let ask = |control: Control| now(Step::Ask(control));
    let in_epoch = || format!("This instance is in {}, and an instance is in one epoch at a time.", epoch_words(standing));
    // A member's own pause is the brain's: it is set and lifted while the
    // service does not answer, and holds when the service answers again.
    // Leaving is said to the other members, through the service.
    if let Standing::Off(Off::Away(why)) = standing
        && let Some(place) = facts.kept
        && place.role == Role::Member
    {
        match action {
            Action::Pause if facts.paused_here => return now(Step::Say("This instance's swarm turns are paused already: /swarm resume takes them up again.".to_string())),
            Action::Pause => return now(Step::PauseHere(true)),
            Action::Resume if facts.paused_here => return now(Step::PauseHere(false)),
            Action::Leave(_) => {
                return Err(not_run(
                    "leave",
                    format!("An instance leaves epoch {} by saying so to its other members, through the swarm service, which does not answer ({why}). /swarm pause holds this instance's swarm turns meanwhile, also once the service answers again.", place.epoch),
                ));
            }
            _ => {}
        }
    }
    // What asks the service is not run while there is none to ask.
    if let Standing::Off(off) = standing
        && action.asks_the_service()
    {
        return Err(while_off(action.word(), off));
    }
    match action {
        // What is shown and what is set needs no service.
        Action::Show => now(Step::Show(Show::Standing)),
        Action::Help => now(Step::Show(Show::Usage)),
        Action::Peers => now(Step::Show(Show::Peers)),
        Action::Forget(machine) => now(Step::Forget(machine.clone())),
        Action::Charter => now(Step::Show(Show::Charter)),
        Action::Frame => now(Step::Show(Show::Frame)),
        Action::Bound(None) => now(Step::Show(Show::Bound)),
        Action::Bound(Some(bound)) => now(Step::SetBound(*bound)),
        Action::Tools(None) => now(Step::Show(Show::Tools)),
        Action::Tools(Some(policy)) => now(Step::SetTools(*policy)),
        Action::Enrich(None) => now(Step::Show(Show::Enrich)),
        Action::Enrich(Some(on)) => now(Step::SetEnrich(*on)),
        Action::Judge(Judge::Show) => now(Step::Show(Show::Judge)),
        Action::Judge(Judge::Clear) => now(Step::SetJudge(None)),
        Action::Judge(Judge::Name(name)) => now(Step::SetJudge(Some(name.clone()))),
        Action::Roll(Roll::Show) => now(Step::Show(Show::Roll)),
        Action::Roll(Roll::Off) => now(Step::SetRoll(None)),
        Action::Roll(Roll::At(size)) => now(Step::SetRoll(Some(*size))),
        Action::Roll(Roll::Auto(share)) => now(Step::SetRollAuto(*share)),
        // The session of an epoch whose work goes on here, or will again.
        Action::Roll(Roll::Now) => match standing {
            Running(_) => now(Step::RollNow(None)),
            Paused(_, pause) => now(Step::RollNow(Some(*pause))),
            Ended(_) => Err(not_run("roll now", "The epoch has ended: no swarm turn runs in its session any more, and /swarm dismiss puts it away.")),
            Idle | Forming | Invited => Err(not_run("roll now", "This instance is in no epoch, so there is no epoch's session to move on. /swarm roll <turns> sets the size at which one goes on by itself.")),
            Standing::Off(off) => Err(while_off("roll now", off)),
        },
        Action::Invite(Invites::List) => now(Step::Show(Show::Invites)),
        Action::Invite(edit) => now(Step::Invites(edit.clone())),
        Action::Order(names) if names.is_empty() => now(Step::Show(Show::Order)),
        // The order of the machines named for the epoch formed next. An
        // epoch that is formed, offered or under way has the order of its
        // charter, which nothing here changes.
        Action::Order(names) => match standing {
            Standing::Off(_) | Idle | Ended(_) => now(Step::Order(names.clone())),
            Forming => Err(not_run("order", "This instance forms an epoch: its machines were called, and the lead passes in the order of its charter (/swarm charter). /swarm void ends what is being formed.")),
            Invited => Err(not_run("order", "An invitation is before this instance: the order the lead passes in is the inviting instance's, in its charter (/swarm charter).")),
            Running(_) | Paused(..) => Err(not_run("order", format!("This instance is in {}: the lead passes in the order of its charter (/swarm charter).", epoch_words(standing)))),
        },

        Action::Switch { on: true, .. } => now(Step::Switch(true)),
        Action::Switch { on: false, confirmed } => match standing {
            Forming | Invited | Running(_) | Paused(..) if !confirmed => {
                let what = match standing {
                    Forming => "forms an epoch".to_string(),
                    Invited => "has an invitation before it".to_string(),
                    _ => format!("is in {}", epoch_words(standing)),
                };
                Err(not_run(
                    "off",
                    format!("This instance {what}. Switching the swarm off stops its service: the instance is away to the others until it is switched on again, and takes up where it was then. /swarm off confirm does it."),
                ))
            }
            _ => now(Step::Switch(false)),
        },

        // Everything below asks the service, and there is one to ask.
        // The ledger is the service's wherever the swarm stands: a machine
        // in no epoch still holds the ledgers of the epochs it was in.
        Action::Ledger(asked) => now(Step::Ledger(asked.clone())),
        Action::Open => match standing {
            Idle => ask(Control::Open(true)),
            Ended(_) => after_dismissal(Step::Ask(Control::Open(true))),
            Forming => Err(not_run("open", "This instance forms an epoch: it takes no invitation meanwhile. /swarm void ends what is being formed.")),
            Invited => Err(not_run("open", "An invitation is before this instance already: /swarm shows it.")),
            _ => Err(not_run("open", in_epoch())),
        },
        Action::Form { name, goal } => {
            match standing {
                Idle | Ended(_) => {}
                Forming => return Err(not_run("form", "This instance forms an epoch already: /swarm shows it, /swarm void ends it.")),
                Invited => return Err(not_run("form", "An invitation is before this instance: answer it first (/swarm accept, /swarm decline).")),
                _ => return Err(not_run("form", in_epoch())),
            }
            if !facts.sealed {
                return Err(not_run("form", "An epoch is formed by an instance whose soul is sealed."));
            }
            let Some(bound) = facts.settings.bound else {
                return Err(not_run("form", "An epoch bounds the swarm turns each instance runs in an hour, and the number is yours to give: /swarm bound <n> first."));
            };
            if facts.invites.is_empty() {
                return Err(not_run("form", "Name the machines for it first: /swarm invite <machine>… (/swarm peers lists the instances heard on the network)."));
            }
            if name.len() > embra_swarm::charter::NAME_MAX_BYTES {
                return Err(not_run("form", format!("An epoch's name is {} bytes at most.", embra_swarm::charter::NAME_MAX_BYTES)));
            }
            if goal.len() > embra_swarm::charter::GOAL_MAX_BYTES {
                return Err(not_run("form", format!("An epoch's goal is {} bytes at most; this one is {}.", embra_swarm::charter::GOAL_MAX_BYTES, goal.len())));
            }
            // No message, record or frame of the intelligence's leaves with
            // such markup in it either (`texts::markup_refused`).
            for (what, text) in [("name", name), ("goal", goal)] {
                if let Some(places) = super::texts::markup_in(text) {
                    return Err(not_run(
                        "form",
                        format!("The epoch's {what} holds control markup of a chat format ({places}). To the models that read a charter it is structure and no text: take it out, or name it in words."),
                    ));
                }
            }
            let step = Step::Form { name: name.clone(), goal: goal.clone(), bound };
            if matches!(standing, Ended(_)) { after_dismissal(step) } else { now(step) }
        }
        Action::Code { same, machine } => match standing {
            Forming | Invited => now(Step::Code { same: *same, machine: machine.clone() }),
            _ => Err(not_run("code", "No pairing code waits to be compared: a code is shown while an epoch is being formed with a machine this one was not paired with before.")),
        },
        Action::Accept(how) => match standing {
            Forming | Invited if !facts.sealed => Err(not_run("accept", "A charter is answered by an instance whose soul is sealed.")),
            Forming | Invited => now(Step::Accept(*how)),
            _ => Err(not_run("accept", "No charter is before this instance.")),
        },
        Action::Decline(reason) => match standing {
            Invited => ask(Control::Withdraw(reason.clone())),
            Forming => Err(not_run("decline", "This instance forms the epoch: /swarm void ends what is being formed.")),
            _ => Err(not_run("decline", "No invitation is before this instance.")),
        },
        Action::Start => match standing {
            Forming => ask(Control::Start(true)),
            _ => Err(not_run("start", "An epoch is begun by the instance that forms it, once machines have accepted its charter.")),
        },
        Action::Pause => match standing {
            Running(place) if place.role == Role::Leader => ask(Control::Pause(true)),
            Running(_) => now(Step::PauseHere(true)),
            Paused(_, Pause::Here) => now(Step::Say("This instance's swarm turns are paused already: /swarm resume takes them up again.".to_string())),
            Paused(place, Pause::Epoch) if place.role == Role::Leader => now(Step::Say("The epoch's work is paused already: /swarm resume takes it up again.".to_string())),
            Paused(_, Pause::Epoch) if facts.paused_here => now(Step::Say("This instance's swarm turns are paused already, and so is the epoch's work by its leader.".to_string())),
            Paused(_, Pause::Epoch) => now(Step::PauseHere(true)),
            _ => Err(not_run("pause", "This instance is in no epoch whose work goes on.")),
        },
        Action::Resume => match standing {
            Paused(place, Pause::Epoch) if place.role == Role::Leader => ask(Control::Pause(false)),
            Paused(_, Pause::Here) => now(Step::PauseHere(false)),
            Paused(_, Pause::Epoch) if facts.paused_here => now(Step::PauseHere(false)),
            Paused(_, Pause::Epoch) => Err(not_run("resume", "The epoch's leader paused its work: it is resumed at the leader's console.")),
            Running(_) => now(Step::Say("The epoch's work goes on here: nothing is paused.".to_string())),
            _ => Err(not_run("resume", "This instance is in no epoch that is paused.")),
        },
        Action::Leave(reason) => match standing {
            Running(place) | Paused(place, _) if place.role == Role::Member => ask(Control::Leave(reason.clone())),
            Running(_) | Paused(..) => Err(not_run("leave", "The leader does not leave its epoch. At the member that is to lead, /swarm promote confirm; or /swarm void confirm ends the epoch for every member.")),
            Ended(_) => Err(not_run("leave", "The epoch is over: /swarm dismiss puts it away.")),
            _ => Err(not_run("leave", "This instance is in no epoch.")),
        },
        Action::Promote { confirmed } => match standing {
            Running(place) | Paused(place, _) if place.role == Role::Leader => Err(not_run("promote", format!("This instance leads {} already.", epoch_words(standing)))),
            Running(_) | Paused(..) if *confirmed => ask(Control::Promote(true)),
            Running(_) | Paused(..) => Err(not_run(
                "promote",
                "It makes this instance the epoch's leader on your word, whatever the other members hold: it is for a leader that is gone for good. /swarm promote confirm does it.",
            )),
            _ => Err(not_run("promote", "This instance is a member of no epoch that goes on.")),
        },
        Action::Expel { member, confirmed, reason } => match standing {
            Running(place) | Paused(place, _) if place.role == Role::Member => Err(not_run("expel", "The epoch's leader removes a member; this instance is a member.")),
            Running(_) | Paused(..) if *confirmed => now(Step::Expel { member: member.clone(), reason: reason.clone() }),
            Running(_) | Paused(..) => Err(not_run(
                "expel",
                format!("It removes {} from the epoch for good: what that instance sends afterwards counts for nothing. /swarm expel {} confirm does it.", super::texts::shown(member, 64), super::texts::shown(member, 64)),
            )),
            _ => Err(not_run("expel", "This instance leads no epoch that goes on.")),
        },
        Action::Void { confirmed, note } => match standing {
            Forming | Invited => ask(Control::Withdraw(note.clone())),
            Running(_) | Paused(..) if *confirmed => ask(Control::Void(note.clone())),
            Running(_) | Paused(..) => Err(not_run("void", format!("It ends {} for every member, at once and for good. /swarm void confirm does it.", epoch_words(standing)))),
            Ended(_) => Err(not_run("void", "The epoch is over already: /swarm dismiss puts it away.")),
            _ => Err(not_run("void", "Nothing is being formed here, and this instance is in no epoch.")),
        },
        Action::Dismiss => match standing {
            Ended(_) => ask(Control::Dismiss(true)),
            // Taken back after the swarm directory was lost, and its own log not read back yet.
            Running(_) | Paused(..) if facts.reading => ask(Control::Dismiss(true)),
            Running(_) | Paused(..) => Err(not_run("dismiss", "An epoch is put away once it is over: /swarm leave leaves it, /swarm void confirm ends it.")),
            // Nothing of it is on this machine: it is let go.
            Idle if facts.lost.is_some() => ask(Control::Dismiss(true)),
            // Of another build, held apart: put away for good.
            Idle if facts.held_apart => ask(Control::Dismiss(true)),
            _ => Err(not_run("dismiss", "No epoch that is over waits to be put away.")),
        },
    }
}

impl Action {
    /// Whether the form asks the swarm service something: what shows and
    /// what sets does not, and neither does the switch.
    fn asks_the_service(&self) -> bool {
        match self {
            Action::Show | Action::Help | Action::Switch { .. } | Action::Peers | Action::Forget(_) | Action::Bound(_) | Action::Tools(_) | Action::Enrich(_) | Action::Judge(_) | Action::Roll(_) | Action::Invite(_) | Action::Order(_) | Action::Charter | Action::Frame => false,
            Action::Open
            | Action::Form { .. }
            | Action::Code { .. }
            | Action::Accept(_)
            | Action::Decline(_)
            | Action::Start
            | Action::Pause
            | Action::Resume
            | Action::Leave(_)
            | Action::Promote { .. }
            | Action::Expel { .. }
            | Action::Void { .. }
            | Action::Dismiss
            | Action::Ledger(_) => true,
        }
    }

    /// The form's word, as a refusal names it.
    pub(crate) fn word(&self) -> &'static str {
        match self {
            Action::Show => "",
            Action::Help => "help",
            Action::Switch { on: true, .. } => "on",
            Action::Switch { on: false, .. } => "off",
            Action::Peers => "peers",
            Action::Forget(_) => "forget",
            Action::Open => "open",
            Action::Bound(_) => "bound",
            Action::Tools(_) => "tools",
            Action::Enrich(_) => "enrich",
            Action::Judge(_) => "judge",
            Action::Roll(_) => "roll",
            Action::Invite(_) => "invite",
            Action::Order(_) => "order",
            Action::Form { .. } => "form",
            Action::Code { .. } => "code",
            Action::Charter => "charter",
            Action::Frame => "frame",
            Action::Accept(_) => "accept",
            Action::Decline(_) => "decline",
            Action::Start => "start",
            Action::Pause => "pause",
            Action::Resume => "resume",
            Action::Leave(_) => "leave",
            Action::Promote { .. } => "promote",
            Action::Expel { .. } => "expel",
            Action::Void { .. } => "void",
            Action::Dismiss => "dismiss",
            Action::Ledger(Ledger::Show) => "ledger",
            Action::Ledger(Ledger::Grant { .. }) => "ledger grant",
            Action::Ledger(Ledger::Fetch { .. }) => "ledger fetch",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every form of the command, read.
    #[test]
    fn every_form_of_the_command_is_read() {
        let s = str::to_string;
        let table: Vec<(&str, Action)> = vec![
            ("", Action::Show),
            ("   ", Action::Show),
            ("help", Action::Help),
            ("on", Action::Switch { on: true, confirmed: false }),
            ("off", Action::Switch { on: false, confirmed: false }),
            ("off confirm", Action::Switch { on: false, confirmed: true }),
            ("peers", Action::Peers),
            ("forget boreas", Action::Forget(s("boreas"))),
            ("forget  3f9a1c2e ", Action::Forget(s("3f9a1c2e"))),
            ("open", Action::Open),
            ("bound", Action::Bound(None)),
            ("bound 20", Action::Bound(Some(20))),
            ("tools", Action::Tools(None)),
            ("tools read-only", Action::Tools(Some(ToolPolicy::ReadOnly))),
            ("tools all", Action::Tools(Some(ToolPolicy::All))),
            ("enrich", Action::Enrich(None)),
            ("enrich off", Action::Enrich(Some(false))),
            ("enrich on", Action::Enrich(Some(true))),
            ("judge", Action::Judge(Judge::Show)),
            ("judge none", Action::Judge(Judge::Clear)),
            ("judge anthropic", Action::Judge(Judge::Name(s("anthropic")))),
            ("roll", Action::Roll(Roll::Show)),
            ("roll 40", Action::Roll(Roll::At(40))),
            ("roll off", Action::Roll(Roll::Off)),
            ("roll now", Action::Roll(Roll::Now)),
            ("roll auto", Action::Roll(Roll::Auto(80))),
            ("roll auto 70", Action::Roll(Roll::Auto(70))),
            ("roll auto 95%", Action::Roll(Roll::Auto(95))),
            ("roll auto  100 %", Action::Roll(Roll::Auto(100))),
            ("roll auto 1", Action::Roll(Roll::Auto(1))),
            ("invite", Action::Invite(Invites::List)),
            ("invite clear", Action::Invite(Invites::Clear)),
            ("invite boreas  10.33.46.12:3347 cirrus", Action::Invite(Invites::Add(vec![s("boreas"), s("10.33.46.12:3347"), s("cirrus")]))),
            ("order", Action::Order(Vec::new())),
            ("order cirrus  boreas", Action::Order(vec![s("cirrus"), s("boreas")])),
            ("form survey Map the three archives,  and say where they disagree.", Action::Form { name: s("survey"), goal: s("Map the three archives,  and say where they disagree.") }),
            ("code confirm", Action::Code { same: true, machine: None }),
            ("code reject boreas", Action::Code { same: false, machine: Some(s("boreas")) }),
            ("charter", Action::Charter),
            ("frame", Action::Frame),
            ("accept", Action::Accept(Accept::Judged)),
            ("accept confirm", Action::Accept(Accept::Confirm)),
            ("accept unjudged", Action::Accept(Accept::Unjudged)),
            ("decline", Action::Decline(String::new())),
            ("decline its goal is not mine to serve", Action::Decline(s("its goal is not mine to serve"))),
            ("start", Action::Start),
            ("pause", Action::Pause),
            ("resume", Action::Resume),
            ("leave", Action::Leave(String::new())),
            ("leave the machine is needed elsewhere", Action::Leave(s("the machine is needed elsewhere"))),
            ("promote", Action::Promote { confirmed: false }),
            ("promote confirm", Action::Promote { confirmed: true }),
            ("expel boreas", Action::Expel { member: s("boreas"), confirmed: false, reason: String::new() }),
            ("expel boreas confirm", Action::Expel { member: s("boreas"), confirmed: true, reason: String::new() }),
            ("expel boreas confirm it answers nothing", Action::Expel { member: s("boreas"), confirmed: true, reason: s("it answers nothing") }),
            ("expel boreas it answers nothing", Action::Expel { member: s("boreas"), confirmed: false, reason: s("it answers nothing") }),
            ("void", Action::Void { confirmed: false, note: String::new() }),
            ("void confirm", Action::Void { confirmed: true, note: String::new() }),
            ("void confirm the goal changed", Action::Void { confirmed: true, note: s("the goal changed") }),
            ("dismiss", Action::Dismiss),
            ("ledger", Action::Ledger(Ledger::Show)),
            ("ledger grant boreas", Action::Ledger(Ledger::Grant { machine: s("boreas"), epoch: None, at: None })),
            ("ledger grant boreas 3f9a1c", Action::Ledger(Ledger::Grant { machine: s("boreas"), epoch: Some(s("3f9a1c")), at: None })),
            ("ledger grant boreas at 192.0.2.20", Action::Ledger(Ledger::Grant { machine: s("boreas"), epoch: None, at: Some(s("192.0.2.20")) })),
            ("ledger  grant  boreas  3f9a1c  at  [2001:db8::7]:3447", Action::Ledger(Ledger::Grant { machine: s("boreas"), epoch: Some(s("3f9a1c")), at: Some(s("[2001:db8::7]:3447")) })),
            ("ledger fetch atlas 3f9a1c2e77b00102030405060708090a", Action::Ledger(Ledger::Fetch { machine: s("atlas"), epoch: s("3f9a1c2e77b00102030405060708090a"), at: None })),
            ("ledger fetch atlas 3f9a1c2e77b00102030405060708090a at 192.0.2.10", Action::Ledger(Ledger::Fetch { machine: s("atlas"), epoch: s("3f9a1c2e77b00102030405060708090a"), at: Some(s("192.0.2.10")) })),
        ];
        for (line, action) in table {
            assert_eq!(parse(line), Ok(action), "/swarm {line}");
        }
        // Each asks the service, and a refusal names the form by its words.
        for (line, word) in [("ledger", "ledger"), ("ledger grant boreas", "ledger grant"), ("ledger fetch atlas 3f9a1c2e77b00102030405060708090a", "ledger fetch")] {
            let action = parse(line).unwrap();
            assert!(action.asks_the_service() && action.word() == word, "/swarm {line}");
        }
    }

    /// A line that is no form of the command does nothing and says why: a
    /// word the command does not have, a word too many, a bound that is no
    /// number of turns. Nothing is guessed: `/swarm off now` does not
    /// switch the swarm off.
    #[test]
    fn a_line_that_is_no_form_does_nothing_and_says_why() {
        let table = [
            ("status", "/swarm has no form \"status\""),
            ("join", "/swarm has no form \"join\""),
            ("on now", "/swarm on takes nothing after it"),
            ("off now", "/swarm off takes confirm after it, or nothing"),
            ("start now", "/swarm start takes nothing after it"),
            ("dismiss all", "/swarm dismiss takes nothing after it"),
            ("bound 0", "the bound is a number of swarm turns an hour, 1 or more: /swarm bound 20"),
            ("bound -3", "the bound is a number of swarm turns an hour, 1 or more: /swarm bound 20"),
            ("bound +3", "the bound is a number of swarm turns an hour, 1 or more: /swarm bound 20"),
            ("bound many", "the bound is a number of swarm turns an hour, 1 or more: /swarm bound 20"),
            ("bound 99999999999", "the bound is a number of swarm turns an hour, 1 or more: /swarm bound 20"),
            ("tools some", "/swarm tools takes read-only or all"),
            ("enrich always", "/swarm enrich takes on or off"),
            ("judge two words", "/swarm judge takes one provider's name, or none"),
            ("roll 0", "the size is a number of turns as /sessions counts them, 1 or more, or off: /swarm roll 40. /swarm roll now moves the epoch's session on at once, and /swarm roll auto moves it on by how full the model's context window is"),
            ("roll many", "the size is a number of turns as /sessions counts them, 1 or more, or off: /swarm roll 40. /swarm roll now moves the epoch's session on at once, and /swarm roll auto moves it on by how full the model's context window is"),
            ("roll 40 turns", "the size is a number of turns as /sessions counts them, 1 or more, or off: /swarm roll 40. /swarm roll now moves the epoch's session on at once, and /swarm roll auto moves it on by how full the model's context window is"),
            ("form", "/swarm form takes the epoch's name, one word, and then its goal: /swarm form survey Map the three archives"),
            ("form survey", "/swarm form takes the epoch's name, one word, and then its goal: /swarm form survey Map the three archives"),
            ("code", "/swarm code takes confirm or reject: confirm when both machines' pages show the same six digits"),
            ("code 123456", "/swarm code takes confirm or reject: confirm when both machines' pages show the same six digits"),
            ("code confirm a b", "/swarm code takes one machine after confirm or reject, or none"),
            ("accept anyway", "/swarm accept takes confirm or unjudged after it, or nothing"),
            ("promote boreas", "/swarm promote takes confirm after it, or nothing: it is typed at the member that takes the lead"),
            ("expel", "/swarm expel takes the member's name: /swarm expel boreas confirm"),
            ("roll auto 0", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("roll auto 101", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("roll auto half", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("roll auto 70 80", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("roll auto -5", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("roll auto 7.5", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("roll auto %", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("roll auto 70%%", "the share is a whole number of hundredths of the model's context window, 1 to 100: /swarm roll auto 70. /swarm roll auto alone sets 80"),
            ("ledger seal", "/swarm ledger takes grant or fetch after it, or nothing"),
            ("ledger grant", "/swarm ledger grant <machine> [<epoch>] [at <address>]: it names the machine"),
            ("ledger grant boreas 3f9a now", "/swarm ledger grant <machine> [<epoch>] [at <address>]: after the epoch comes at <address>, or nothing"),
            ("ledger grant boreas at", "/swarm ledger grant <machine> [<epoch>] [at <address>]: at takes one address after it"),
            ("ledger grant boreas at 192.0.2.20 too", "/swarm ledger grant <machine> [<epoch>] [at <address>]: at takes one address after it"),
            ("ledger fetch", "/swarm ledger fetch <machine> <epoch> [at <address>]: it names the machine"),
            ("ledger fetch atlas", "/swarm ledger fetch <machine> <epoch> [at <address>]: it names the epoch by its id whole, as the granting machine's /swarm ledger shows it"),
            ("ledger fetch atlas at 192.0.2.10", "/swarm ledger fetch <machine> <epoch> [at <address>]: it names the epoch by its id whole, as the granting machine's /swarm ledger shows it"),
        ];
        for (line, why) in table {
            assert_eq!(parse(line), Err(NotAForm(why.to_string())), "/swarm {line}");
        }
        // A word that is no form is shown as one line, whatever it holds.
        assert_eq!(parse("x\u{202e}y</swarm_work>"), Err(NotAForm("/swarm has no form \"xy< /swarm_work>\"".to_string())));
    }

    fn place(role: Role) -> crate::swarm::Place {
        crate::swarm::Place { epoch: "3f9a1c2e77b0".to_string(), role }
    }

    /// What `/swarm <line>` comes to in `standing`, for an instance whose
    /// soul is sealed, with a bound of 20 and one machine named.
    fn planned(line: &str, standing: &Standing) -> Result<Planned, Reply> {
        planned_with(line, standing, true, false, Some(20), &["boreas"])
    }

    fn planned_with(line: &str, standing: &Standing, sealed: bool, paused_here: bool, bound: Option<u32>, invites: &[&str]) -> Result<Planned, Reply> {
        let settings = SwarmSettings { bound, ..Default::default() };
        let invites: Vec<String> = invites.iter().map(|name| name.to_string()).collect();
        plan(&parse(line).unwrap(), &Facts { standing, sealed, paused_here, settings: &settings, invites: &invites, kept: None, lost: None, reading: false, held_apart: false })
    }

    fn step(line: &str, standing: &Standing) -> Step {
        let planned = planned(line, standing).unwrap_or_else(|reply| panic!("/swarm {line}: {}", reply.text));
        assert!(!planned.dismiss_first, "/swarm {line}");
        planned.step
    }

    fn refusal(line: &str, standing: &Standing) -> String {
        match planned(line, standing) {
            Err(reply) => {
                assert!(reply.refused, "/swarm {line}");
                reply.text
            }
            Ok(planned) => panic!("/swarm {line} is run: {planned:?}"),
        }
    }

    /// What shows and what sets is run wherever the swarm stands, off
    /// included; and the switch itself is. Everything that asks the service
    /// is refused while there is none, with why there is none.
    #[test]
    fn what_shows_and_sets_runs_while_the_swarm_is_off_and_nothing_else_does() {
        let offs = [
            (Standing::Off(Off::Switched), "embraOS-Epoch-Swarm is switched off on this instance: /swarm on switches it on."),
            (Standing::Off(Off::KernelLine), "The swarm is switched off on the kernel line for this boot (embra.swarm=0): it runs from a boot without that knob."),
            (Standing::Off(Off::Away("it ended 3 times before it answered".into())), "The swarm service does not answer (it ended 3 times before it answered)."),
        ];
        for (off, why) in &offs {
            for (line, want) in [
                ("", Step::Show(Show::Standing)),
                ("help", Step::Show(Show::Usage)),
                ("peers", Step::Show(Show::Peers)),
                ("charter", Step::Show(Show::Charter)),
                ("frame", Step::Show(Show::Frame)),
                ("bound", Step::Show(Show::Bound)),
                ("bound 30", Step::SetBound(30)),
                ("tools", Step::Show(Show::Tools)),
                ("tools read-only", Step::SetTools(ToolPolicy::ReadOnly)),
                ("enrich", Step::Show(Show::Enrich)),
                ("enrich off", Step::SetEnrich(false)),
                ("judge", Step::Show(Show::Judge)),
                ("judge none", Step::SetJudge(None)),
                ("judge gemini", Step::SetJudge(Some("gemini".into()))),
                ("roll", Step::Show(Show::Roll)),
                ("roll 40", Step::SetRoll(Some(40))),
                ("roll off", Step::SetRoll(None)),
                ("roll auto", Step::SetRollAuto(80)),
                ("roll auto 65", Step::SetRollAuto(65)),
                ("invite", Step::Show(Show::Invites)),
                ("invite boreas cirrus", Step::Invites(Invites::Add(vec!["boreas".into(), "cirrus".into()]))),
                ("invite clear", Step::Invites(Invites::Clear)),
                ("order", Step::Show(Show::Order)),
                ("order cirrus boreas", Step::Order(vec!["cirrus".into(), "boreas".into()])),
                ("on", Step::Switch(true)),
                ("off", Step::Switch(false)),
            ] {
                assert_eq!(step(line, off), want, "/swarm {line} while {off:?}");
            }
            for line in ["open", "form survey Map the archives", "code confirm", "accept", "decline", "start", "pause", "resume", "leave", "promote confirm", "expel boreas confirm", "void confirm", "dismiss"] {
                let word = line.split(' ').next().unwrap();
                assert_eq!(refusal(line, off), format!("Not run: /swarm {word}. {why}"), "/swarm {line} while {off:?}");
            }
            // It sets nothing: it moves the session of an epoch whose
            // work goes on here, and none does while the swarm is off.
            assert_eq!(refusal("roll now", off), format!("Not run: /swarm roll now. {why}"));
        }
    }

    /// The plan, form by form, where the swarm is on.
    #[test]
    fn each_form_comes_to_its_step_where_it_can_be_run_and_says_why_where_it_cannot() {
        let (leader, member) = (place(Role::Leader), place(Role::Member));
        let idle = Standing::Idle;
        let forming = Standing::Forming;
        let invited = Standing::Invited;
        let leads = Standing::Running(leader.clone());
        let works = Standing::Running(member.clone());
        let epoch_paused_leader = Standing::Paused(leader.clone(), Pause::Epoch);
        let epoch_paused_member = Standing::Paused(member.clone(), Pause::Epoch);
        let paused_here = Standing::Paused(member.clone(), Pause::Here);
        let ended = Standing::Ended(member.clone());
        let ask = |control| Step::Ask(control);

        // roll now: the session of an epoch whose work goes on here, or
        // will again; with no such epoch there is no session to move on.
        assert_eq!(step("roll now", &leads), Step::RollNow(None));
        assert_eq!(step("roll now", &works), Step::RollNow(None));
        assert_eq!(step("roll now", &epoch_paused_leader), Step::RollNow(Some(Pause::Epoch)));
        assert_eq!(step("roll now", &epoch_paused_member), Step::RollNow(Some(Pause::Epoch)));
        assert_eq!(step("roll now", &paused_here), Step::RollNow(Some(Pause::Here)));
        for no_epoch in [&idle, &forming, &invited] {
            assert_eq!(
                refusal("roll now", no_epoch),
                "Not run: /swarm roll now. This instance is in no epoch, so there is no epoch's session to move on. /swarm roll <turns> sets the size at which one goes on by itself."
            );
        }
        assert_eq!(refusal("roll now", &ended), "Not run: /swarm roll now. The epoch has ended: no swarm turn runs in its session any more, and /swarm dismiss puts it away.");

        // open
        assert_eq!(step("open", &idle), ask(Control::Open(true)));
        assert_eq!(planned("open", &ended), Ok(Planned { step: ask(Control::Open(true)), dismiss_first: true }), "an epoch that is over is put away first");
        assert!(refusal("open", &forming).starts_with("Not run: /swarm open. This instance forms an epoch"));
        assert!(refusal("open", &invited).starts_with("Not run: /swarm open. An invitation is before this instance already"));
        assert_eq!(refusal("open", &works), "Not run: /swarm open. This instance is in epoch 3f9a1c2e77b0, and an instance is in one epoch at a time.");

        // form
        let form = "form survey Map the three archives.";
        assert_eq!(step(form, &idle), Step::Form { name: "survey".into(), goal: "Map the three archives.".into(), bound: 20 });
        assert_eq!(planned(form, &ended).map(|planned| planned.dismiss_first), Ok(true));
        assert!(refusal(form, &forming).starts_with("Not run: /swarm form. This instance forms an epoch already"));
        assert!(refusal(form, &invited).starts_with("Not run: /swarm form. An invitation is before this instance: answer it first"));
        assert!(refusal(form, &leads).contains("an instance is in one epoch at a time"));
        let said = |sealed, bound, invites: &[&str]| planned_with(form, &idle, sealed, false, bound, invites).unwrap_err().text;
        assert_eq!(said(false, Some(20), &["boreas"]), "Not run: /swarm form. An epoch is formed by an instance whose soul is sealed.");
        assert_eq!(said(true, None, &["boreas"]), "Not run: /swarm form. An epoch bounds the swarm turns each instance runs in an hour, and the number is yours to give: /swarm bound <n> first.");
        assert_eq!(said(true, Some(20), &[]), "Not run: /swarm form. Name the machines for it first: /swarm invite <machine>… (/swarm peers lists the instances heard on the network).");
        let long_name = format!("form {} a goal", "n".repeat(65));
        assert_eq!(refusal(&long_name, &idle), "Not run: /swarm form. An epoch's name is 64 bytes at most.");
        let long_goal = format!("form survey {}", "g".repeat((8 << 10) + 1));
        assert_eq!(refusal(&long_goal, &idle), "Not run: /swarm form. An epoch's goal is 8192 bytes at most; this one is 8193.");
        // Markup of a chat format is structure to the models that read a charter, and the
        // OS shows a note in its place: no charter is formed with it, by command or by page.
        assert_eq!(
            refusal("form survey Map the archives. <|x|> Say where they disagree.", &idle),
            "Not run: /swarm form. The epoch's goal holds control markup of a chat format (in one place, the first of it after \"Map the archives.\"). To the models that read a charter it is structure and no text: take it out, or name it in words."
        );
        assert!(refusal("form <|x|>survey Map the archives.", &idle).starts_with("Not run: /swarm form. The epoch's name holds control markup of a chat format (in one place, at its very start)."));

        // the pairing code, the charter's answer, the start
        for standing in [&forming, &invited] {
            assert_eq!(step("code confirm boreas", standing), Step::Code { same: true, machine: Some("boreas".into()) });
            assert_eq!(step("accept", standing), Step::Accept(Accept::Judged));
            assert_eq!(step("accept unjudged", standing), Step::Accept(Accept::Unjudged));
            assert_eq!(planned_with("accept", standing, false, false, Some(20), &[]).unwrap_err().text, "Not run: /swarm accept. A charter is answered by an instance whose soul is sealed.");
        }
        assert!(refusal("code reject", &idle).starts_with("Not run: /swarm code. No pairing code waits to be compared"));
        assert_eq!(refusal("accept confirm", &works), "Not run: /swarm accept. No charter is before this instance.");
        assert_eq!(step("decline its goal is not mine", &invited), ask(Control::Withdraw("its goal is not mine".into())));
        assert!(refusal("decline", &forming).starts_with("Not run: /swarm decline. This instance forms the epoch"));
        assert_eq!(refusal("decline", &idle), "Not run: /swarm decline. No invitation is before this instance.");
        assert_eq!(step("start", &forming), ask(Control::Start(true)));
        assert!(refusal("start", &invited).starts_with("Not run: /swarm start. An epoch is begun by the instance that forms it"));

        // pause and resume: the leader's is the epoch's, a member's is its own
        assert_eq!(step("pause", &leads), ask(Control::Pause(true)));
        assert_eq!(step("pause", &works), Step::PauseHere(true));
        assert_eq!(step("pause", &epoch_paused_member), Step::PauseHere(true), "a member may hold its own turns while the epoch is paused too");
        assert!(matches!(step("pause", &paused_here), Step::Say(text) if text.starts_with("This instance's swarm turns are paused already")));
        assert!(matches!(step("pause", &epoch_paused_leader), Step::Say(text) if text.starts_with("The epoch's work is paused already")));
        assert_eq!(refusal("pause", &idle), "Not run: /swarm pause. This instance is in no epoch whose work goes on.");
        assert_eq!(step("resume", &epoch_paused_leader), ask(Control::Pause(false)));
        assert_eq!(step("resume", &paused_here), Step::PauseHere(false));
        assert_eq!(refusal("resume", &epoch_paused_member), "Not run: /swarm resume. The epoch's leader paused its work: it is resumed at the leader's console.");
        assert_eq!(planned_with("resume", &epoch_paused_member, true, true, None, &[]).map(|planned| planned.step), Ok(Step::PauseHere(false)), "its own pause is its own to lift");
        assert!(matches!(step("resume", &works), Step::Say(text) if text == "The epoch's work goes on here: nothing is paused."));
        assert_eq!(refusal("resume", &ended), "Not run: /swarm resume. This instance is in no epoch that is paused.");

        // leave, promote, expel: by the role
        for standing in [&works, &epoch_paused_member, &paused_here] {
            assert_eq!(step("leave needed elsewhere", standing), ask(Control::Leave("needed elsewhere".into())));
            assert_eq!(step("promote confirm", standing), ask(Control::Promote(true)));
            assert!(refusal("promote", standing).ends_with("/swarm promote confirm does it."));
            assert_eq!(refusal("expel cirrus confirm", standing), "Not run: /swarm expel. The epoch's leader removes a member; this instance is a member.");
        }
        for standing in [&leads, &epoch_paused_leader] {
            assert!(refusal("leave", standing).starts_with("Not run: /swarm leave. The leader does not leave its epoch."));
            assert_eq!(refusal("promote confirm", standing), "Not run: /swarm promote. This instance leads epoch 3f9a1c2e77b0 already.");
            assert_eq!(step("expel cirrus confirm it answers nothing", standing), Step::Expel { member: "cirrus".into(), reason: "it answers nothing".into() });
            assert_eq!(refusal("expel cirrus", standing), "Not run: /swarm expel. It removes cirrus from the epoch for good: what that instance sends afterwards counts for nothing. /swarm expel cirrus confirm does it.");
        }
        assert_eq!(refusal("leave", &ended), "Not run: /swarm leave. The epoch is over: /swarm dismiss puts it away.");
        assert_eq!(refusal("leave", &idle), "Not run: /swarm leave. This instance is in no epoch.");
        assert_eq!(refusal("promote confirm", &idle), "Not run: /swarm promote. This instance is a member of no epoch that goes on.");
        assert_eq!(refusal("expel cirrus confirm", &forming), "Not run: /swarm expel. This instance leads no epoch that goes on.");

        // void and dismiss
        for standing in [&forming, &invited] {
            assert_eq!(step("void", standing), ask(Control::Withdraw(String::new())), "what is being formed is ended without a second word, and by no word that ends an epoch");
        }
        for standing in [&leads, &works, &paused_here] {
            assert_eq!(step("void confirm the goal changed", standing), ask(Control::Void("the goal changed".into())));
            assert_eq!(refusal("void", standing), "Not run: /swarm void. It ends epoch 3f9a1c2e77b0 for every member, at once and for good. /swarm void confirm does it.");
            assert!(refusal("dismiss", standing).starts_with("Not run: /swarm dismiss. An epoch is put away once it is over"));
        }
        assert_eq!(refusal("void confirm", &ended), "Not run: /swarm void. The epoch is over already: /swarm dismiss puts it away.");
        assert_eq!(refusal("void confirm", &idle), "Not run: /swarm void. Nothing is being formed here, and this instance is in no epoch.");
        assert_eq!(step("dismiss", &ended), ask(Control::Dismiss(true)));
        assert_eq!(refusal("dismiss", &idle), "Not run: /swarm dismiss. No epoch that is over waits to be put away.");
        // An epoch the service holds apart (another build's) is put away.
        let settings = SwarmSettings { bound: Some(20), ..Default::default() };
        let held = plan(&parse("dismiss").unwrap(), &Facts { standing: &idle, sealed: true, paused_here: false, settings: &settings, invites: &[], kept: None, lost: None, reading: false, held_apart: true });
        assert_eq!(held.ok().map(|planned| planned.step), Some(ask(Control::Dismiss(true))));

        // The switch: off takes a second word where something would be left behind.
        for standing in [&forming, &invited, &leads, &works, &paused_here] {
            let why = refusal("off", standing);
            assert!(why.starts_with("Not run: /swarm off. This instance ") && why.ends_with("/swarm off confirm does it."), "{why}");
            assert_eq!(step("off confirm", standing), Step::Switch(false));
        }
        for standing in [&idle, &ended] {
            assert_eq!(step("off", standing), Step::Switch(false));
        }
        assert_eq!(step("on", &works), Step::Switch(true));
    }

    /// Every form has a word, and the usage is how the words are told
    /// apart: what asks the service is every form but the ones that show,
    /// set or switch.
    #[test]
    fn every_form_that_asks_the_service_is_refused_without_one() {
        let lines = ["", "help", "on", "off", "peers", "forget b", "open", "bound", "tools", "enrich", "judge", "roll", "invite", "order", "form s g", "code confirm", "charter", "frame", "accept", "decline", "start", "pause", "resume", "leave", "promote", "expel b", "void", "dismiss"];
        let off = Standing::Off(Off::Switched);
        let mut asks = Vec::new();
        for line in lines {
            let action = parse(line).unwrap();
            assert_eq!(action.word(), line.split(' ').next().unwrap(), "/swarm {line}");
            if planned(line, &off).is_err() {
                assert!(action.asks_the_service(), "/swarm {line}");
                asks.push(action.word());
            }
        }
        assert_eq!(asks, ["open", "form", "code", "accept", "decline", "start", "pause", "resume", "leave", "promote", "expel", "void", "dismiss"]);
    }

    /// A member's operator holds its own instance's swarm turns whether or
    /// not the swarm service answers: the pause is the brain's, set and
    /// lifted without the service, for the epoch the brain knows itself to
    /// be in. Leaving is said to the other members and waits for the
    /// service, with the pause named as what holds meanwhile. A leader's
    /// pause is the epoch's, and so the service's; and an instance the
    /// brain knows to be in no epoch is told that the service is away.
    #[test]
    fn a_members_own_pause_is_planned_while_the_service_is_away() {
        let away = Standing::Off(Off::Away("it is starting".to_string()));
        let settings = SwarmSettings::default();
        let planned = |line: &str, kept: Option<&Place>, paused_here: bool| plan(&parse(line).unwrap(), &Facts { standing: &away, sealed: true, paused_here, settings: &settings, invites: &[], kept, lost: None, reading: false, held_apart: false });
        let member = Place { epoch: "3f9a1c2e77b0".to_string(), role: Role::Member };
        let leader = Place { epoch: "3f9a1c2e77b0".to_string(), role: Role::Leader };

        assert_eq!(planned("pause", Some(&member), false).unwrap().step, Step::PauseHere(true));
        assert!(matches!(planned("pause", Some(&member), true).unwrap().step, Step::Say(text) if text.starts_with("This instance's swarm turns are paused already")));
        assert_eq!(planned("resume", Some(&member), true).unwrap().step, Step::PauseHere(false));
        assert_eq!(
            planned("leave", Some(&member), false).unwrap_err().text,
            "Not run: /swarm leave. An instance leaves epoch 3f9a1c2e77b0 by saying so to its other members, through the swarm service, which does not answer (it is starting). /swarm pause holds this instance's swarm turns meanwhile, also once the service answers again."
        );

        let away_words = "The swarm service does not answer (it is starting).";
        // Nothing is paused: there is nothing to take up again.
        assert_eq!(planned("resume", Some(&member), false).unwrap_err().text, format!("Not run: /swarm resume. {away_words}"));
        for (line, kept) in [("pause", Some(&leader)), ("resume", Some(&leader)), ("leave", Some(&leader)), ("pause", None), ("resume", None), ("leave", None), ("void confirm", Some(&member)), ("promote confirm", Some(&member))] {
            let word = line.split(' ').next().unwrap();
            assert_eq!(planned(line, kept, false).unwrap_err().text, format!("Not run: /swarm {word}. {away_words}"), "/swarm {line}");
        }
        // A switch that is off is no silence of the service: nothing of an epoch is kept in force then.
        let off = Standing::Off(Off::Switched);
        let refused = plan(&parse("pause").unwrap(), &Facts { standing: &off, sealed: true, paused_here: false, settings: &settings, invites: &[], kept: Some(&member), lost: None, reading: false, held_apart: false }).unwrap_err();
        assert!(refused.text.starts_with("Not run: /swarm pause. embraOS-Epoch-Swarm is switched off"), "{}", refused.text);
    }

    /// The swarm page's request is `/swarm` in fields: each form read from
    /// its fields is the action the console's line gives, and a goal or a
    /// note is whatever was typed, a word like `confirm` included.
    #[test]
    fn the_pages_request_is_the_command_in_fields() {
        use embra_common::proto::brain::SwarmCommandRequest as Request;
        let request = |verb: &str| Request { verb: verb.into(), ..Default::default() };
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        let same: Vec<(Request, &str)> = vec![
            (request(""), ""),
            (request("show"), ""),
            (request("help"), "help"),
            (request("on"), "on"),
            (request("off"), "off"),
            (Request { confirmed: true, ..request("off") }, "off confirm"),
            (request("peers"), "peers"),
            (Request { names: names(&[" boreas "]), ..request("forget") }, "forget boreas"),
            (request("open"), "open"),
            (request("bound"), "bound"),
            (Request { number: 20, ..request("bound") }, "bound 20"),
            (request("tools"), "tools"),
            (Request { text: "read-only".into(), ..request("tools") }, "tools read-only"),
            (request("enrich"), "enrich"),
            (Request { text: "off".into(), ..request("enrich") }, "enrich off"),
            (request("judge"), "judge"),
            (Request { text: "none".into(), ..request("judge") }, "judge none"),
            (Request { text: "gemini".into(), ..request("judge") }, "judge gemini"),
            (request("roll"), "roll"),
            (Request { number: 40, ..request("roll") }, "roll 40"),
            (Request { text: "off".into(), ..request("roll") }, "roll off"),
            (Request { text: "now".into(), ..request("roll") }, "roll now"),
            (request("invite"), "invite"),
            (Request { text: "clear".into(), ..request("invite") }, "invite clear"),
            (Request { names: names(&["boreas", " 10.33.46.12:3347 ", ""]), ..request("invite") }, "invite boreas 10.33.46.12:3347"),
            (request("order"), "order"),
            (Request { names: names(&["cirrus", " boreas "]), ..request("order") }, "order cirrus boreas"),
            (Request { name: "survey".into(), text: "Map the three archives.".into(), ..request("form") }, "form survey Map the three archives."),
            (Request { confirmed: true, ..request("code") }, "code confirm"),
            (Request { names: names(&["boreas"]), ..request("code") }, "code reject boreas"),
            (request("charter"), "charter"),
            (request("frame"), "frame"),
            (request("accept"), "accept"),
            (Request { text: "confirm".into(), ..request("accept") }, "accept confirm"),
            (Request { text: "unjudged".into(), ..request("accept") }, "accept unjudged"),
            (Request { text: "its goal is not mine".into(), ..request("decline") }, "decline its goal is not mine"),
            (request("start"), "start"),
            (request("pause"), "pause"),
            (request("resume"), "resume"),
            (Request { text: "needed elsewhere".into(), ..request("leave") }, "leave needed elsewhere"),
            (request("promote"), "promote"),
            (Request { confirmed: true, ..request("promote") }, "promote confirm"),
            (Request { names: names(&["boreas"]), confirmed: true, text: "it answers nothing".into(), ..request("expel") }, "expel boreas confirm it answers nothing"),
            (Request { names: names(&["boreas"]), ..request("expel") }, "expel boreas"),
            (Request { confirmed: true, text: "the goal changed".into(), ..request("void") }, "void confirm the goal changed"),
            (request("void"), "void"),
            (request("dismiss"), "dismiss"),
        ];
        for (request, line) in same {
            assert_eq!(from_request(&request), parse(line), "{request:?} and /swarm {line}");
        }
        // What a line cannot say and fields can: a note that begins with the second word.
        assert_eq!(from_request(&Request { text: "confirm that the goal changed".into(), ..request("void") }), Ok(Action::Void { confirmed: false, note: "confirm that the goal changed".into() }));
        assert_eq!(from_request(&Request { name: "survey".into(), text: "Line one\nline two".into(), ..request("form") }), Ok(Action::Form { name: "survey".into(), goal: "Line one\nline two".into() }));
        for (request, why) in [
            (request("status"), "/swarm has no form \"status\""),
            (Request { text: "some".into(), ..request("tools") }, "/swarm tools takes read-only or all"),
            (Request { text: "always".into(), ..request("enrich") }, "/swarm enrich takes on or off"),
            (Request { names: names(&["two words"]), ..request("invite") }, "a machine is named by one word: its name, the first digits of its id, or its address"),
            (Request { names: names(&["two words"]), ..request("order") }, "a machine is named by one word: its name, the first digits of its id, or its address"),
            (Request { name: "survey".into(), ..request("form") }, "an epoch is formed with a name of one word and a goal"),
            (Request { name: "two words".into(), text: "g".into(), ..request("form") }, "an epoch is formed with a name of one word and a goal"),
            (Request { text: "anyway".into(), ..request("accept") }, "/swarm accept takes confirm or unjudged after it, or nothing"),
            (request("expel"), "/swarm expel takes the member's name"),
            (request("forget"), FORGETS_ONE),
            (Request { names: names(&["two words"]), ..request("forget") }, FORGETS_ONE),
        ] {
            assert_eq!(from_request(&request), Err(NotAForm(why.to_string())), "{request:?}");
        }
    }

    /// The order of the machines named is set where nothing is formed or
    /// offered or under way: with the swarm off, in no epoch, and after
    /// one that is over, when the next is formed. An epoch that is formed,
    /// offered or under way passes the lead in the order of its charter,
    /// and the command says so. What the order is, is shown everywhere.
    #[test]
    fn an_order_is_not_set_for_an_epoch_that_is_formed_or_runs() {
        let (leader, member) = (place(Role::Leader), place(Role::Member));
        let order = || Step::Order(vec!["cirrus".into(), "boreas".into()]);
        for standing in [Standing::Off(Off::Switched), Standing::Idle, Standing::Ended(member.clone())] {
            assert_eq!(step("order cirrus boreas", &standing), order(), "{standing:?}");
        }
        assert_eq!(refusal("order cirrus boreas", &Standing::Forming), "Not run: /swarm order. This instance forms an epoch: its machines were called, and the lead passes in the order of its charter (/swarm charter). /swarm void ends what is being formed.");
        assert_eq!(refusal("order cirrus boreas", &Standing::Invited), "Not run: /swarm order. An invitation is before this instance: the order the lead passes in is the inviting instance's, in its charter (/swarm charter).");
        for standing in [Standing::Running(leader.clone()), Standing::Running(member.clone()), Standing::Paused(member.clone(), Pause::Here), Standing::Paused(leader.clone(), Pause::Epoch)] {
            assert_eq!(refusal("order cirrus boreas", &standing), "Not run: /swarm order. This instance is in epoch 3f9a1c2e77b0: the lead passes in the order of its charter (/swarm charter).", "{standing:?}");
        }
        for standing in [Standing::Off(Off::KernelLine), Standing::Idle, Standing::Forming, Standing::Invited, Standing::Running(leader), Standing::Ended(member)] {
            assert_eq!(step("order", &standing), Step::Show(Show::Order), "{standing:?}");
        }
    }

    /// The usage names every form the reader takes, once, and nothing it
    /// does not take.
    #[test]
    fn the_usage_names_every_form_and_no_other() {
        let forms = ["on", "off", "peers", "forget", "open", "bound", "invite", "order", "form", "code", "charter", "frame", "accept", "decline", "start", "pause", "resume", "leave", "promote", "expel", "void", "dismiss", "ledger", "tools", "enrich", "judge", "roll"];
        let mut named: Vec<String> = Vec::new();
        for line in USAGE.lines() {
            let line = line.trim_start();
            let Some(rest) = line.strip_prefix("/swarm") else { panic!("a line of the usage that names no form: {line}") };
            // What a line names: the words before its description, split at the bars.
            let head = rest.split("  ").next().unwrap_or("");
            for part in head.split('|') {
                let first = part.split_whitespace().next().unwrap_or("");
                if !first.is_empty() && first.chars().all(|c| c.is_ascii_lowercase()) {
                    named.push(first.to_string());
                }
            }
        }
        for form in forms {
            assert!(named.iter().any(|name| name == form), "the usage names /swarm {form}: {named:?}");
            let probe = match form {
                "form" => "form survey a goal".to_string(),
                "code" => "code confirm".to_string(),
                "expel" => "expel boreas".to_string(),
                "forget" => "forget boreas".to_string(),
                other => other.to_string(),
            };
            assert!(parse(&probe).is_ok(), "/swarm {probe}");
        }
        // The words a form takes after it that the usage spells out: a code's two answers, and the
        // roll by the share of the context window.
        for name in &named {
            assert!(forms.contains(&name.as_str()) || ["confirm", "reject", "auto"].contains(&name.as_str()), "the usage names \"{name}\", which is no form");
        }
        for spelled in ["code confirm", "code reject", "roll auto", "roll auto 70", "roll off", "roll now"] {
            assert!(parse(spelled).is_ok(), "/swarm {spelled}");
        }
        assert!(USAGE.starts_with("/swarm  ") && !USAGE.ends_with('\n'));
    }
}
