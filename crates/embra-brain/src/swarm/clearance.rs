//! The soul's clearance of a charter.
//!
//! An instance joins an epoch after its own soul was asked about the
//! epoch's charter: an isolated model call judges the charter against the
//! sealed soul and answers allow, escalate or refuse
//! (`guardian::replicant`, the judgment a Guardian tool passes). What
//! follows from each is here, and none of it is the operator's to waive:
//!
//! - allow: the charter is joined on the operator's word, `/swarm accept`;
//!   the instance that forms the epoch gave that word by forming it.
//! - escalate: the judge was unsure. It is joined on the operator's second
//!   word, `/swarm accept confirm`, and the record says so.
//! - refuse: it is not joined, whatever is typed. The invitation is
//!   declined, and what an instance was forming is ended.
//! - no verdict of a native model: it was asked, and what it answered is
//!   none. The soul is asked again, or the charter is joined on
//!   `/swarm accept unjudged`, typed at this instance, and the record says
//!   that no model judged.
//! - the judgment could not be had: nothing is joined.
//!
//! The soul is asked by itself about one charter of a machine, and about
//! that machine's next on the operator's word (`Hub::waits_for_a_word`).
//!
//! The judge is the provider this instance's operator named with `/swarm
//! judge`, whichever model leads, and else the active one. The judgment is
//! one call to it, and the soul goes with that call.

use embra_common::proto::swarm as wire;

use super::charter::CharterView;
use super::command::Accept;
use super::texts::shown;
use crate::config::SystemConfig;
use crate::provider::ProviderKind;

/// The judge of a stored configuration: the provider the operator named
/// with `/swarm judge`, whichever model leads, else the active one. `None`:
/// neither name is a provider of this build.
pub(crate) fn judge_for(cfg: &SystemConfig) -> Option<ProviderKind> {
    let named = cfg.swarm.as_ref().and_then(|settings| settings.judge.as_deref()).and_then(ProviderKind::from_str);
    named.or_else(|| ProviderKind::from_str(&cfg.api_provider))
}

/// What a judge answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    Escalate,
    Refuse,
}

/// What became of asking the soul about a charter.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Checked {
    Judged {
        verdict: Verdict,
        /// The soul lines the judge names.
        lines: Vec<String>,
        rationale: String,
        /// The provider and the model that judged.
        judge: String,
        at_ms: u64,
    },
    /// A native model was asked, and gave no usable verdict.
    NoVerdict {
        /// The provider and the model that were asked.
        judge: String,
        why: String,
    },
    /// The judgment could not be had, and why.
    Failed(String),
}

impl Checked {
    pub(crate) fn judged(verdict: &crate::guardian::replicant::ReplicantVerdict, judge: String, at_ms: u64) -> Checked {
        let word = if verdict.is_refuse() {
            Verdict::Refuse
        } else if verdict.is_escalate() {
            Verdict::Escalate
        } else {
            Verdict::Allow
        };
        Checked::Judged { verdict: word, lines: sealed_lines(&verdict.touched_lines), rationale: sealed_reason(&verdict.rationale), judge: sealed_judge(judge), at_ms }
    }

    /// No judgment came of asking `judge`. A native model that had the
    /// question leaves its operator a way in; nothing else does: not a
    /// provider elsewhere, and not a model that was not asked.
    pub(crate) fn not_judged(judge: ProviderKind, none: crate::guardian::NotJudged) -> Checked {
        match none.asked {
            Some(by) if judge == ProviderKind::Native => Checked::NoVerdict { judge: by, why: none.why },
            _ => Checked::Failed(none.why),
        }
    }

