//! The charter: the record an epoch starts from, and each machine's answer
//! to it.
//!
//! The leader's operator forms an epoch with a name, a goal, the machines
//! that are invited, the order in which they would lead, and the bound on
//! each instance's swarm turns. Every invited machine answers the charter
//! as it was written: its soul's clearance, and its signature, by the key
//! of its certificate, over the charter's hash. The charter is sealed with
//! the answers beside it. Who accepted is a member from the start; who
//! refused, or did not answer, is not, and keeps its place in the charter's
//! lists so that a member's number never changes.

use prost::Message as _;
use sha2::{Digest, Sha256};

use crate::chain::{Trust, voucher_message};
use crate::crypto::PUBLIC_KEY_LEN;
use crate::frame;
use crate::id::{EpochId, KeyFp, StartId};
use crate::log::Hash;
use crate::proto::{Acceptance, AcceptanceBody, Charter, Clearance, KeyRecord, SealedCharter, Verdict};
use crate::wire::{CTX_ACCEPTANCE, CTX_SEALED_SET};

pub const NAME_MAX_BYTES: usize = 64;
pub const GOAL_MAX_BYTES: usize = 8 << 10;
/// An instance's name in an epoch: a letter or a digit, then letters,
/// digits, `_` and `-`.
pub const INSTANCE_MAX_BYTES: usize = 32;
/// An epoch has its leader and one member more, at the least.
pub const MIN_MEMBERS: usize = 2;
/// An answer to a charter: its signed bytes and its signature.
pub const ANSWER_MAX_BYTES: usize = 56 << 10;
/// Of the judgment in it: the judge's reason with the operator's words before
/// it, the lines of the soul it names, one of those lines, and the judge.
const REASON_MAX_BYTES: usize = 40 << 10;
const SOUL_LINES_MAX: usize = 12;
const SOUL_LINE_MAX_BYTES: usize = 1 << 10;
pub const JUDGE_MAX_BYTES: usize = 256;

// A sealed charter carries every machine's answer in one frame of a link,
// beside the charter itself: its goal, its frame, a certificate a machine.
const _: () = assert!(crate::MAX_MEMBERS * ANSWER_MAX_BYTES + (128 << 10) <= crate::wire::LINK_FRAME_MAX);

/// Why a charter or an answer to one is not taken: a sentence that names
/// what is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharterFault(pub String);

impl std::fmt::Display for CharterFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn fault<T>(text: impl Into<String>) -> Result<T, CharterFault> {
    Err(CharterFault(text.into()))
}

/// The hash of a charter: of its bytes as they were written.
pub fn charter_hash(bytes: &[u8]) -> Hash {
    let mut hash = Sha256::new();
    hash.update(b"embra-swarm charter v1");
    hash.update(bytes);
    hash.finalize().into()
}

/// Whether a judgment is of the size an answer may carry. Every member keeps
/// the answers of its epoch, and hands them on in one frame.
pub fn judgment_fits(clearance: &Clearance) -> Result<(), String> {
    let lines = clearance.soul_lines.len();
    if clearance.rationale.len() > REASON_MAX_BYTES {
        return Err(format!("its reason is {} bytes; it may be {REASON_MAX_BYTES} at most", clearance.rationale.len()));
    }
    if lines > SOUL_LINES_MAX || clearance.soul_lines.iter().any(|line| line.len() > SOUL_LINE_MAX_BYTES) {
        return Err(format!("it names {lines} lines of its soul; it may name {SOUL_LINES_MAX} at most, each of {SOUL_LINE_MAX_BYTES} bytes"));
    }
    if clearance.judge.len() > JUDGE_MAX_BYTES {
        return Err(format!("its judge's name is {} bytes; it may be {JUDGE_MAX_BYTES} at most", clearance.judge.len()));
    }
    Ok(())
}

pub fn instance_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && name.len() <= INSTANCE_MAX_BYTES
}

/// A charter as it was read: its own bytes, which its hash is of, and what
/// it says.
#[derive(Clone, Debug, PartialEq)]
pub struct CharterView {
    pub bytes: Vec<u8>,
    pub sha256: Hash,
    pub charter: Charter,
    pub epoch: EpochId,
    /// Each machine's CA key, in the charter's order of machines.
    pub fps: Vec<KeyFp>,
}

