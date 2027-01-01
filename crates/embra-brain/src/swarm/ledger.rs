//! The epoch's ledger as the brain shows it: what the tools `ledger_append`
//! and `ledger_query`, the command `/swarm ledger` and the status say of
//! it. The swarm service keeps the ledger in its machine's ledger database
//! and answers for it (`SwarmService.Ledger`); nothing here decides
//! anything.
//!
//! A record another member wrote is another instance's text: what leaves
//! here for the model goes through `texts::defused`, like the status of
//! the epoch.

use embra_common::proto::swarm as wire;
use embra_tools_core::swarm as page;
use serde_json::{Value, json};

use super::hub::Link;
use super::texts;
use super::view::View;

/// How much of a record's body a list shows, in characters; a record read
/// by its id is shown whole.
pub(crate) const BODY_LISTED: usize = 600;
/// What a record's parts are held to as they are shown, whatever the
/// database of the member that wrote them took: a member's own service
/// holds a record to its bounds when it writes one, and a reader does not
/// rest on that. Characters; the service's bounds are bytes, so nothing a
/// service wrote within its bounds is cut.
const BODY_WHOLE: usize = 64 << 10;
const TITLE_SHOWN: usize = 200;
const KIND_SHOWN: usize = 64;
const ID_SHOWN: usize = 140;
const REFS_SHOWN: usize = 16;
/// How many records a list holds when the call names no number, and at
/// most: the service's own page.
pub(crate) const LIMIT_DEFAULT: u32 = 20;
pub(crate) const LIMIT_MAX: u32 = 100;

/// One question to the service about the ledger. What it refuses is said
/// in its own sentence.
pub(crate) async fn ask(link: &dyn Link, ask: wire::ledger_ask::Ask) -> Result<wire::LedgerAnswer, String> {
    let is_append = matches!(&ask, wire::ledger_ask::Ask::Append(_));
    let answer = link.ledger(wire::LedgerAsk { ask: Some(ask) }).await?;
    match answer.ok {
        true => {
            if is_append {
                crate::qnm::emit_collective_ledger("active", "open");
            }
            Ok(answer)
        }
        false if answer.said.is_empty() => Err("the swarm service took the question and did not say why not".to_string()),
        false => Err(answer.said),
    }
}

/// Where the epoch's ledger stands, in a word: as the service's line of
/// the epoch says it.
pub(crate) fn stand_word(stand: wire::LedgerStand) -> &'static str {
    match stand {
        wire::LedgerStand::Unspecified => "not kept",
        wire::LedgerStand::Open => "open",
        wire::LedgerStand::Paused => "paused",
        wire::LedgerStand::Sealed => "sealed",
        wire::LedgerStand::NotClosed => "not closed",
    }
}

/// The ledger's stand of the epoch this instance is in, as the view has it.
pub(crate) fn stand_of(view: &View) -> wire::LedgerStand {
    view.epoch.as_ref().and_then(|epoch| epoch.ledger.as_ref()).map_or(wire::LedgerStand::Unspecified, wire::LedgerInfo::stand)
}

/// Where a ledger of another epoch stands, as this machine's database
/// holds it, in the stand's words: sealed; not closed when it is frozen or
/// a seal asked of it waits for its changes; open otherwise.
pub(crate) fn held_stand_word(sealed: bool, frozen: &str, seal_digest: &str) -> &'static str {
    if sealed {
        "sealed"
    } else if !frozen.is_empty() || !seal_digest.is_empty() {
        "not closed"
    } else {
        "open"
    }
}

/// A ledger of another epoch's stand put into a tool's result: the word
/// and what it rests on, named as the status names them for the epoch this
/// instance is in (the swarm tracker's #64: it was said nowhere).
pub(crate) fn put_held_stand(out: &mut Value, database: &str, frozen: &str, seal_digest: &str, sealed: bool) {
    if !database.is_empty() {
        out["ledger"] = json!("not read");
        out["database"] = json!(format!("the ledger's database did not say where it stands: {database}"));
        return;
    }
    out["ledger"] = json!(held_stand_word(sealed, frozen, seal_digest));
    if !frozen.is_empty() && !sealed {
        out["frozen_under"] = json!(frozen);
    }
    if !seal_digest.is_empty() {
        out[if sealed { "sealed_with_digest" } else { "seal_waits_with_digest" }] = json!(seal_digest);
    }
}