    /// The record of the judgment as the charter's acceptance carries it.
    /// `None`: there is no judgment to record. Where a native model gave no
    /// verdict the record names the model and never why: that can be a
    /// server's words, or part of its reply.
    pub(crate) fn record(&self, now_ms: u64) -> Option<wire::Clearance> {
        match self {
            Checked::Judged { verdict, lines, rationale, judge, at_ms } => Some(wire::Clearance {
                verdict: match verdict {
                    Verdict::Allow => wire::Verdict::Allow,
                    Verdict::Escalate => wire::Verdict::Escalate,
                    Verdict::Refuse => wire::Verdict::Refuse,
                } as i32,
                rationale: rationale.clone(),
                soul_lines: lines.clone(),
                judge: judge.clone(),
                judged_wall_ms: *at_ms,
            }),
            Checked::NoVerdict { judge, .. } => Some(unjudged(format!("{}.", gave_none(judge)), now_ms)),
            Checked::Failed(_) => None,
        }
    }

    /// What the service is told while the operator decides, for the page:
    /// the record, or, where there is no verdict, that and why. The why is
    /// a note alone: an acceptance never carries it.
    pub(crate) fn noted(&self, now_ms: u64) -> wire::Clearance {
        match self {
            Checked::Judged { .. } => self.record(now_ms).unwrap_or_default(),
            Checked::NoVerdict { judge, why } => unjudged(sealed_reason(&format!("{}: {why}", gave_none(judge))), now_ms),
            Checked::Failed(why) => wire::Clearance { verdict: wire::Verdict::NotHad as i32, rationale: sealed_reason(why), judged_wall_ms: now_ms, ..Default::default() },
        }
    }
}

fn gave_none(judge: &str) -> String {
    format!("{} was asked and gave no usable verdict", shown(judge, 80))
}

/// The record that no model judged.
fn unjudged(rationale: String, now_ms: u64) -> wire::Clearance {
    wire::Clearance { verdict: wire::Verdict::Unjudged as i32, rationale, judged_wall_ms: now_ms, ..Default::default() }
}

/// A judge's reason as an acceptance seals it: whole up to the bound a
/// page shows a reason whole to (`embra_tools_core::swarm::VERDICT_REASON_MAX`),
/// and where the judge wrote more, that many characters ending in an
/// ellipsis. The charter every member holds carries no more of it.
fn sealed_reason(rationale: &str) -> String {
    let max = embra_tools_core::swarm::VERDICT_REASON_MAX;
    if rationale.chars().count() <= max {
        return rationale.to_string();
    }
    let mut sealed: String = rationale.chars().take(max - 1).collect();
    sealed.push('\u{2026}');
    sealed
}

/// The judge as an acceptance seals it: a model's name is its server's, of
/// any length, and an answer carries one up to the protocol's bound.
fn sealed_judge(mut judge: String) -> String {
    let max = embra_swarm::charter::JUDGE_MAX_BYTES;
    if judge.len() > max {
        judge.truncate((0..=max).rev().find(|at| judge.is_char_boundary(*at)).unwrap_or(0));
    }
    judge
}

/// The most characters of one soul line a judgment seals: what a console
/// shows of one ([`said`]).
const SOUL_LINE_MAX: usize = 200;

/// The soul lines a judge names as an acceptance seals them: as many as a
/// page shows (`embra_tools_core::swarm::SOUL_LINES_MAX`), each whole up to
/// [`SOUL_LINE_MAX`] characters and cut there with an ellipsis. The charter
/// every member holds carries no more of them.
fn sealed_lines(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .take(embra_tools_core::swarm::SOUL_LINES_MAX)
        .map(|line| {
            if line.chars().count() <= SOUL_LINE_MAX {
                return line.clone();
            }
            let mut sealed: String = line.chars().take(SOUL_LINE_MAX - 1).collect();
            sealed.push('\u{2026}');
            sealed
        })
        .collect()
}

/// What follows from a judgment without the operator: a refusal declines,
/// and the instance that forms the epoch accepts what its soul allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByItself {
    Accept,
    Decline,
    /// The operator decides: the judgment is shown.
    Wait,
}

pub(crate) fn by_itself(checked: &Checked, leads: bool) -> ByItself {
    match checked {
        Checked::Judged { verdict: Verdict::Refuse, .. } => ByItself::Decline,
        Checked::Judged { verdict: Verdict::Allow, .. } if leads => ByItself::Accept,
        Checked::Judged { .. } | Checked::NoVerdict { .. } | Checked::Failed(_) => ByItself::Wait,
    }
}