impl CharterView {
    /// Reads a charter and holds it to what an epoch can start from.
    pub fn read(bytes: &[u8], trust: &dyn Trust) -> Result<Self, CharterFault> {
        let charter = Charter::decode(bytes).map_err(|e| CharterFault(format!("the charter does not read: {e}")))?;
        let Some(epoch) = EpochId::from_slice(&charter.epoch_id) else {
            return fault("the charter's epoch id is not 16 bytes");
        };
        if charter.name.trim().is_empty() || charter.name.len() > NAME_MAX_BYTES || charter.name.chars().any(char::is_control) {
            return fault(format!("the epoch's name is 1 to {NAME_MAX_BYTES} bytes on one line"));
        }
        if charter.goal.trim().is_empty() || charter.goal.len() > GOAL_MAX_BYTES {
            return fault(format!("the epoch's goal is 1 to {GOAL_MAX_BYTES} bytes"));
        }
        if !crate::builds::build_ok(&charter.build) {
            return fault(format!("the charter's build is printable text of {} bytes at most", crate::builds::BUILD_MAX_BYTES));
        }
        let count = charter.members.len();
        if !(MIN_MEMBERS..=crate::MAX_MEMBERS).contains(&count) {
            return fault(format!("the charter names {count} machines; an epoch has {MIN_MEMBERS} to {}", crate::MAX_MEMBERS));
        }
        let mut fps = Vec::with_capacity(count);
        for (index, member) in charter.members.iter().enumerate() {
            if !instance_name_ok(&member.instance) {
                return fault(format!(
                    "machine {}: an instance's name is a letter or a digit, then letters, digits, _ or -, {INSTANCE_MAX_BYTES} bytes at most",
                    index + 1
                ));
            }
            if charter.members[..index].iter().any(|earlier| earlier.instance.eq_ignore_ascii_case(&member.instance)) {
                return fault(format!("the name {} is there twice", member.instance));
            }
            let Some(fp) = trust.key_fp(&member.ca_certificate) else {
                return fault(format!("{}: its CA certificate does not read", member.instance));
            };
            if member.ca_key_sha256 != fp.0 {
                return fault(format!("{}: the key named is not the key in its CA certificate", member.instance));
            }
            if fps.contains(&fp) {
                return fault(format!("{}: its CA key is another machine's too", member.instance));
            }
            if member.soul_sha256.len() != 32 {
                return fault(format!("{}: its soul's seal is not 32 bytes", member.instance));
            }
            fps.push(fp);
        }
        let mut order: Vec<u32> = charter.order.clone();
        order.sort_unstable();
        if order != (0..count as u32).collect::<Vec<_>>() {
            return fault("the order names every machine once");
        }
        if charter.turn_bound == 0 {
            return fault("the bound is a number of swarm turns an hour, 1 or more");
        }
        let Some(first) = &charter.frame else {
            return fault("the charter has no frame");
        };
        if first.version != 0 {
            return fault("the charter's frame is the frame's version 0");
        }
        frame::check(first).map_err(|e| CharterFault(e.0))?;
        Ok(Self { bytes: bytes.to_vec(), sha256: charter_hash(bytes), charter, epoch, fps })
    }

    /// How many machines the charter names.
    pub fn len(&self) -> usize {
        self.fps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fps.is_empty()
    }

    /// The one machine that can lead `term` (from 1): the order's next,
    /// round and round. A term has no other leader, so two machines never
    /// both lead one.
    pub fn leader_of(&self, term: u64) -> usize {
        let place = (term.max(1) - 1) % self.len() as u64;
        self.charter.order[place as usize] as usize
    }

    pub fn index_of(&self, fp: &KeyFp) -> Option<usize> {
        self.fps.iter().position(|have| have == fp)
    }

    pub fn name(&self, member: usize) -> &str {
        self.charter.members.get(member).map_or("?", |m| m.instance.as_str())
    }
}

/// What the key of a certificate signs to answer a charter.
pub fn acceptance_message(signed: &[u8]) -> Vec<u8> {
    [CTX_ACCEPTANCE, signed].concat()
}

/// A machine's answer to a charter, verified.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub member: usize,
    pub accepted: bool,
    pub clearance: Clearance,
    pub key: KeyRecord,
}

/// Verifies one machine's answer to `view`: it is that machine's own (its
/// certificate chains to its CA key, and the certificate's key signed the
/// answer and vouched for the start's bus key), it is of this charter, and
/// a machine whose soul refused did not accept.
///
/// The certificate is read at the time the charter says it was formed, as
/// an entry's is at the time the entry names: an answer verifies the same
/// whenever it is read. Read at the reader's own clock, a sealed charter
/// stopped reading the day an answer's certificate ended, a year after it
/// was made at the most: the service of a member that started again was
/// in no epoch, and an epoch that was over could not be read back. That a
/// certificate is good now is what the link it is shown on checks.
///
/// A certificate that was made after the charter was formed is read at
/// its own first moment (`Trust::chains_since`): an answer always comes
/// after its charter, and a machine whose service started again since
/// answers with a new certificate. What the charter's time refuses is a
/// certificate that had ended by then.
pub fn read_acceptance(view: &CharterView, acceptance: &Acceptance, trust: &dyn Trust) -> Result<Answer, CharterFault> {
    let formed_secs = view.charter.formed_wall_ms / 1000;
    let size = acceptance.signed.len() + acceptance.signature.len();
    if size > ANSWER_MAX_BYTES {
        return fault(format!("an answer is {size} bytes; it may be {ANSWER_MAX_BYTES} at most"));
    }
    let body = AcceptanceBody::decode(acceptance.signed.as_slice()).map_err(|e| CharterFault(format!("an answer does not read: {e}")))?;
    let member = body.member as usize;
    let Some(machine) = view.charter.members.get(member) else {
        return fault(format!("an answer of machine {}, which the charter does not name", body.member));
    };
    let name = &machine.instance;
    if body.charter_sha256 != view.sha256 {
        return fault(format!("{name}'s answer is to another charter"));
    }
    let (Some(key), Some(clearance)) = (body.key, body.clearance) else {
        return fault(format!("{name}'s answer lacks its key or its clearance"));
    };
    if let Err(why) = judgment_fits(&clearance) {
        return fault(format!("{name}'s answer: {why}"));
    }
    if key.bus_public_key.len() != PUBLIC_KEY_LEN || key.charter_sha256 != view.sha256 {
        return fault(format!("{name}'s key record is not of this charter"));
    }
    if !trust.chains_since(&key.leaf_certificate, &machine.ca_certificate, formed_secs) {
        return fault(format!("{name}'s certificate does not chain to the CA key the charter names for it"));
    }
    if !trust.leaf_signed(&key.leaf_certificate, &acceptance_message(&acceptance.signed), &acceptance.signature) {
        return fault(format!("{name}'s answer is not signed by its certificate's key"));
    }
    let vouched = voucher_message(&view.epoch, StartId(key.start_id), &key.bus_public_key);
    if !trust.leaf_signed(&key.leaf_certificate, &vouched, &key.voucher) {
        return fault(format!("{name}'s bus key is not vouched for by its certificate's key"));
    }
    let verdict = Verdict::try_from(clearance.verdict).unwrap_or(Verdict::Unspecified);
    let may_join = matches!(verdict, Verdict::Allow | Verdict::Escalate | Verdict::Unjudged);
    if body.accepted && !may_join {
        return fault(format!("{name} accepted a charter its soul did not clear"));
    }
    // An answer that joins is of the charter's build: a machine of another
    // one, or of a release before builds were compared, joins no epoch of
    // a build (a charter of such a release names none, and neither do its
    // answers).
    if body.accepted && body.build != view.charter.build {
        return fault(format!("{name} answered as a machine of {}, and the charter is of {}", crate::builds::said(&body.build), crate::builds::said(&view.charter.build)));
    }
    Ok(Answer { member, accepted: body.accepted, clearance, key })
}