/// A ledger of another epoch as `/swarm ledger` lists it: its id whole and
/// where it stands.
fn held_line(held: &wire::HeldLedger) -> String {
    let id = whole_id(&held.epoch_id);
    if !held.database.is_empty() {
        return format!("- {id}: its database did not say where it stands ({})", held.database);
    }
    let mut line = format!("- {id}: {}", held_stand_word(held.sealed, &held.frozen, &held.seal_digest));
    if !held.frozen.is_empty() && !held.sealed {
        line.push_str(&format!(", frozen under \"{}\"", held.frozen));
    }
    match (held.seal_digest.is_empty(), held.sealed) {
        (false, true) => line.push_str(&format!(", digest {}", held.seal_digest)),
        (false, false) => line.push_str(&format!(", its seal waits for records this machine does not hold yet (digest {})", held.seal_digest)),
        (true, _) => {}
    }
    line
}

/// An epoch's id whole, as a ledger is named by it: thirty-two digits.
pub(crate) fn whole_id(id: &[u8]) -> String {
    hex::encode(id)
}

/// The epoch `digits` names among `held`: the one whose id begins so.
/// Four digits at the least, so that a slip names none.
pub(crate) fn named_among(held: &[Vec<u8>], digits: &str) -> Result<Vec<u8>, String> {
    let digits = digits.trim().to_ascii_lowercase();
    if digits.len() < 4 || digits.len() > 32 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("an epoch is named by the first digits of its id, four at the least: \"{}\" is none", page::shown(&digits, 40).text));
    }
    let mut named = held.iter().filter(|id| whole_id(id).starts_with(&digits));
    match (named.next(), named.next()) {
        (Some(id), None) => Ok(id.clone()),
        (Some(_), Some(_)) => Err(format!("more than one ledger this machine holds begins with {digits}: name more digits")),
        (None, _) if held.is_empty() => Err("this machine holds no ledger".to_string()),
        (None, _) => Err(format!("this machine holds no ledger of an epoch whose id begins with {digits}. It holds: {}", held.iter().map(|id| whole_id(id)).collect::<Vec<_>>().join(", "))),
    }
}

