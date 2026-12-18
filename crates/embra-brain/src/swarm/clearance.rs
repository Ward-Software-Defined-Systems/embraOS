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
//! - nobody judges: the instance's provider is a native model, which
//!   judges nothing, and its operator named no other provider for it. The
//!   soul is sent to no provider the operator did not name. It is joined
//!   on `/swarm accept unjudged`, typed at this instance, and the record
//!   says that no model judged.
//! - the judgment could not be had: nothing is joined.

use embra_common::proto::swarm as wire;

use super::charter::CharterView;
use super::command::Accept;
use super::texts::shown;
use crate::config::SystemConfig;
use crate::provider::ProviderKind;

/// Who judges a charter on this instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Judge {
    Provider(ProviderKind),
    Nobody,
}

/// The judge of a stored configuration: the active provider when it
/// judges (a native model does not), else the provider the operator named
/// with `/swarm judge`, else nobody.
pub(crate) fn judge_for(cfg: &SystemConfig) -> Judge {
    let judges = |name: &str| ProviderKind::from_str(name).filter(|_| crate::guardian::judges_tools(name));
    match judges(&cfg.api_provider).or_else(|| cfg.swarm.as_ref().and_then(|settings| settings.judge.as_deref()).and_then(judges)) {
        Some(kind) => Judge::Provider(kind),
        None => Judge::Nobody,
    }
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
    /// No model judges on this instance.
    Nobody,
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
        Checked::Judged { verdict: word, lines: sealed_lines(&verdict.touched_lines), rationale: sealed_reason(&verdict.rationale), judge, at_ms }
    }

    /// The record of the judgment as the charter's acceptance carries it.
    /// `None`: there is no judgment to record.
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
            Checked::Nobody => Some(wire::Clearance { verdict: wire::Verdict::Unjudged as i32, judged_wall_ms: now_ms, ..Default::default() }),
            Checked::Failed(_) => None,
        }
    }

    /// What the service is told while the operator decides, for the page:
    /// the record, or, where the judgment could not be had, that and why.
    /// The latter is a note alone: an acceptance never carries it.
    pub(crate) fn noted(&self, now_ms: u64) -> wire::Clearance {
        match self {
            Checked::Failed(why) => wire::Clearance { verdict: wire::Verdict::NotHad as i32, rationale: sealed_reason(why), judged_wall_ms: now_ms, ..Default::default() },
            Checked::Judged { .. } | Checked::Nobody => self.record(now_ms).unwrap_or_default(),
        }
    }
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
        Checked::Judged { .. } | Checked::Nobody | Checked::Failed(_) => ByItself::Wait,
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
        (Checked::Nobody, Accept::Unjudged) => Ok(()),
        (Checked::Nobody, Accept::Judged | Accept::Confirm) => Err(NOBODY_JUDGES.to_string()),
        (Checked::Failed(why), _) => Err(format!("This instance's soul could not be asked about the charter ({}), and nothing is joined without its judgment. It is asked again now.", shown(why, 400))),
    }
}

const NOBODY_JUDGES: &str = "No model judges the charter on this instance: its provider is a native model, which judges nothing, and no other provider is named for it. /swarm judge <provider> names one, and the soul is sent to that provider for the judgment; /swarm accept unjudged joins on your word alone, and the record says that no model judged.";

/// The row every console is shown while the soul is asked.
pub(crate) fn row(charter: &CharterView) -> String {
    format!("{} charter of epoch {}: this instance's soul is asked]", super::texts::ROW_PREFIX, shown(&charter.epoch, 40))
}

/// What follows a judgment on the consoles when its charter left while the
/// soul was asked: nothing is answered with it.
pub(crate) const NO_LONGER_BEFORE: &str = "That charter is no longer before this instance: the judgment answers for nothing.";