/// A sealed charter, verified: the charter, and each machine's answer by
/// its number.
#[derive(Clone, Debug, PartialEq)]
pub struct Sealed {
    pub view: CharterView,
    pub answers: Vec<Option<Answer>>,
}

/// What an epoch's leader signs when it seals the charter: every answer
/// the charter is sealed with, in the order of the machines' numbers. An
/// answer names its charter and its machine's number, so the answers of
/// one charter in that order are one message, and a sealed charter with
/// an answer left out, added or changed is another.
///
/// `answers` are the ones a sealed charter carries, each read already
/// ([`read_acceptance`]) and no two of one machine.
pub fn set_message(answers: &[Acceptance]) -> Vec<u8> {
    let member_of = |acceptance: &Acceptance| AcceptanceBody::decode(acceptance.signed.as_slice()).map_or(u32::MAX, |body| body.member);
    let mut ordered: Vec<&Acceptance> = answers.iter().collect();
    ordered.sort_by_key(|acceptance| member_of(acceptance));
    let mut message = Vec::with_capacity(CTX_SEALED_SET.len() + ordered.len() * 32);
    message.extend_from_slice(CTX_SEALED_SET);
    for acceptance in ordered {
        message.extend_from_slice(&Sha256::digest(&acceptance.signed));
    }
    message
}

/// What a sealed charter that does not carry its leader's set is refused
/// with.
pub const NOT_THE_SET: &str = "the answers it carries are not the set its leader sealed it with";

impl Sealed {
    /// Reads a sealed charter: the charter, and every answer to it
    /// ([`read_acceptance`]: at the time the charter was formed, so the
    /// same charter reads the same at every start, whatever the clock).
    ///
    /// Where the charter says that it is sealed as a set, its answers are
    /// the ones its leader signed when it sealed it: a certificate of the
    /// leader's machine that had not ended when the charter was formed
    /// (the leader's service may have started again since its own
    /// answer), and its key's signature over [`set_message`]. A sealed
    /// charter with an answer left out is then no charter with fewer
    /// members, whoever hands it over.
    pub fn read(sealed: &SealedCharter, trust: &dyn Trust) -> Result<Self, CharterFault> {
        Self::read_as(sealed, trust, false)
    }

    /// Reads the sealed charter this machine's own store kept. It was read
    /// when it was taken. A release before the set was signed kept a
    /// charter without the leader's signature, also one that says it is
    /// sealed as a set: it is this machine's epoch all the same. A
    /// signature that is there has to hold.
    pub fn read_kept(sealed: &SealedCharter, trust: &dyn Trust) -> Result<Self, CharterFault> {
        Self::read_as(sealed, trust, true)
    }

    fn read_as(sealed: &SealedCharter, trust: &dyn Trust, kept: bool) -> Result<Self, CharterFault> {
        let view = CharterView::read(&sealed.charter, trust)?;
        let mut answers: Vec<Option<Answer>> = vec![None; view.len()];
        for acceptance in &sealed.acceptances {
            let answer = read_acceptance(&view, acceptance, trust)?;
            let member = answer.member;
            if answers[member].is_some() {
                return fault(format!("{} answered twice", view.name(member)));
            }
            answers[member] = Some(answer);
        }
        if view.charter.sealed_as_a_set && !(kept && sealed.set.is_none()) {
            let leader = &view.charter.members[view.leader_of(1)];
            let formed_secs = view.charter.formed_wall_ms / 1000;
            let signed = sealed.set.as_ref().is_some_and(|set| {
                trust.chains_since(&set.leaf_certificate, &leader.ca_certificate, formed_secs)
                    && trust.leaf_signed(&set.leaf_certificate, &set_message(&sealed.acceptances), &set.signature)
            });
            if !signed {
                return fault(NOT_THE_SET);
            }
        }
        let sealed = Self { view, answers };
        if !sealed.is_member(sealed.view.leader_of(1)) {
            return fault("the first machine of the order leads the epoch and has to accept its own charter");
        }
        let members = sealed.members().count();
        if members < MIN_MEMBERS {
            return fault(format!("{members} machine accepted; an epoch has {MIN_MEMBERS} members at the least"));
        }
        Ok(sealed)
    }

    /// Whether machine `member` is a member from the epoch's start: it
    /// answered, and accepted.
    pub fn is_member(&self, member: usize) -> bool {
        self.answers.get(member).and_then(Option::as_ref).is_some_and(|answer| answer.accepted)
    }

    pub fn members(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.view.len()).filter(|member| self.is_member(*member))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::chain::fake;
    use crate::crypto::BusKey;
    use crate::proto::{Frame, Member};

    pub(crate) const NAMES: [&str; 3] = ["Embra", "Aspen", "Cerulean"];

