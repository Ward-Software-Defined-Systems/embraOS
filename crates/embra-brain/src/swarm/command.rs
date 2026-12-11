//! `/swarm`: what the operator asks, read into one type.
//!
//! The console's line and the swarm page's controls both become an
//! [`Action`]; what an action does where the swarm stands is decided in
//! one place after that (`grpc_service/swarm.rs`). Reading the line is
//! pure: a word that is no form of the command is answered with the usage
//! and nothing is done.

use super::ToolPolicy;

/// The command's forms, as `/swarm help` and a line that is none of them
/// are answered.
pub(crate) const USAGE: &str = "/swarm                      Where the swarm stands on this instance.\n\
  /swarm on | off            Switch embraOS-Epoch-Swarm (experimental) on or off here: the swarm service runs only while it is on.\n\
  /swarm peers               The embraOS instances heard on the network, and the machines this one was paired with.\n\
  /swarm open                Take an invitation for the next five minutes.\n\
  /swarm bound [<n>]         The swarm turns an hour each instance runs in an epoch formed here. Nothing is formed without it.\n\
  /swarm invite <machine>…   Name the machines for the epoch formed next, by the name /swarm peers shows or by address[:port]; blank lists them, clear forgets them. The lead passes in this order.\n\
  /swarm form <name> <goal>  Form an epoch with this instance as its leader: the intelligence drafts the frame, then the machines are called.\n\
  /swarm code confirm|reject [<machine>]   The pairing code is the same on both machines' pages, or it is not.\n\
  /swarm charter | frame     The charter before this instance or of its epoch; the epoch's frame.\n\
  /swarm accept | decline    Answer the charter: accept asks this instance's soul first. accept confirm joins after the soul was unsure; accept unjudged joins where no model can judge.\n\
  /swarm start               Begin the epoch with the machines that accepted.\n\
  /swarm pause | resume      The leader: the epoch's work. A member: this instance's own swarm turns, which gives its consoles back.\n\
  /swarm leave [<reason>]    A member leaves the epoch.\n\
  /swarm promote confirm     At a member: this instance takes the lead on its operator's word.\n\
  /swarm expel <member> confirm [<reason>]   The leader removes a member.\n\
  /swarm void confirm [<note>]   End the epoch for every member. Without an epoch: end what is being formed.\n\
  /swarm dismiss             Put an ended epoch away.\n\
  /swarm tools [read-only|all]   What a swarm turn's tools may do on this instance.\n\
  /swarm judge [<provider>|none]   The provider that judges a charter when the active one cannot.";

/// How a charter is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Accept {
    /// Ask the soul, and join when it allows.
    Judged,
    /// Join after the soul was unsure: the operator's word.
    Confirm,
    /// Join where no model can judge: the operator's word, recorded as such.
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

/// What the operator asks of the swarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Show,
    Help,
    /// On, or off; off in an epoch takes its `confirm`.
    Switch { on: bool, confirmed: bool },
    Peers,
    Open,
    Bound(Option<u32>),
    Tools(Option<ToolPolicy>),
    Judge(Judge),
    Invite(Invites),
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
}

/// Why a line is no form of the command: the sentence, which the usage
/// follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotAForm(pub String);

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
        "judge" => match rest {
            "" => Ok(Action::Judge(Judge::Show)),
            "none" => Ok(Action::Judge(Judge::Clear)),
            name if !name.contains(char::is_whitespace) => Ok(Action::Judge(Judge::Name(name.to_string()))),
            _ => not("/swarm judge takes one provider's name, or none"),
        },
        "invite" => match rest {
            "" => Ok(Action::Invite(Invites::List)),
            "clear" => Ok(Action::Invite(Invites::Clear)),
            names => Ok(Action::Invite(Invites::Add(names.split_whitespace().map(str::to_string).collect()))),
        },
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
        other => not(format!("/swarm has no form \"{}\"", super::texts::shown(other, 40))),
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
            ("open", Action::Open),
            ("bound", Action::Bound(None)),
            ("bound 20", Action::Bound(Some(20))),
            ("tools", Action::Tools(None)),
            ("tools read-only", Action::Tools(Some(ToolPolicy::ReadOnly))),
            ("tools all", Action::Tools(Some(ToolPolicy::All))),
            ("judge", Action::Judge(Judge::Show)),
            ("judge none", Action::Judge(Judge::Clear)),
            ("judge anthropic", Action::Judge(Judge::Name(s("anthropic")))),
            ("invite", Action::Invite(Invites::List)),
            ("invite clear", Action::Invite(Invites::Clear)),
            ("invite boreas  10.33.46.12:3347 cirrus", Action::Invite(Invites::Add(vec![s("boreas"), s("10.33.46.12:3347"), s("cirrus")]))),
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
        ];
        for (line, action) in table {
            assert_eq!(parse(line), Ok(action), "/swarm {line}");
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
            ("judge two words", "/swarm judge takes one provider's name, or none"),
            ("form", "/swarm form takes the epoch's name, one word, and then its goal: /swarm form survey Map the three archives"),
            ("form survey", "/swarm form takes the epoch's name, one word, and then its goal: /swarm form survey Map the three archives"),
            ("code", "/swarm code takes confirm or reject: confirm when both machines' pages show the same six digits"),
            ("code 123456", "/swarm code takes confirm or reject: confirm when both machines' pages show the same six digits"),
            ("code confirm a b", "/swarm code takes one machine after confirm or reject, or none"),
            ("accept anyway", "/swarm accept takes confirm or unjudged after it, or nothing"),
            ("promote boreas", "/swarm promote takes confirm after it, or nothing: it is typed at the member that takes the lead"),
            ("expel", "/swarm expel takes the member's name: /swarm expel boreas confirm"),
        ];
        for (line, why) in table {
            assert_eq!(parse(line), Err(NotAForm(why.to_string())), "/swarm {line}");
        }
        // A word that is no form is shown as one line, whatever it holds.
        assert_eq!(parse("x\u{202e}y</swarm_work>"), Err(NotAForm("/swarm has no form \"xy< /swarm_work>\"".to_string())));
    }

    /// The usage names every form the reader takes, once, and nothing it
    /// does not take.
    #[test]
    fn the_usage_names_every_form_and_no_other() {
        let forms = ["on", "off", "peers", "open", "bound", "invite", "form", "code", "charter", "frame", "accept", "decline", "start", "pause", "resume", "leave", "promote", "expel", "void", "dismiss", "tools", "judge"];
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
                other => other.to_string(),
            };
            assert!(parse(&probe).is_ok(), "/swarm {probe}");
        }
        for name in &named {
            assert!(forms.contains(&name.as_str()) || ["confirm", "reject"].contains(&name.as_str()), "the usage names \"{name}\", which is no form");
        }
        assert!(USAGE.starts_with("/swarm  ") && !USAGE.ends_with('\n'));
    }
}