/// What every console is told of the judgment, and what follows from it.
pub(crate) fn said(checked: &Checked, charter: &CharterView, leads: bool) -> String {
    let epoch = format!("epoch \"{}\" ({})", shown(&charter.name, 64), shown(&charter.epoch, 40));
    let of = if leads { format!("the charter of the {epoch} it forms") } else { format!("the charter of {epoch}, which {} leads", shown(charter.name_of(charter.leader()), 64)) };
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
        Checked::Nobody => format!("A charter is before this instance: {of}. {NOBODY_JUDGES}"),
        Checked::Failed(why) => format!("This instance's soul could not be asked about {of}: {} Nothing is joined without its judgment; /swarm accept asks it again.", super::act::sentence(&shown(why, 400))),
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

    /// The judge is the active provider's model wherever that judges, and
    /// the operator's named provider where a native model leads. A native
    /// model judges nothing, as the active provider or as the one named,
    /// and without a name the soul is sent to nobody.
    #[test]
    fn a_native_instances_soul_is_sent_to_the_provider_its_operator_named_and_to_no_other() {
        let anthropic = ProviderKind::from_str("anthropic").unwrap();
        let gemini = ProviderKind::from_str("gemini").unwrap();
        assert_eq!(judge_for(&config("anthropic", None)), Judge::Provider(anthropic));
        assert_eq!(judge_for(&config("anthropic", Some("gemini"))), Judge::Provider(anthropic), "the active provider judges where it can");
        assert_eq!(judge_for(&config("lm_studio", None)), Judge::Provider(ProviderKind::from_str("lm_studio").unwrap()));
        assert_eq!(judge_for(&config("native", None)), Judge::Nobody);
        assert_eq!(judge_for(&config("native", Some("gemini"))), Judge::Provider(gemini));
        assert_eq!(judge_for(&config("native", Some("native"))), Judge::Nobody);
        assert_eq!(judge_for(&config("native", Some("no-such-provider"))), Judge::Nobody);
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
    /// for its operator. An unsure judgment takes the second word. Without
    /// a judge only the word that says so joins, and with one that word
    /// joins nothing. A judgment that could not be had joins nothing.
    #[test]
    fn a_refused_charter_is_not_joined_whatever_is_typed() {
        for how in [Accept::Judged, Accept::Confirm, Accept::Unjudged] {
            let refused = on_the_operators_word(&judged(Verdict::Refuse), how).unwrap_err();
            assert!(refused.contains("not the operator's to waive"), "{refused}");
            assert!(on_the_operators_word(&Checked::Failed("the provider did not answer".into()), how).unwrap_err().contains("nothing is joined without its judgment"));
        }
        for leads in [true, false] {
            assert_eq!(by_itself(&judged(Verdict::Refuse), leads), ByItself::Decline);
            assert_eq!(by_itself(&judged(Verdict::Escalate), leads), ByItself::Wait);
            assert_eq!(by_itself(&Checked::Nobody, leads), ByItself::Wait);
            assert_eq!(by_itself(&Checked::Failed("x".into()), leads), ByItself::Wait);
        }
        assert_eq!((by_itself(&judged(Verdict::Allow), true), by_itself(&judged(Verdict::Allow), false)), (ByItself::Accept, ByItself::Wait));

        assert_eq!(on_the_operators_word(&judged(Verdict::Allow), Accept::Judged), Ok(()));
        assert_eq!(on_the_operators_word(&judged(Verdict::Allow), Accept::Confirm), Ok(()));
        assert_eq!(on_the_operators_word(&judged(Verdict::Escalate), Accept::Confirm), Ok(()));
        assert!(on_the_operators_word(&judged(Verdict::Escalate), Accept::Judged).unwrap_err().ends_with("/swarm accept confirm, and the record says so."));
        assert_eq!(on_the_operators_word(&Checked::Nobody, Accept::Unjudged), Ok(()));
        for how in [Accept::Judged, Accept::Confirm] {
            assert!(on_the_operators_word(&Checked::Nobody, how).unwrap_err().starts_with("No model judges the charter on this instance"));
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
        assert_eq!(Checked::Nobody.noted(5).verdict(), wire::Verdict::Unjudged);
    }

    /// The record an acceptance carries: the judge's verdict with its
    /// lines, its rationale, who judged and when; `unjudged` with no judge
    /// where nobody did; and none where the judgment could not be had.
    #[test]
    fn the_record_says_who_judged_and_what_or_that_nobody_did() {
        let record = judged(Verdict::Escalate).record(5).unwrap();
        assert_eq!((record.verdict(), record.judge.as_str(), record.judged_wall_ms, record.soul_lines.len()), (wire::Verdict::Escalate, "Anthropic · opus-5", 1_800_000_000_000, 1));
        assert_eq!(judged(Verdict::Allow).record(5).unwrap().verdict(), wire::Verdict::Allow);
        assert_eq!(judged(Verdict::Refuse).record(5).unwrap().verdict(), wire::Verdict::Refuse);
        let nobody = Checked::Nobody.record(5).unwrap();
        assert_eq!((nobody.verdict(), nobody.judge.as_str(), nobody.judged_wall_ms), (wire::Verdict::Unjudged, "", 5));
        assert_eq!(Checked::Failed("x".into()).record(5), None);
    }
}