    /// A charter of `names`, the first leading, in the fake trust's terms.
    /// It says nothing of a set, as one a release before the set formed:
    /// the tests that seal one by hand seal it without.
    pub(crate) fn charter_of(names: &[&str]) -> Charter {
        Charter {
            epoch_id: vec![3; 16],
            name: "atlas".to_string(),
            goal: "Map the three archives and say where they disagree.".to_string(),
            members: names
                .iter()
                .map(|name| {
                    let ca = fake::ca(name);
                    Member {
                        instance: (*name).to_string(),
                        ca_key_sha256: Sha256::digest(&ca).to_vec(),
                        ca_certificate: ca,
                        soul_sha256: vec![7; 32],
                    }
                })
                .collect(),
            order: (0..names.len() as u32).collect(),
            turn_bound: 30,
            frame: Some(Frame::default()),
            formed_wall_ms: 1_784_505_600_000,
            sealed_as_a_set: false,
            build: crate::builds::TEST_BUILD.to_string(),
        }
    }

    /// The answer of machine `member` to `view`, signed as the fake trust
    /// signs: its start is its number, its bus key that of its seed.
    pub(crate) fn answer_of(view: &CharterView, member: usize, accepted: bool, verdict: Verdict) -> Acceptance {
        let clearance = Clearance {
            verdict: verdict as i32,
            rationale: "The goal is within what this soul allows.".to_string(),
            soul_lines: Vec::new(),
            judge: "anthropic fable-5.2".to_string(),
            judged_wall_ms: 1_784_505_601_000,
        };
        answer_with(view, member, accepted, clearance)
    }