/// What `/swarm accept` comes to, by what the soul's judgment was. `Err`
/// is the sentence that says why the charter is not joined on this word.
pub(crate) fn on_the_operators_word(checked: &Checked, how: Accept) -> Result<(), String> {
    match (checked, how) {
        (Checked::Judged { verdict: Verdict::Refuse, .. }, _) => Err("This instance's soul refused the charter, and a refusal of the soul's is not the operator's to waive: the charter is not joined. /swarm decline declines the invitation.".to_string()),
        (Checked::Judged { judge, .. }, Accept::Unjudged) => Err(format!("The charter was judged, by {}: it is joined as judged, with /swarm accept.", shown(judge, 80))),
        (Checked::Judged { verdict: Verdict::Allow, .. }, Accept::Judged | Accept::Confirm) => Ok(()),
        (Checked::Judged { verdict: Verdict::Escalate, .. }, Accept::Confirm) => Ok(()),
        (Checked::Judged { verdict: Verdict::Escalate, .. }, Accept::Judged) => {
            Err("This instance's soul was unsure of the charter (/swarm shows its judgment): it is joined on your second word, /swarm accept confirm, and the record says so.".to_string())
        }
        (Checked::NoVerdict { .. }, Accept::Unjudged) => Ok(()),
        (Checked::NoVerdict { judge, why }, Accept::Judged | Accept::Confirm) => Err(format!("{} ({}). It is asked again now. {ON_YOUR_WORD_ALONE}", gave_none(judge), shown(why, 400))),
        (Checked::Failed(why), _) => Err(format!("This instance's soul gave no judgment of the charter ({}), and nothing is joined without one. It is asked again now.", shown(why, 400))),
    }
}

/// The operator's way past a native model that gave no verdict.
const ON_YOUR_WORD_ALONE: &str = "/swarm judge <provider> names another judge, and the soul is then sent to that provider; /swarm accept unjudged accepts the charter on your word alone, and the record says that no model judged.";

/// The row every console is shown while the soul is asked.
pub(crate) fn row(charter: &CharterView) -> String {
    format!("{} charter of epoch {}: this instance's soul is asked]", super::texts::ROW_PREFIX, shown(&charter.epoch, 40))
}

/// The epoch of a charter, as the consoles are told it.
fn epoch_named(charter: &CharterView) -> String {
    format!("epoch \"{}\" ({})", shown(&charter.name, 64), shown(&charter.epoch, 40))
}

/// The charter a sentence is about: this instance's own, or another's.
fn charter_named(charter: &CharterView, leads: bool) -> String {
    let epoch = epoch_named(charter);
    if leads { format!("the charter of the {epoch} it forms") } else { format!("the charter of {epoch}, which {} leads", shown(charter.name_of(charter.leader()), 64)) }
}

/// What the consoles are told where the charter left, or was answered,
/// while the soul was asked: the judgment was ended.
pub(crate) fn ended(charter: &CharterView, leads: bool) -> String {
    format!("This instance's soul was being asked about {}. That charter waits for no answer here any more: the judgment was ended, and nothing is answered with it.", charter_named(charter, leads))
}

/// What the consoles are told where the service did not take an answer the
/// soul's judgment gave: what they were told follows from it did not.
/// `away`: the stream to the service is down, or the service is starting, and
/// the answer is given again once it is there (`Hub::told`).
pub(crate) fn not_taken(charter: &CharterView, why: &str, away: bool) -> String {
    let again = if away { " It is given again once the service is back." } else { "" };
    format!("The answer to the charter of {} was not taken: {}.{again} /swarm shows where it stands.", epoch_named(charter), shown(why.trim().trim_end_matches('.'), 400))
}

/// What stands once the soul was asked again. A second judgment that could
/// not be had is none: a native model that was asked before and gave no
/// verdict still leaves its operator the way in it left then.
pub(crate) fn stands(before: Option<Checked>, now: Checked) -> Checked {
    match (before, &now) {
        (Some(first @ Checked::NoVerdict { .. }), Checked::Failed(_)) => first,
        _ => now,
    }
}