/// When a record was written, as its writer's clock said. A record that
/// says no time (a stream's binding, written before bindings said one) is
/// said so, never as the clock's zero.
fn at(ms: u64) -> String {
    if ms == 0 {
        return AT_NOT_RECORDED.to_string();
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64).map_or_else(|| ms.to_string(), |at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// What a record that says no time shows for it.
const AT_NOT_RECORDED: &str = "not recorded";

/// Who wrote a record: the member its stream is bound to, by name where
/// this instance is in that epoch; what the record says of itself where
/// no binding was read (a ledger of another epoch).
fn by(record: &wire::LedgerRecord, view: Option<&View>) -> String {
    match (record.bound, view) {
        (true, Some(view)) => view.name_of(record.member),
        (true, None) => format!("member {}", record.member),
        (false, _) => format!("member {} (as the record says: its stream is bound to none here)", record.member),
    }
}

/// One record as a tool's result holds it. `view`: the epoch this
/// instance is in, when the record is of its ledger: the writer's name
/// and the count of the members come from it. `whole`: the body whole,
/// else cut at [`BODY_LISTED`] with the cut said.
///
/// Every part is another instance's text, shown as one is
/// (`texts::readable`): on its line or lines, without a character that
/// cannot be seen or that turns the reading direction, without control
/// markup of a chat format, and then within its bound.
pub(crate) fn record_json(record: &wire::LedgerRecord, view: Option<&View>, whole: bool) -> Value {
    let line = |text: &str, max: usize| texts::readable(text, max, false).text;
    let mut row = json!({
        "id": line(&record.id, ID_SHOWN),
        "kind": line(&record.kind, KIND_SHOWN),
        "title": line(&record.title, TITLE_SHOWN),
        "by": by(record, view),
        "at": at(record.at_ms),
        "settled": record.settled,
    });
    if let Some(view) = view {
        row["held_by"] = json!(format!("{} of {}", record.held_by, view.names().len()));
    }
    if !record.refs.is_empty() {
        row["refs"] = record.refs.iter().take(REFS_SHOWN).map(|named| json!(line(named, ID_SHOWN))).collect();
    }
    if !record.body.is_empty() {
        let shown = texts::readable(&record.body, if whole { BODY_WHOLE } else { BODY_LISTED }, true);
        row["body"] = json!(shown.text);
        if shown.cut {
            row["body_cut"] = json!(match whole {
                true => format!("the body is {} bytes, more than a record holds: it is cut here", shown.bytes),
                false => format!("the body is {} bytes: ledger_query with this id shows it whole", shown.bytes),
            });
        }
    }
    row
}

fn short(origin: &[u8]) -> String {
    hex::encode(origin).chars().take(12).collect()
}

/// What keeps this machine's ledger database from its work, in the
/// service's words: it does not answer, or it takes nothing new.
fn databases_word(status: &wire::LedgerStatus) -> Option<&str> {
    [&status.database, &status.no_room].into_iter().map(String::as_str).find(|said| !said.is_empty())
}

/// The ledger itself, as a tool's result holds it.
pub(crate) fn status_json(status: &wire::LedgerStatus, view: Option<&View>) -> Value {
    if !status.kept {
        return json!({"ledger": "not kept", "why": "this instance's swarm service keeps no ledger"});
    }
    let name = |member: u32| view.map_or_else(|| format!("member {member}"), |view| view.name_of(member));
    let mut out = json!({ "holds": status.held.iter().map(|id| whole_id(id)).collect::<Vec<_>>() });
    if !status.held_ledgers.is_empty() {
        out["held_ledgers"] = status
            .held_ledgers
            .iter()
            .map(|held| {
                let mut row = json!({ "epoch": whole_id(&held.epoch_id) });
                put_held_stand(&mut row, &held.database, &held.frozen, &held.seal_digest, held.sealed);
                row
            })
            .collect();
    }
    if let Some(said) = databases_word(status) {
        out["database"] = json!(said);
    }
    if status.epoch_id.is_empty() {
        return out;
    }
    out["epoch"] = json!(whole_id(&status.epoch_id));
    if let Some(view) = view {
        out["ledger"] = json!(stand_word(stand_of(view)));
    }
    if !status.frozen.is_empty() {
        out["frozen_under"] = json!(status.frozen);
    }
    if !status.seal_digest.is_empty() {
        out[if status.sealed { "sealed_with_digest" } else { "seal_waits_with_digest" }] = json!(status.seal_digest);
    }
    if status.set_aside > 0 {
        out["set_aside"] = json!(status.set_aside);
    }
    out["streams"] = status
        .streams
        .iter()
        .map(|stream| json!({"stream": short(&stream.origin), "of": if stream.bound { name(stream.member) } else { "no member: not bound".to_string() }, "held_here": stream.held, "settled": stream.settled}))
        .collect();
    out["members"] = status
        .peers
        .iter()
        .map(|peer| {
            let mut row = json!({"member": name(peer.member), "database": if peer.answers { "answers".to_string() } else if peer.error.is_empty() { "not read yet".to_string() } else { format!("does not answer: {}", peer.error) }});
            if !peer.frozen.is_empty() {
                row["frozen_under"] = json!(peer.frozen);
            }
            if peer.behind > 0 {
                row["behind"] = json!(peer.behind);
            }
            row
        })
        .collect();
    out
}

/// The ledger itself, as `/swarm ledger` says it to the operator.
pub(crate) fn status_text(status: &wire::LedgerStatus, view: Option<&View>) -> String {
    if !status.kept {
        return "This instance's swarm service keeps no ledger.".to_string();
    }
    let name = |member: u32| view.map_or_else(|| format!("member {member}"), |view| view.name_of(member));
    let mut lines = Vec::new();
    if let Some(said) = databases_word(status) {
        lines.push(super::act::sentence(said));
    }
    if status.epoch_id.is_empty() {
        lines.push("This instance is in no epoch.".to_string());
    } else {
        let stand = view.map(|view| stand_word(stand_of(view))).unwrap_or("kept");
        // The id whole: a machine granted this ledger fetches it by it.
        let mut head = format!("The ledger of epoch {} is {stand}", whole_id(&status.epoch_id));
        if !status.frozen.is_empty() && !status.sealed {
            head.push_str(&format!(", frozen under \"{}\"", status.frozen));
        }
        match (status.seal_digest.is_empty(), status.sealed) {
            (false, true) => head.push_str(&format!(". Its digest: {}", status.seal_digest)),
            (false, false) => head.push_str(&format!(". Its seal waits for records this machine does not hold yet (digest {})", status.seal_digest)),
            (true, _) => {}
        }
        head.push('.');
        lines.push(head);
        match status.set_aside {
            0 => {}
            1 => lines.push("1 change of this machine's lies past the seal and was set aside: its database keeps and lists it.".to_string()),
            n => lines.push(format!("{n} changes of this machine's lie past the seal and were set aside: its database keeps and lists them.")),
        }
        for stream in &status.streams {
            let of = if stream.bound { name(stream.member) } else { "no member (not bound)".to_string() };
            lines.push(format!("- stream {} of {of}: {} held here, {} settled", short(&stream.origin), stream.held, stream.settled));
        }
        for peer in &status.peers {
            let database = if peer.answers { "its database answers".to_string() } else if peer.error.is_empty() { "its database was not read yet".to_string() } else { format!("its database does not answer ({})", peer.error) };
            let frozen = if peer.frozen.is_empty() { String::new() } else { format!(", frozen under \"{}\"", peer.frozen) };
            let behind = if peer.behind > 0 { format!(", {} behind this machine", peer.behind) } else { String::new() };
            lines.push(format!("- {}: {database}{frozen}{behind}", name(peer.member)));
        }
    }
    let others: Vec<String> = status.held.iter().filter(|id| **id != status.epoch_id).map(|id| whole_id(id)).collect();
    if !status.held_ledgers.is_empty() {
        lines.push("Ledgers of other epochs this machine holds:".to_string());
        lines.extend(status.held_ledgers.iter().map(held_line));
        lines.push("/swarm ledger grant <machine> <epoch> lets a machine this one was paired with read one that is sealed; that machine reads it with /swarm ledger fetch <machine> <epoch>.".to_string());
    } else if !others.is_empty() {
        lines.push(format!("Ledgers of other epochs this machine holds: {}.", others.join(", ")));
        lines.push("/swarm ledger grant <machine> <epoch> lets a machine this one was paired with read one that is sealed; that machine reads it with /swarm ledger fetch <machine> <epoch>.".to_string());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, body: &str) -> wire::LedgerRecord {
        wire::LedgerRecord {
            id: id.to_string(),
            kind: "finding".to_string(),
            title: "Where the archives disagree".to_string(),
            body: body.to_string(),
            refs: vec!["aa.1".to_string()],
            bound: true,
            member: 1,
            at_ms: 1_784_505_600_000,
            origin: vec![0xab; 32],
            oseq: 3,
            held_by: 2,
            settled: true,
        }
    }

    fn view() -> View {
        let row = |member: u32, name: &str, link: wire::MemberLink| wire::MemberRow { member, name: name.to_string(), link: link as i32, ..Default::default() };
        View {
            members: vec![row(0, "Embra", wire::MemberLink::Own), row(1, "Aspen", wire::MemberLink::Up), row(2, "Cerulean", wire::MemberLink::Up), row(3, "Dune", wire::MemberLink::Out)],
            epoch: Some(wire::EpochInfo { ledger: Some(wire::LedgerInfo { stand: wire::LedgerStand::Paused as i32, ..Default::default() }), ..Default::default() }),
            ..Default::default()
        }
    }

    /// A record is shown with who wrote it by name, when, how many of the
    /// members in effect hold it, and its body: cut in a list with the cut
    /// said, whole by its id. In a ledger of another epoch no name is
    /// known and the record's own word is said as that.
    #[test]
    fn a_record_says_who_wrote_it_how_many_hold_it_and_its_body_cut_or_whole() {
        let view = view();
        let short = record_json(&record("ab.3", "Two of them."), Some(&view), false);
        assert_eq!(
            short,
            json!({"id": "ab.3", "kind": "finding", "title": "Where the archives disagree", "by": "Aspen", "at": "2026-07-20T00:00:00Z", "settled": true, "held_by": "2 of 3", "refs": ["aa.1"], "body": "Two of them."})
        );
        let long = "x".repeat(BODY_LISTED + 50);
        let cut = record_json(&record("ab.4", &long), Some(&view), false);
        assert_eq!(cut["body"].as_str().unwrap().len(), BODY_LISTED);
        assert_eq!(cut["body_cut"], json!(format!("the body is {} bytes: ledger_query with this id shows it whole", BODY_LISTED + 50)));
        let whole = record_json(&record("ab.4", &long), Some(&view), true);
        assert_eq!((whole["body"].as_str().unwrap().len(), whole.get("body_cut")), (BODY_LISTED + 50, None));
        let no_body = record_json(&wire::LedgerRecord { body: String::new(), refs: Vec::new(), ..record("ab.5", "") }, Some(&view), false);
        assert!(no_body.get("body").is_none() && no_body.get("refs").is_none());
        // A record that says no time (a binding written before bindings
        // said one) is not shown at the clock's zero.
        let no_time = record_json(&wire::LedgerRecord { at_ms: 0, ..record("ab.binding", "") }, Some(&view), false);
        assert_eq!(no_time["at"], json!("not recorded"));

        // A record is its writer's text, whatever that member's database
        // took: each part is shown on its line, without what cannot be
        // seen, within its bound.
        let hostile = wire::LedgerRecord {
            id: format!("ab.\u{202e}3\n{}", "9".repeat(300)),
            kind: "fin\u{0007}ding\nx".into(),
            title: format!("A title\nof two lines\u{200b} {}", "t".repeat(400)),
            body: format!("one\u{202e}\ntwo{}", "b".repeat(BODY_WHOLE)),
            refs: (0..40).map(|n| format!("r{n}\n")).collect(),
            ..record("x", "")
        };
        let shown = record_json(&hostile, Some(&view), true);
        assert_eq!((shown["id"].as_str().unwrap().chars().count(), shown["id"].as_str().unwrap().starts_with("ab.3 99")), (ID_SHOWN, true));
        assert_eq!(shown["kind"], json!("finding x"));
        assert!(shown["title"].as_str().unwrap().starts_with("A title of two lines t") && shown["title"].as_str().unwrap().chars().count() == TITLE_SHOWN);
        assert!(shown["body"].as_str().unwrap().starts_with("one\ntwob") && shown["body"].as_str().unwrap().chars().count() == BODY_WHOLE);
        assert_eq!(shown["body_cut"], json!(format!("the body is {} bytes, more than a record holds: it is cut here", hostile.body.len())));
        assert_eq!((shown["refs"].as_array().unwrap().len(), &shown["refs"][0]), (REFS_SHOWN, &json!("r0 ")));

        // Another epoch's ledger: no view, and a stream bound to none.
        let elsewhere = record_json(&wire::LedgerRecord { bound: false, member: 2, ..record("ab.3", "") }, None, false);
        assert_eq!(elsewhere["by"], json!("member 2 (as the record says: its stream is bound to none here)"));
        assert!(elsewhere.get("held_by").is_none(), "no member is counted where this machine holds no charter");
        assert_eq!(record_json(&record("ab.3", ""), None, false)["by"], json!("member 1"));
    }

    /// An epoch is named by the first digits of its id among the ledgers
    /// this machine holds: one, or the refusal says what there is.
    #[test]
    fn an_epoch_is_named_by_the_first_digits_of_its_id_among_the_ledgers_held() {
        let held = vec![vec![0x6e; 16], [vec![0x6e, 0x6f], vec![0x11; 14]].concat(), vec![0x32; 16]];
        assert_eq!(named_among(&held, "3232"), Ok(vec![0x32; 16]));
        assert_eq!(named_among(&held, " 6E6F11 "), Ok(held[1].clone()), "upper case and spaces are the operator's");
        assert_eq!(named_among(&held, &"32".repeat(16)), Ok(vec![0x32; 16]), "the whole id");
        assert_eq!(named_among(&held, "6e6e").unwrap(), vec![0x6e; 16]);
        assert_eq!(named_among(&held, "6e6").unwrap_err(), "an epoch is named by the first digits of its id, four at the least: \"6e6\" is none");
        assert_eq!(named_among(&[vec![0x6e; 16], vec![0x6e; 16].into_iter().chain([]).collect()], "6e6e").unwrap_err(), "more than one ledger this machine holds begins with 6e6e: name more digits");
        assert!(named_among(&held, "zzzz").unwrap_err().starts_with("an epoch is named by the first digits"));
        assert_eq!(named_among(&held, "abcd").unwrap_err(), format!("this machine holds no ledger of an epoch whose id begins with abcd. It holds: {}, {}, {}", "6e".repeat(16), whole_id(&held[1]), "32".repeat(16)));
        assert_eq!(named_among(&[], "abcd").unwrap_err(), "this machine holds no ledger");
        assert!(named_among(&held, &"32".repeat(17)).is_err());
    }

    fn status() -> wire::LedgerStatus {
        wire::LedgerStatus {
            kept: true,
            database: String::new(),
            no_room: String::new(),
            epoch_id: vec![0x6e; 16],
            collection: format!("epoch_{}", "6e".repeat(16)),
            frozen: "pause 1.5".to_string(),
            seal_digest: String::new(),
            sealed: false,
            set_aside: 0,
            streams: vec![wire::LedgerStream { origin: vec![0xab; 32], bound: true, member: 1, held: 3, settled: 2 }, wire::LedgerStream { origin: vec![0xcd; 32], bound: false, member: 0, held: 1, settled: 0 }],
            peers: vec![
                wire::LedgerPeer { member: 1, answers: true, error: String::new(), frozen: "pause 1.5".to_string(), behind: 0 },
                wire::LedgerPeer { member: 2, answers: false, error: "no answer in time".to_string(), frozen: String::new(), behind: 2 },
            ],
            held: vec![vec![0x6e; 16], vec![0x32; 16]],
            held_ledgers: Vec::new(),
        }
    }

    /// The ledger itself, for the operator and for the intelligence: where
    /// it stands, each stream with how far it is held and settled, each
    /// member's database, and the other ledgers the machine holds.
    #[test]
    fn the_ledger_itself_is_said_with_its_streams_its_members_databases_and_what_else_is_held() {
        let view = view();
        assert_eq!(
            status_text(&status(), Some(&view)),
            format!(
                "The ledger of epoch {} is paused, frozen under \"pause 1.5\".\n\
                 - stream abababababab of Aspen: 3 held here, 2 settled\n\
                 - stream cdcdcdcdcdcd of no member (not bound): 1 held here, 0 settled\n\
                 - Aspen: its database answers, frozen under \"pause 1.5\"\n\
                 - Cerulean: its database does not answer (no answer in time), 2 behind this machine\n\
                 Ledgers of other epochs this machine holds: {}.\n\
                 /swarm ledger grant <machine> <epoch> lets a machine this one was paired with read one that is sealed; that machine reads it with /swarm ledger fetch <machine> <epoch>.",
                "6e".repeat(16),
                "32".repeat(16)
            )
        );
        let sealed = wire::LedgerStatus { seal_digest: "d1".repeat(32), sealed: true, set_aside: 2, peers: Vec::new(), streams: Vec::new(), held: vec![vec![0x6e; 16]], ..status() };
        let mut over = view.clone();
        over.epoch.as_mut().unwrap().ledger.as_mut().unwrap().stand = wire::LedgerStand::Sealed as i32;
        assert_eq!(
            status_text(&sealed, Some(&over)),
            format!("The ledger of epoch {} is sealed. Its digest: {}.\n2 changes of this machine's lie past the seal and were set aside: its database keeps and lists them.", "6e".repeat(16), "d1".repeat(32))
        );
        let one = wire::LedgerStatus { set_aside: 1, ..sealed.clone() };
        assert!(status_text(&one, Some(&over)).ends_with("\n1 change of this machine's lies past the seal and was set aside: its database keeps and lists it."), "{}", status_text(&one, Some(&over)));
        let waits = wire::LedgerStatus { seal_digest: "d1".repeat(32), sealed: false, peers: Vec::new(), streams: Vec::new(), held: Vec::new(), ..status() };
        assert!(status_text(&waits, Some(&over)).contains("Its seal waits for records this machine does not hold yet (digest d1d1"), "{}", status_text(&waits, Some(&over)));
        assert_eq!(status_text(&wire::LedgerStatus::default(), None), "This instance's swarm service keeps no ledger.");
        let idle = wire::LedgerStatus { kept: true, held: vec![vec![0x32; 16]], database: "the ledger's database does not answer (refused)".to_string(), ..Default::default() };
        assert!(status_text(&idle, None).starts_with("The ledger's database does not answer (refused).\nThis instance is in no epoch.\nLedgers of other epochs this machine holds: 3232"));
        assert_eq!(status_json(&idle, None)["database"], json!("the ledger's database does not answer (refused)"));
        // One that answers and takes nothing new.
        let full = wire::LedgerStatus { no_room: "DATA is nearly full on this machine".to_string(), ..status() };
        assert!(status_text(&full, Some(&view)).starts_with("DATA is nearly full on this machine.\nThe ledger of epoch "));
        assert_eq!(status_json(&full, Some(&view))["database"], json!("DATA is nearly full on this machine"));

        let said = status_json(&status(), Some(&view));
        assert_eq!(said["ledger"], json!("paused"));
        assert_eq!(said["epoch"], json!("6e".repeat(16)));
        assert_eq!(said["frozen_under"], json!("pause 1.5"));
        assert_eq!(said["streams"][0], json!({"stream": "abababababab", "of": "Aspen", "held_here": 3, "settled": 2}));
        assert_eq!(said["streams"][1]["of"], json!("no member: not bound"));
        assert_eq!(said["members"][1], json!({"member": "Cerulean", "database": "does not answer: no answer in time", "behind": 2}));
        assert_eq!(said["holds"], json!(["6e".repeat(16), "32".repeat(16)]));
        assert_eq!(status_json(&sealed, Some(&over))["sealed_with_digest"], json!("d1".repeat(32)));
        assert_eq!(status_json(&waits, Some(&over))["seal_waits_with_digest"], json!("d1".repeat(32)));
        assert_eq!(status_json(&wire::LedgerStatus::default(), None), json!({"ledger": "not kept", "why": "this instance's swarm service keeps no ledger"}));
    }

    /// A ledger of another epoch this machine holds says where it stands,
    /// as its database says it: sealed with its digest, not closed under the
    /// label it is frozen under or with a seal that waits, open, or not
    /// read (the swarm tracker's #64: the held ledgers were listed by their
    /// ids alone).
    #[test]
    fn each_ledger_held_of_another_epoch_says_where_it_stands() {
        let held = |byte: u8, frozen: &str, digest: &str, sealed: bool, database: &str| wire::HeldLedger {
            epoch_id: vec![byte; 16],
            database: database.to_string(),
            frozen: frozen.to_string(),
            seal_digest: digest.to_string(),
            sealed,
        };
        let status = wire::LedgerStatus {
            kept: true,
            held: [0x32, 0x33, 0x34, 0x35, 0x36].map(|byte| vec![byte; 16]).to_vec(),
            held_ledgers: vec![
                held(0x32, "pause 0.9", &"d2".repeat(32), true, ""),
                held(0x33, "void 0.4", "", false, ""),
                held(0x34, "pause 1.2", &"d4".repeat(32), false, ""),
                held(0x35, "", "", false, ""),
                held(0x36, "", "", false, "no answer"),
            ],
            ..Default::default()
        };
        assert_eq!(
            status_text(&status, None),
            [
                "This instance is in no epoch.".to_string(),
                "Ledgers of other epochs this machine holds:".to_string(),
                format!("- {}: sealed, digest {}", "32".repeat(16), "d2".repeat(32)),
                format!("- {}: not closed, frozen under \"void 0.4\"", "33".repeat(16)),
                format!("- {}: not closed, frozen under \"pause 1.2\", its seal waits for records this machine does not hold yet (digest {})", "34".repeat(16), "d4".repeat(32)),
                format!("- {}: open", "35".repeat(16)),
                format!("- {}: its database did not say where it stands (no answer)", "36".repeat(16)),
                "/swarm ledger grant <machine> <epoch> lets a machine this one was paired with read one that is sealed; that machine reads it with /swarm ledger fetch <machine> <epoch>.".to_string(),
            ]
            .join("\n")
        );
        let said = status_json(&status, None);
        assert_eq!(
            said["held_ledgers"],
            json!([
                {"epoch": "32".repeat(16), "ledger": "sealed", "sealed_with_digest": "d2".repeat(32)},
                {"epoch": "33".repeat(16), "ledger": "not closed", "frozen_under": "void 0.4"},
                {"epoch": "34".repeat(16), "ledger": "not closed", "frozen_under": "pause 1.2", "seal_waits_with_digest": "d4".repeat(32)},
                {"epoch": "35".repeat(16), "ledger": "open"},
                {"epoch": "36".repeat(16), "ledger": "not read", "database": "the ledger's database did not say where it stands: no answer"},
            ])
        );
        assert_eq!(said["holds"].as_array().map(Vec::len), Some(5), "the ids as before");
    }

    #[test]
    fn the_ledgers_stand_is_said_in_a_word() {
        use wire::LedgerStand::*;
        assert_eq!([Unspecified, Open, Paused, Sealed, NotClosed].map(stand_word), ["not kept", "open", "paused", "sealed", "not closed"]);
        assert_eq!(stand_of(&view()), Paused);
        assert_eq!(stand_of(&View::default()), Unspecified);
    }
}