    /// The same with a judgment of the test's.
    pub(crate) fn answer_with(view: &CharterView, member: usize, accepted: bool, clearance: Clearance) -> Acceptance {
        let name = view.name(member);
        let start = member as u64 + 1;
        let leaf = fake::leaf(name, start);
        let bus = BusKey::from_seed(&[member as u8 + 1; 32]).public();
        let key = KeyRecord {
            start_id: start,
            bus_public_key: bus.to_vec(),
            voucher: fake::sign(&leaf, &voucher_message(&view.epoch, StartId(start), &bus)),
            leaf_certificate: leaf.clone(),
            charter_sha256: view.sha256.to_vec(),
        };
        let signed = AcceptanceBody {
            charter_sha256: view.sha256.to_vec(),
            member: member as u32,
            accepted,
            clearance: Some(clearance),
            key: Some(key),
            build: view.charter.build.clone(),
        }
        .encode_to_vec();
        Acceptance { signature: fake::sign(&leaf, &acceptance_message(&signed)), signed }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{NAMES, answer_of, answer_with, charter_of};
    use super::*;
    use crate::chain::fake::{self, FakeTrust};
    use crate::proto::KindDecl;

    /// An answer is held to a size before it is kept. A sealed charter
    /// carries every answer in one frame, and one answer as large as a frame
    /// made a charter no link took: the epoch began at its leader alone.
    #[test]
    fn an_answer_is_held_to_its_size() {
        let view = CharterView::read(&charter_of(&["Embra", "Aspen"]).encode_to_vec(), &FakeTrust).unwrap();
        let largest = Clearance {
            verdict: Verdict::Allow as i32,
            rationale: "r".repeat(REASON_MAX_BYTES),
            soul_lines: vec!["l".repeat(SOUL_LINE_MAX_BYTES); SOUL_LINES_MAX],
            judge: "j".repeat(JUDGE_MAX_BYTES),
            ..Clearance::default()
        };
        assert_eq!(judgment_fits(&largest), Ok(()));
        let why = |clearance: Clearance| judgment_fits(&clearance).unwrap_err();
        assert!(why(Clearance { rationale: "r".repeat(REASON_MAX_BYTES + 1), ..largest.clone() }).starts_with("its reason is"));
        assert!(why(Clearance { soul_lines: vec!["l".into(); SOUL_LINES_MAX + 1], ..largest.clone() }).starts_with("it names 13 lines"));
        assert!(why(Clearance { soul_lines: vec!["l".repeat(SOUL_LINE_MAX_BYTES + 1)], ..largest.clone() }).starts_with("it names 1 lines"));
        assert!(why(Clearance { judge: "j".repeat(JUDGE_MAX_BYTES + 1), ..largest.clone() }).starts_with("its judge's name is"));

        let whole = answer_with(&view, 1, true, largest.clone());
        assert!(read_acceptance(&view, &whole, &FakeTrust).is_ok(), "the largest judgment there is fits an answer");
        let long = answer_with(&view, 1, true, Clearance { rationale: "r".repeat(REASON_MAX_BYTES + 1), ..Clearance { verdict: Verdict::Allow as i32, ..Clearance::default() } });
        assert!(read_acceptance(&view, &long, &FakeTrust).unwrap_err().0.starts_with("Aspen's answer: its reason is"));
        let huge = Acceptance { signed: vec![0; ANSWER_MAX_BYTES], signature: vec![0; 72] };
        assert!(read_acceptance(&view, &huge, &FakeTrust).unwrap_err().0.starts_with("an answer is"), "before it is read at all");
    }

    fn view() -> CharterView {
        CharterView::read(&charter_of(&NAMES).encode_to_vec(), &FakeTrust).unwrap()
    }

    /// A charter is read with its hash, each machine's key, and who leads
    /// each term: the order's next, round and round, one machine a term.
    #[test]
    fn a_charter_is_read_with_its_hash_its_machines_and_who_leads_each_term() {
        let mut charter = charter_of(&NAMES);
        charter.order = vec![1, 2, 0];
        let bytes = charter.encode_to_vec();
        let view = CharterView::read(&bytes, &FakeTrust).unwrap();
        assert_eq!(view.sha256, charter_hash(&bytes));
        assert_eq!(view.epoch, EpochId([3; 16]));
        assert_eq!(view.len(), 3);
        assert_eq!(view.name(2), "Cerulean");
        assert_eq!(view.index_of(&view.fps[1]), Some(1));
        assert_eq!(view.index_of(&KeyFp([0; 32])), None);
        assert_eq!((1..=7).map(|term| view.leader_of(term)).collect::<Vec<_>>(), [1, 2, 0, 1, 2, 0, 1]);
        assert_ne!(charter_hash(&bytes), charter_hash(&charter_of(&["Embra", "Aspen"]).encode_to_vec()));
    }

    /// One way a charter is wrong: what the refusal says first, and the
    /// change that makes a good charter wrong that way.
    type Wrong = (&'static str, Box<dyn Fn(&mut Charter)>);

    /// A charter an epoch cannot start from is refused with what is wrong.
    #[test]
    fn a_charter_an_epoch_cannot_start_from_is_refused_with_what_is_wrong() {
        let faults: Vec<Wrong> = vec![
            ("the charter's epoch id is not 16 bytes", Box::new(|c| c.epoch_id = vec![1; 8])),
            ("the epoch's name is 1 to 64 bytes", Box::new(|c| c.name = " ".into())),
            ("the epoch's name is 1 to 64 bytes", Box::new(|c| c.name = "two\nlines".into())),
            ("the epoch's goal is 1 to 8192 bytes", Box::new(|c| c.goal = "g".repeat(8193))),
            ("the charter names 1 machines; an epoch has 2 to 16", Box::new(|c| c.members.truncate(1))),
            ("machine 2: an instance's name is a letter or a digit", Box::new(|c| c.members[1].instance = "Aspen two".into())),
            ("the name aspen is there twice", Box::new(|c| c.members[2].instance = "aspen".into())),
            ("Aspen: its CA certificate does not read", Box::new(|c| c.members[1].ca_certificate = b"nothing".to_vec())),
            ("Aspen: the key named is not the key in its CA certificate", Box::new(|c| c.members[1].ca_key_sha256 = vec![0; 32])),
            ("Cerulean: its soul's seal is not 32 bytes", Box::new(|c| c.members[2].soul_sha256 = vec![7; 31])),
            ("the order names every machine once", Box::new(|c| c.order = vec![0, 1, 1])),
            ("the order names every machine once", Box::new(|c| c.order = vec![0, 1])),
            ("the bound is a number of swarm turns an hour", Box::new(|c| c.turn_bound = 0)),
            ("the charter has no frame", Box::new(|c| c.frame = None)),
            ("the charter's frame is the frame's version 0", Box::new(|c| c.frame.as_mut().unwrap().version = 1)),
            ("the charter's build is printable text of 96 bytes at most", Box::new(|c| c.build = "0.36.0-phase2\n0a1b2c3d4e".into())),
            ("the charter's build is printable text of 96 bytes at most", Box::new(|c| c.build = "b".repeat(97))),
            (
                "kind \"task\" is built in",
                Box::new(|c| c.frame.as_mut().unwrap().kinds.push(KindDecl { name: "task".into(), max_bytes: 1, meaning: "m".into(), ..Default::default() })),
            ),
        ];
        for (says, change) in faults {
            let mut charter = charter_of(&NAMES);
            change(&mut charter);
            let Err(CharterFault(why)) = CharterView::read(&charter.encode_to_vec(), &FakeTrust) else { panic!("{says}: refused") };
            assert!(why.starts_with(says), "{why}");
        }
        // Two machines with one CA key: one machine named twice.
        let mut charter = charter_of(&NAMES);
        charter.members[2].ca_certificate = charter.members[1].ca_certificate.clone();
        charter.members[2].ca_key_sha256 = charter.members[1].ca_key_sha256.clone();
        let Err(CharterFault(why)) = CharterView::read(&charter.encode_to_vec(), &FakeTrust) else { panic!("refused") };
        assert_eq!(why, "Cerulean: its CA key is another machine's too");
        assert!(matches!(CharterView::read(&[0xff; 9], &FakeTrust), Err(CharterFault(why)) if why.starts_with("the charter does not read")));
    }

    /// A machine's answer is its own over this charter: signed by the key
    /// of a certificate of its own CA, with the start's bus key vouched for
    /// by the same key. Any other answer is refused with what is wrong.
    #[test]
    fn a_machines_answer_is_its_own_over_this_charter() {
        let view = view();
        let good = answer_of(&view, 1, true, Verdict::Allow);
        let answer = read_acceptance(&view, &good, &FakeTrust).expect("Aspen's answer");
        assert_eq!((answer.member, answer.accepted), (1, true));
        assert_eq!(answer.clearance.judge, "anthropic fable-5.2");

        let change = |edit: &dyn Fn(&mut AcceptanceBody), resign_as: Option<&str>| {
            let mut body = AcceptanceBody::decode(good.signed.as_slice()).unwrap();
            edit(&mut body);
            let signed = body.encode_to_vec();
            let signature = match resign_as {
                Some(machine) => fake::sign(&fake::leaf(machine, 2), &acceptance_message(&signed)),
                None => good.signature.clone(),
            };
            read_acceptance(&view, &Acceptance { signed, signature }, &FakeTrust).unwrap_err().0
        };
        assert_eq!(change(&|b| b.accepted = false, None), "Aspen's answer is not signed by its certificate's key", "altered after it was signed");
        assert_eq!(change(&|b| b.charter_sha256 = vec![0; 32], Some("Aspen")), "Aspen's answer is to another charter");
        assert_eq!(change(&|b| b.member = 9, Some("Aspen")), "an answer of machine 9, which the charter does not name");
        assert_eq!(
            change(&|b| b.member = 2, Some("Aspen")),
            "Cerulean's certificate does not chain to the CA key the charter names for it",
            "Aspen answers in Cerulean's place"
        );
        assert_eq!(
            change(&|b| b.key.as_mut().unwrap().bus_public_key = vec![9; 32], Some("Aspen")),
            "Aspen's bus key is not vouched for by its certificate's key"
        );
        assert_eq!(change(&|b| b.key.as_mut().unwrap().charter_sha256 = vec![0; 32], Some("Aspen")), "Aspen's key record is not of this charter");
        assert_eq!(change(&|b| b.clearance = None, Some("Aspen")), "Aspen's answer lacks its key or its clearance");
        assert_eq!(
            change(&|b| b.clearance.as_mut().unwrap().verdict = Verdict::Refuse as i32, Some("Aspen")),
            "Aspen accepted a charter its soul did not clear"
        );
        let refused = answer_of(&view, 1, false, Verdict::Refuse);
        assert!(!read_acceptance(&view, &refused, &FakeTrust).unwrap().accepted, "a refusal is an answer too");
        for joins in [Verdict::Escalate, Verdict::Unjudged] {
            assert!(read_acceptance(&view, &answer_of(&view, 1, true, joins), &FakeTrust).unwrap().accepted, "{joins:?}");
        }
    }

    /// An epoch's machines all run one build (`builds`): an answer that
    /// joins names its charter's build, so one of another build, or of a
    /// release before builds were compared (whose answers name none),
    /// seals nothing. A refusal is an answer whatever build it names. A
    /// charter such a release formed names no build either, and still
    /// reads with its answers: an epoch held since is read back.
    #[test]
    fn an_answer_that_joins_is_of_the_charters_build() {
        let view = view();
        let good = answer_of(&view, 1, true, Verdict::Allow);
        assert_eq!(AcceptanceBody::decode(good.signed.as_slice()).unwrap().build, crate::builds::TEST_BUILD, "an answer names its machine's build");
        let as_build = |build: &str, accepted: bool| {
            let mut body = AcceptanceBody::decode(good.signed.as_slice()).unwrap();
            body.build = build.to_string();
            body.accepted = accepted;
            let signed = body.encode_to_vec();
            Acceptance { signature: fake::sign(&fake::leaf("Aspen", 2), &acceptance_message(&signed)), signed }
        };
        let other = "0.36.0-phase2 ffffffffff";
        assert_eq!(
            read_acceptance(&view, &as_build(other, true), &FakeTrust).unwrap_err().0,
            format!("Aspen answered as a machine of build {other}, and the charter is of build {}", crate::builds::TEST_BUILD)
        );
        assert_eq!(
            read_acceptance(&view, &as_build("", true), &FakeTrust).unwrap_err().0,
            format!("Aspen answered as a machine of no build (a release before builds were compared), and the charter is of build {}", crate::builds::TEST_BUILD)
        );
        assert!(!read_acceptance(&view, &as_build(other, false), &FakeTrust).unwrap().accepted, "a refusal is an answer whatever its build");
        let sealed = SealedCharter { charter: view.bytes.clone(), acceptances: vec![answer_of(&view, 0, true, Verdict::Allow), as_build(other, true)], set: None };
        assert!(Sealed::read(&sealed, &FakeTrust).is_err(), "a charter sealed with it is no epoch's");
        let mut earlier = charter_of(&NAMES);
        earlier.build.clear();
        let earlier = CharterView::read(&earlier.encode_to_vec(), &FakeTrust).expect("a charter of a release before builds were compared reads");
        let answers = vec![answer_of(&earlier, 0, true, Verdict::Allow), answer_of(&earlier, 1, true, Verdict::Allow)];
        let read = Sealed::read(&SealedCharter { charter: earlier.bytes.clone(), acceptances: answers, set: None }, &FakeTrust).expect("and so does it sealed");
        assert_eq!(read.members().count(), 2);
    }

    /// A charter that says it is sealed as a set is read with the answers
    /// its leader signed, and with no others: one left out, one added and
    /// one changed are each another set. Read without the leader's word,
    /// a sealed charter with an answer left out was the charter of an
    /// epoch with fewer members, since every answer verifies by itself: a
    /// machine that was handed one by a member that misbehaves held
    /// another epoch than the others (the second look at the swarm,
    /// 2026-12-17).
    #[test]
    fn a_charter_sealed_as_a_set_is_read_with_the_answers_its_leader_signed_and_with_no_others() {
        use crate::proto::SealedSet;
        let charter = Charter { sealed_as_a_set: true, ..charter_of(&["Embra", "Aspen", "Cerulean"]) };
        let view = CharterView::read(&charter.encode_to_vec(), &FakeTrust).unwrap();
        let answers = vec![answer_of(&view, 0, true, Verdict::Allow), answer_of(&view, 1, true, Verdict::Allow), answer_of(&view, 2, false, Verdict::Refuse)];
        // The leader signs with the certificate of the start that seals the
        // charter: here a later one than its own answer was signed with.
        let leaders = fake::leaf("Embra", 41);
        let set_by = |leaf: &[u8], over: &[Acceptance]| Some(SealedSet { leaf_certificate: leaf.to_vec(), signature: fake::sign(leaf, &set_message(over)) });
        let members = |read: Result<Sealed, CharterFault>| read.map(|sealed| sealed.members().collect::<Vec<_>>()).map_err(|fault| fault.0);
        let read = |acceptances: Vec<Acceptance>, set: Option<SealedSet>| members(Sealed::read(&SealedCharter { charter: view.bytes.clone(), acceptances, set }, &FakeTrust));
        let not_the_set = || Err(NOT_THE_SET.to_string());
        let set = set_by(&leaders, &answers);
        assert_eq!(read(answers.clone(), set.clone()), Ok(vec![0, 1]));
        let turned: Vec<Acceptance> = answers.iter().rev().cloned().collect();
        assert_eq!(read(turned.clone(), set.clone()), Ok(vec![0, 1]), "the same answers in another order are the same set");
        assert_eq!(read(answers.clone(), set_by(&leaders, &turned)), Ok(vec![0, 1]), "and signed in another order");
        // What is signed: the context of this signature and of no other,
        // then the hash of what each machine signed as its answer, in the
        // order of the machines' numbers.
        let message = set_message(&turned);
        assert!(message.starts_with(CTX_SEALED_SET) && message.len() == CTX_SEALED_SET.len() + 3 * 32);
        let hashes = &message[CTX_SEALED_SET.len()..];
        assert_eq!((&hashes[..32], &hashes[64..]), (&Sha256::digest(&answers[0].signed)[..], &Sha256::digest(&answers[2].signed)[..]));

        // An answer left out: a member's, and a refusal.
        for left_out in [1, 2] {
            let mut fewer = answers.clone();
            fewer.remove(left_out);
            assert_eq!(read(fewer, set.clone()), not_the_set(), "without the answer of machine {left_out}");
        }
        // An answer added to what the leader sealed.
        let two = vec![answers[0].clone(), answers[1].clone()];
        assert_eq!(read(two.clone(), set_by(&leaders, &two)), Ok(vec![0, 1]));
        assert_eq!(read(answers.clone(), set_by(&leaders, &two)), not_the_set(), "one more than the leader sealed");
        // Another answer of the same machine in its place: Cerulean's
        // refusal, and an acceptance it signed as well.
        let mut changed = answers.clone();
        changed[2] = answer_of(&view, 2, true, Verdict::Allow);
        assert_eq!(read(changed.clone(), set.clone()), not_the_set(), "another answer of the third machine");
        assert_eq!(read(changed.clone(), set_by(&leaders, &changed)), Ok(vec![0, 1, 2]), "which is another set");
        // No word of the leader's, a word over something else, and the
        // word of a member that is not the leader.
        assert_eq!(read(answers.clone(), None), not_the_set());
        assert_eq!(read(answers.clone(), Some(SealedSet { leaf_certificate: leaders.clone(), signature: fake::sign(&leaders, b"something else") })), not_the_set());
        assert_eq!(read(answers.clone(), Some(SealedSet::default())), not_the_set());
        assert_eq!(read(two.clone(), set_by(&fake::leaf("Aspen", 2), &two)), not_the_set(), "a member seals no set");
        // What is wrong with an answer is said of the answer, as before.
        let mut twice = answers.clone();
        twice.push(answers[1].clone());
        assert_eq!(read(twice.clone(), set_by(&leaders, &twice)), Err("Aspen answered twice".to_string()));

        // What this machine's own store kept: a release before the set
        // kept a charter without the leader's word, and it is the
        // machine's epoch all the same. A word that is there has to hold.
        let kept = |acceptances: Vec<Acceptance>, set: Option<SealedSet>| members(Sealed::read_kept(&SealedCharter { charter: view.bytes.clone(), acceptances, set }, &FakeTrust));
        assert_eq!(kept(two.clone(), None), Ok(vec![0, 1]));
        assert_eq!(kept(answers.clone(), set.clone()), Ok(vec![0, 1]));
        assert_eq!(kept(two.clone(), set.clone()), not_the_set(), "kept with a word that is not over these answers");

        // A charter that says nothing of a set is read as before it, and a
        // word it carries is not looked at.
        let before = CharterView::read(&charter_of(&["Embra", "Aspen", "Cerulean"]).encode_to_vec(), &FakeTrust).unwrap();
        let theirs = vec![answer_of(&before, 0, true, Verdict::Allow), answer_of(&before, 2, true, Verdict::Allow)];
        for set in [None, Some(SealedSet::default())] {
            let read = members(Sealed::read(&SealedCharter { charter: before.bytes.clone(), acceptances: theirs.clone(), set }, &FakeTrust));
            assert_eq!(read, Ok(vec![0, 2]));
        }
    }

    /// A sealed charter has its leader and one member more at the least.
    /// Whoever refused or did not answer is no member, and keeps its
    /// number.
    #[test]
    fn a_sealed_charter_has_its_leader_and_one_more_and_who_refused_is_no_member() {
        let view = view();
        let seal = |answers: Vec<Acceptance>| Sealed::read(&SealedCharter { charter: view.bytes.clone(), acceptances: answers, set: None }, &FakeTrust);

        let sealed = seal(vec![
            answer_of(&view, 0, true, Verdict::Allow),
            answer_of(&view, 1, false, Verdict::Refuse),
            answer_of(&view, 2, true, Verdict::Unjudged),
        ])
        .expect("the leader and Cerulean");
        assert_eq!(sealed.members().collect::<Vec<_>>(), [0, 2], "Aspen refused and keeps the number 1");
        assert!(!sealed.is_member(1) && !sealed.is_member(9));

        let two = seal(vec![answer_of(&view, 0, true, Verdict::Allow), answer_of(&view, 2, true, Verdict::Allow)]).expect("one did not answer");
        assert_eq!(two.members().collect::<Vec<_>>(), [0, 2]);

        assert_eq!(
            seal(vec![answer_of(&view, 1, true, Verdict::Allow), answer_of(&view, 2, true, Verdict::Allow)]).unwrap_err().0,
            "the first machine of the order leads the epoch and has to accept its own charter"
        );
        assert_eq!(
            seal(vec![answer_of(&view, 0, true, Verdict::Allow), answer_of(&view, 1, false, Verdict::Refuse)]).unwrap_err().0,
            "1 machine accepted; an epoch has 2 members at the least"
        );
        assert_eq!(
            seal(vec![answer_of(&view, 0, true, Verdict::Allow), answer_of(&view, 1, true, Verdict::Allow), answer_of(&view, 1, true, Verdict::Allow)])
                .unwrap_err()
                .0,
            "Aspen answered twice"
        );
    }

    /// The same checks with real certificates: a machine's answer is signed
    /// by the key of a certificate of its own CA, and no other machine's
    /// certificate answers in its place.
    #[test]
    fn with_real_certificates_a_machines_answer_is_its_certificates() {
        use crate::chain::X509;
        use crate::chain::test_support::{Ca, NOW, sign};
        use crate::crypto::BusKey;
        use crate::proto::{Frame, Member};

        let cas = [Ca::new(&["localhost"]), Ca::new(&["localhost"])];
        let charter = Charter {
            epoch_id: vec![3; 16],
            name: "atlas".into(),
            goal: "A goal.".into(),
            members: ["Embra", "Aspen"]
                .iter()
                .zip(&cas)
                .map(|(name, ca)| Member {
                    instance: (*name).to_string(),
                    ca_key_sha256: crate::chain::key_fp(&ca.der()).unwrap().0.to_vec(),
                    ca_certificate: ca.der(),
                    soul_sha256: vec![7; 32],
                })
                .collect(),
            order: vec![0, 1],
            turn_bound: 12,
            frame: Some(Frame::default()),
            formed_wall_ms: NOW * 1000,
            sealed_as_a_set: true,
            build: crate::builds::TEST_BUILD.to_string(),
        };
        let view = CharterView::read(&charter.encode_to_vec(), &X509).expect("a charter of two real machines");

        let answer_with = |view: &CharterView, (leaf, key): (Vec<u8>, rcgen::KeyPair), member: u32| {
            let bus = BusKey::from_seed(&[5; 32]).public();
            let record = KeyRecord {
                start_id: 9,
                bus_public_key: bus.to_vec(),
                voucher: sign(&key, &voucher_message(&view.epoch, StartId(9), &bus)),
                leaf_certificate: leaf,
                charter_sha256: view.sha256.to_vec(),
            };
            let signed = AcceptanceBody {
                charter_sha256: view.sha256.to_vec(),
                member,
                accepted: true,
                clearance: Some(Clearance { verdict: Verdict::Allow as i32, ..Default::default() }),
                key: Some(record),
                build: view.charter.build.clone(),
            }
            .encode_to_vec();
            Acceptance { signature: sign(&key, &acceptance_message(&signed)), signed }
        };
        let answer_by = |ca: &Ca, member: u32| answer_with(&view, ca.peer(), member);
        assert!(read_acceptance(&view, &answer_by(&cas[1], 1), &X509).is_ok(), "Aspen's own certificate");
        assert_eq!(
            read_acceptance(&view, &answer_by(&cas[0], 1), &X509).unwrap_err().0,
            "Aspen's certificate does not chain to the CA key the charter names for it",
            "Embra's certificate answers in Aspen's place"
        );

        // An answer's certificate is read at the time the charter was
        // formed, and no reader's clock is asked: a certificate of one year,
        // as a link's is, answers the charter formed within it, at whatever
        // moment the charter is read afterwards. A charter that says it was
        // formed after the certificate ended is not answered by it.
        let a_year = || cas[1].peer_dated((2026, 1, 1), (2027, 1, 1));
        assert!(read_acceptance(&view, &answer_with(&view, a_year(), 1), &X509).is_ok(), "formed in the middle of 2026");
        let later = Charter { formed_wall_ms: (NOW + 2 * 365 * 86_400) * 1000, ..charter.clone() };
        let later = CharterView::read(&later.encode_to_vec(), &X509).unwrap();
        assert_eq!(
            read_acceptance(&later, &answer_with(&later, a_year(), 1), &X509).unwrap_err().0,
            "Aspen's certificate does not chain to the CA key the charter names for it",
            "formed in 2028, with a certificate that ended in 2027"
        );

        // A certificate that was made after the charter was formed answers
        // it too: an answer always comes after its charter, and a machine
        // whose service started again since has a new certificate. It is
        // read at its own first moment, and is that machine's own alone.
        let made_later = |ca: &Ca| ca.peer_dated((2026, 12, 1), (2027, 12, 1));
        assert!(read_acceptance(&view, &answer_with(&view, made_later(&cas[1]), 1), &X509).is_ok(), "formed in the middle of 2026, answered with a certificate of December");
        assert_eq!(
            read_acceptance(&view, &answer_with(&view, made_later(&cas[0]), 1), &X509).unwrap_err().0,
            "Aspen's certificate does not chain to the CA key the charter names for it",
            "another machine's later certificate"
        );

        // The set, with real certificates: the leader's word is its
        // machine's own, by a certificate that had not ended when the
        // charter was formed. Its service may have started again since
        // its answer: the certificate that seals is a later one.
        use crate::proto::SealedSet;
        let both = vec![answer_with(&view, cas[0].peer(), 0), answer_by(&cas[1], 1)];
        let sealed_by = |(leaf, key): (Vec<u8>, rcgen::KeyPair)| {
            let set = SealedSet { signature: sign(&key, &set_message(&both)), leaf_certificate: leaf };
            Sealed::read(&SealedCharter { charter: view.bytes.clone(), acceptances: both.clone(), set: Some(set) }, &X509).map(|sealed| sealed.members().count()).map_err(|fault| fault.0)
        };
        assert_eq!(sealed_by(cas[0].peer()), Ok(2), "the leader's certificate");
        assert_eq!(sealed_by(made_later(&cas[0])), Ok(2), "the leader's certificate of a later start");
        assert_eq!(sealed_by(cas[1].peer()), Err(NOT_THE_SET.to_string()), "a member's certificate seals no set");
        assert_eq!(sealed_by(cas[0].peer_dated((2026, 1, 1), (2026, 2, 1))), Err(NOT_THE_SET.to_string()), "a certificate of the leader's that had ended");
        let (leaf, key) = cas[0].peer();
        let over_one = SealedSet { signature: sign(&key, &set_message(&both[..1])), leaf_certificate: leaf };
        assert_eq!(
            Sealed::read(&SealedCharter { charter: view.bytes.clone(), acceptances: both.clone(), set: Some(over_one) }, &X509).unwrap_err().0,
            NOT_THE_SET,
            "the leader's word over fewer answers"
        );
    }
}