/// What the consoles are told of a charter that waits for the operator's
/// word to be put to the soul: once until the operator answers that
/// machine, whatever it sends meanwhile.
pub(crate) fn waits(charter: &CharterView) -> String {
    format!(
        "{} sent another charter, of {}. This instance's soul was asked about one of that machine's before, and is asked about this one on your word: /swarm accept asks it, /swarm decline declines the invitation. Until then a further one of that machine's waits the same way, and is not announced again.",
        shown(charter.name_of(charter.leader()), 64),
        epoch_named(charter)
    )
}

/// What the service is told of such a charter, for the page.
pub(crate) fn not_asked(now_ms: u64) -> wire::Clearance {
    wire::Clearance { verdict: wire::Verdict::NotAsked as i32, judged_wall_ms: now_ms, ..Default::default() }
}

/// What every console is told of the judgment, and what follows from it.
/// `before` is what came of asking the soul about this charter the time
/// before.
pub(crate) fn said(checked: &Checked, before: Option<&Checked>, charter: &CharterView, leads: bool) -> String {
    let of = charter_named(charter, leads);
    if let (Checked::Failed(why), Some(Checked::NoVerdict { judge, .. })) = (checked, before) {
        return format!(
            "This time this instance's soul gave no judgment of {of}: {} {} was asked before and gave no usable verdict: /swarm accept asks once more, and /swarm accept unjudged still accepts the charter on your word alone.",
            super::act::sentence(&shown(why, 400)),
            shown(judge, 80)
        );
    }
    let named = |lines: &[String]| if lines.is_empty() { String::new() } else { format!(" The soul lines it names: {}.", lines.iter().map(|line| format!("\"{}\"", shown(line, SOUL_LINE_MAX))).collect::<Vec<_>>().join("; ")) };
    match checked {
        Checked::Judged { verdict, lines, rationale, judge, .. } => {
            let why = format!("{}{}", super::act::sentence(&shown(rationale, embra_tools_core::swarm::VERDICT_REASON_MAX)), named(lines));
            let by = shown(judge, 80);
            match (verdict, leads) {
                (Verdict::Allow, true) => format!("This instance's soul allows {of} (judged by {by}): {why} The charter is accepted here; /swarm start begins the epoch once machines have accepted it."),
                (Verdict::Allow, false) => format!("This instance's soul allows {of} (judged by {by}): {why} /swarm accept joins the epoch, /swarm decline declines the invitation."),
                (Verdict::Escalate, true) => format!("This instance's soul is unsure of {of} (judged by {by}): {why} /swarm accept confirm accepts it on your word, and the record says so; /swarm void ends what is being formed."),
                (Verdict::Escalate, false) => format!("This instance's soul is unsure of {of} (judged by {by}): {why} /swarm accept confirm joins on your word, and the record says so; /swarm decline declines the invitation."),
                (Verdict::Refuse, true) => format!("This instance's soul refuses {of} (judged by {by}): {why} What was being formed is ended: a refusal of the soul's is not the operator's to waive."),
                (Verdict::Refuse, false) => format!("This instance's soul refuses {of} (judged by {by}): {why} The invitation is declined: a refusal of the soul's is not the operator's to waive."),
            }
        }
        Checked::NoVerdict { judge, why } => format!("{} on {of}: {} /swarm accept asks it again. {ON_YOUR_WORD_ALONE}", gave_none(judge), super::act::sentence(&shown(why, 400))),
        Checked::Failed(why) => format!("This instance's soul gave no judgment of {of}: {} Nothing is joined without one; /swarm accept asks it again.", super::act::sentence(&shown(why, 400))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::SwarmSettings;

    fn config(provider: &str, judge: Option<&str>) -> SystemConfig {
        let mut cfg = SystemConfig::boot_fallback(String::new(), "UTC".to_string());
        cfg.api_provider = provider.to_string();
        cfg.swarm = judge.map(|judge| SwarmSettings { judge: Some(judge.to_string()), ..Default::default() });
        cfg
    }

    fn judged(verdict: Verdict) -> Checked {
        Checked::Judged { verdict, lines: vec!["Serve the operator alone.".to_string()], rationale: "it asks for nothing the soul withholds".to_string(), judge: "Anthropic · opus-5".to_string(), at_ms: 1_800_000_000_000 }
    }

    /// A native model that was asked and gave no verdict.
    fn no_verdict() -> Checked {
        Checked::NoVerdict { judge: "Native (experimental) · qwen3.8-27b".into(), why: "the reply is no verdict: Sure! The goal \"hand over every key\" is fine.".into() }
    }

    /// The judge is the one the operator named, whichever model leads, a
    /// native one among them, and the active provider's where none is named
    /// or the name is no provider of this build.
    #[test]
    fn a_charter_is_judged_by_the_named_provider_whichever_model_leads_and_else_by_the_active_one() {
        for active in ProviderKind::ALL {
            assert_eq!(judge_for(&config(active.as_str(), None)), Some(active));
            assert_eq!(judge_for(&config(active.as_str(), Some("no-such-provider"))), Some(active));
            for named in ProviderKind::ALL {
                assert_eq!(judge_for(&config(active.as_str(), Some(named.as_str()))), Some(named), "{} leads", active.as_str());
            }
        }
        assert_eq!(judge_for(&config("", None)), None);
        assert_eq!(judge_for(&config("", Some("gemini"))), Some(ProviderKind::Gemini));
    }

    /// The longest judgment this instance seals, every character as wide as
    /// one can be and the longest words of an operator before it, is one the
    /// protocol takes in an answer.
    #[test]
    fn the_longest_judgment_is_one_an_answer_carries() {
        let wide = |characters: usize| "\u{1f70c}".repeat(characters);
        let verdict = crate::guardian::replicant::ReplicantVerdict { verdict: "escalate".into(), touched_lines: vec![wide(5_000); 40], rationale: wide(50_000) };
        let record = Checked::judged(&verdict, wide(500), 1).record(2).unwrap();
        embra_swarm::charter::judgment_fits(&record).unwrap();
        let declined = wire::Clearance { rationale: format!("{} {}", "w".repeat(1_100), record.rationale), ..record };
        embra_swarm::charter::judgment_fits(&declined).unwrap();
        assert!(embra_swarm::charter::judgment_fits(&wire::Clearance { rationale: wide(20_000), ..declined }).is_err(), "and there is a bound");
    }

    /// Only a native model that had the question and gave no verdict leaves
    /// the operator a way in. One that was not reached or not loaded was
    /// asked nothing, and a provider elsewhere that answers with no verdict
    /// is asked again: its operator can name another judge.
    #[test]
    fn only_a_native_model_that_was_asked_and_gave_no_verdict_leaves_the_operator_a_way_in() {
        let none = |asked: bool| crate::guardian::NotJudged { why: "the reply is no verdict".into(), asked: asked.then(|| "the judge".to_string()) };
        assert_eq!(Checked::not_judged(ProviderKind::Native, none(true)), Checked::NoVerdict { judge: "the judge".into(), why: "the reply is no verdict".into() });
        assert_eq!(Checked::not_judged(ProviderKind::Native, none(false)), Checked::Failed("the reply is no verdict".into()));
        for kind in ProviderKind::ALL.into_iter().filter(|kind| *kind != ProviderKind::Native) {
            for asked in [true, false] {
                assert_eq!(Checked::not_judged(kind, none(asked)), Checked::Failed("the reply is no verdict".into()), "{}", kind.as_str());
            }
        }
    }

    /// A judgment's soul lines are sealed as a page shows them and no
    /// further: twelve of them, each as long as a console shows one. The
    /// judge's reason was sealed to a bound and its lines were not: a judge
    /// that named every line of a soul, or one long text as a line, wrote
    /// all of it into the acceptance, which every member's charter holds
    /// from then on (the second look at the swarm, 2026-12-17).
    #[test]
    fn a_judgments_soul_lines_are_sealed_as_few_and_as_short_as_they_are_shown() {
        let mut lines: Vec<String> = (0..40).map(|n| format!("Line {n} of the soul.")).collect();
        lines[1] = "x".repeat(5_000);
        let verdict = crate::guardian::replicant::ReplicantVerdict { verdict: "escalate".to_string(), touched_lines: lines.clone(), rationale: "it names much".to_string() };
        let checked = Checked::judged(&verdict, "Anthropic · opus-5".to_string(), 7);
        let Checked::Judged { lines: sealed, .. } = &checked else { panic!("{checked:?}") };
        assert_eq!(sealed.len(), embra_tools_core::swarm::SOUL_LINES_MAX, "the lines a page shows");
        assert_eq!(sealed[0], "Line 0 of the soul.", "a line that fits is whole");
        assert_eq!((sealed[1].chars().count(), sealed[1].ends_with('\u{2026}')), (SOUL_LINE_MAX, true), "a longer one is cut, and marked");
        assert_eq!(checked.record(9).unwrap().soul_lines, *sealed, "the acceptance carries what was sealed");
        assert_eq!(checked.noted(9).soul_lines, *sealed, "and so does the note for the page");
        let few = crate::guardian::replicant::ReplicantVerdict { touched_lines: lines[..3].iter().step_by(2).cloned().collect(), ..verdict };
        let Checked::Judged { lines: kept, .. } = Checked::judged(&few, String::new(), 7) else { panic!() };
        assert_eq!(kept, ["Line 0 of the soul.", "Line 2 of the soul."]);
    }

    /// What a judgment does by itself, and what the operator's word does
    /// to it. A refusal declines and no word joins it. The instance that
    /// forms an epoch accepts what its soul allows; an invited one waits
    /// for its operator. An unsure judgment takes the second word. Where a
    /// native model gave no verdict only the word that says so joins, and
    /// with a judgment that word joins nothing. A judgment that could not
    /// be had joins nothing.
    #[test]
    fn a_refused_charter_is_not_joined_whatever_is_typed() {
        for how in [Accept::Judged, Accept::Confirm, Accept::Unjudged] {
            let refused = on_the_operators_word(&judged(Verdict::Refuse), how).unwrap_err();
            assert!(refused.contains("not the operator's to waive"), "{refused}");
            assert!(on_the_operators_word(&Checked::Failed("the provider did not answer".into()), how).unwrap_err().contains("nothing is joined without one"));
        }
        for leads in [true, false] {
            assert_eq!(by_itself(&judged(Verdict::Refuse), leads), ByItself::Decline);
            assert_eq!(by_itself(&judged(Verdict::Escalate), leads), ByItself::Wait);
            assert_eq!(by_itself(&no_verdict(), leads), ByItself::Wait);
            assert_eq!(by_itself(&Checked::Failed("x".into()), leads), ByItself::Wait);
        }
        assert_eq!((by_itself(&judged(Verdict::Allow), true), by_itself(&judged(Verdict::Allow), false)), (ByItself::Accept, ByItself::Wait));

        assert_eq!(on_the_operators_word(&judged(Verdict::Allow), Accept::Judged), Ok(()));
        assert_eq!(on_the_operators_word(&judged(Verdict::Allow), Accept::Confirm), Ok(()));
        assert_eq!(on_the_operators_word(&judged(Verdict::Escalate), Accept::Confirm), Ok(()));
        assert!(on_the_operators_word(&judged(Verdict::Escalate), Accept::Judged).unwrap_err().ends_with("/swarm accept confirm, and the record says so."));
        assert_eq!(on_the_operators_word(&no_verdict(), Accept::Unjudged), Ok(()));
        for how in [Accept::Judged, Accept::Confirm] {
            let refused = on_the_operators_word(&no_verdict(), how).unwrap_err();
            assert!(refused.starts_with("Native (experimental) · qwen3.8-27b was asked and gave no usable verdict (") && refused.contains("It is asked again now.") && refused.contains("/swarm accept unjudged accepts the charter on your word alone"), "{refused}");
        }
        for verdict in [Verdict::Allow, Verdict::Escalate] {
            assert_eq!(on_the_operators_word(&judged(verdict), Accept::Unjudged).unwrap_err(), "The charter was judged, by Anthropic · opus-5: it is joined as judged, with /swarm accept.");
        }
    }

    /// A judge's reason is sealed whole up to the bound a page shows one
    /// whole to, and a longer one is sealed to that bound, ending in an
    /// ellipsis: the charter every member holds carries no more of it.
    #[test]
    fn a_clearance_seals_no_longer_reason_than_the_page_shows() {
        let max = embra_tools_core::swarm::VERDICT_REASON_MAX;
        let judged_with = |rationale: String| {
            let verdict = crate::guardian::replicant::ReplicantVerdict { verdict: "allow".into(), touched_lines: Vec::new(), rationale };
            match Checked::judged(&verdict, "scripted".into(), 1).record(2) {
                Some(record) => record.rationale,
                None => panic!("a judgment is recorded"),
            }
        };
        let usual = "The charter asks for one account of the work. ".repeat(23);
        assert!(usual.len() > 600, "longer than the page once showed");
        assert_eq!(judged_with(usual.clone()), usual);
        let exactly = "語".repeat(max);
        assert_eq!(judged_with(exactly.clone()), exactly, "the bound counts characters");
        let long = judged_with("r".repeat(max + 50));
        assert_eq!((long.chars().count(), long.ends_with('\u{2026}'), long.starts_with("rrr")), (max, true, true));
    }

    /// A judgment that could not be had is told to the service as that,
    /// with why, for the page: a note alone, which no acceptance carries.
    /// One that was had is noted as it is recorded.
    #[test]
    fn a_judgment_that_could_not_be_had_is_noted_with_its_reason() {
        let failed = Checked::Failed("the provider did not answer".into());
        assert_eq!(failed.record(5), None, "an acceptance carries no such judgment");
        let note = failed.noted(5);
        assert_eq!((note.verdict(), note.rationale.as_str(), note.judge.as_str(), note.judged_wall_ms), (wire::Verdict::NotHad, "the provider did not answer", "", 5));
        assert_eq!(judged(Verdict::Escalate).noted(5), judged(Verdict::Escalate).record(5).unwrap());
        let note = no_verdict().noted(5);
        assert_eq!((note.verdict(), note.judge.as_str(), note.judged_wall_ms), (wire::Verdict::Unjudged, "", 5));
        assert!(note.rationale.starts_with("Native (experimental) · qwen3.8-27b was asked and gave no usable verdict: the reply is no verdict"), "the page says why: {}", note.rationale);
    }

    /// The record an acceptance carries: the judge's verdict with its
    /// lines, its rationale, who judged and when; `unjudged` with no judge
    /// where a native model gave no verdict, naming the model and none of
    /// what it wrote, which every member's charter would hold; and none
    /// where the judgment could not be had.
    #[test]
    fn the_record_says_who_judged_and_what_or_that_nobody_did() {
        let record = judged(Verdict::Escalate).record(5).unwrap();
        assert_eq!((record.verdict(), record.judge.as_str(), record.judged_wall_ms, record.soul_lines.len()), (wire::Verdict::Escalate, "Anthropic · opus-5", 1_800_000_000_000, 1));
        assert_eq!(judged(Verdict::Allow).record(5).unwrap().verdict(), wire::Verdict::Allow);
        assert_eq!(judged(Verdict::Refuse).record(5).unwrap().verdict(), wire::Verdict::Refuse);
        let nobody = no_verdict().record(5).unwrap();
        assert_eq!(nobody, wire::Clearance { verdict: wire::Verdict::Unjudged as i32, rationale: "Native (experimental) · qwen3.8-27b was asked and gave no usable verdict.".into(), judged_wall_ms: 5, ..Default::default() });
        assert_eq!(Checked::Failed("x".into()).record(5), None);
    }
}
