//! The journal and the apply, on both engines.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::engine::storage::{MemoryConfig, Storage};
use crate::error::AppError;
use crate::query::executor::execute_query;
use crate::query::filter::parse_filter;
use crate::query::parser::ParsedQuery;

use super::apply::Outcome;
use super::change::{Change, Draft, Hash, Op, StreamKey, Version};
use super::journal::{Offered, version_of_doc};
use super::{Admit, Conflict};

const C: &str = "ledger";

/// The engines this build has.
fn engines() -> Vec<&'static str> {
    let built = |engine: &&str| match *engine {
        "fjall" => cfg!(feature = "fjall"),
        _ => cfg!(feature = "rocksdb"),
    };
    ["fjall", "rocksdb"].into_iter().filter(built).collect()
}

fn open_at(dir: &std::path::Path, engine: &str, on: bool) -> Storage {
    let storage = Storage::open_with_config(dir, engine, MemoryConfig::default()).unwrap();
    storage.replication.set_on(on);
    storage
}

/// A database with `--replication` and the collection enabled, admitting
/// every stream.
fn replica(engine: &str) -> (tempfile::TempDir, Storage) {
    let tmp = tempfile::TempDir::new().unwrap();
    let storage = open_at(tmp.path(), engine, true);
    storage.create_collection(C).unwrap();
    storage.enable_replication(C, Admit::All).unwrap();
    (tmp, storage)
}

fn all(storage: &Storage) -> Vec<Offered> {
    let mut out = Vec::new();
    loop {
        let after = out.last().map_or(0, |one: &Offered| one.lseq);
        let page = storage.changes_after(C, after, 3).unwrap();
        if page.changes.is_empty() {
            assert_eq!(
                page.head, after,
                "the feed ends at the journal's last place on the disk"
            );
            return out;
        }
        out.extend(page.changes);
    }
}

/// Every document, by id.
fn docs(storage: &Storage) -> Vec<Value> {
    let mut docs = storage.scan_all_documents(C).unwrap();
    docs.sort_by(|a, b| a["_id"].as_str().cmp(&b["_id"].as_str()));
    docs
}

fn by_kind(storage: &Storage, kind: &str) -> Vec<String> {
    let parsed = ParsedQuery {
        filter: Some(parse_filter(&json!({"kind": kind})).unwrap()),
        sort: vec![],
        limit: 1_000,
        offset: 0,
        fields: None,
        count_only: false,
        cursor: None,
    };
    let mut ids: Vec<String> = execute_query(storage, C, &parsed)
        .unwrap()
        .docs
        .iter()
        .map(|doc| doc["_id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

/// Read everything `from` serves after this replica's checkpoint for it,
/// and apply it here: the outcomes, in the feed's order.
fn pull(to: &Storage, from: &Storage, source: &str) -> Vec<Outcome> {
    let mut outcomes = Vec::new();
    // Each round reads on from the checkpoint the round before left.
    for _ in 0..500 {
        let after = to
            .replication_status(C)
            .unwrap()
            .pulls
            .iter()
            .find(|pull| pull.source == source)
            .map_or(0, |pull| pull.checkpoint);
        let page = from.changes_after(C, after, 4).unwrap();
        if page.changes.is_empty() {
            return outcomes;
        }
        let applied = to.apply_changes(C, Some(source), page.changes).unwrap();
        assert_eq!(applied.stopped, None);
        outcomes.extend(applied.outcomes);
    }
    panic!("the checkpoint for {source} does not move: the same page is read again")
}

/// A mix of every kind of write.
fn write_a_mix(storage: &Storage) {
    storage
        .insert_document(C, json!({"kind": "note", "n": 1}))
        .unwrap();
    storage
        .insert_document(C, json!({"_id": "a", "kind": "note", "n": 2}))
        .unwrap();
    storage
        .replace_document(C, "a", json!({"kind": "finding", "n": 3}))
        .unwrap();
    storage
        .partial_update_document(C, "a", json!({"n": 4, "extra": {"deep": [1, 2]}}))
        .unwrap();
    let (inserted, errors) = storage
        .bulk_insert_documents(
            C,
            vec![
                json!({"_id": "b", "kind": "note"}),
                json!({"kind": "note"}),
                json!({"_id": "c", "kind": "task"}),
            ],
        )
        .unwrap();
    assert_eq!((inserted, errors.len()), (3, 0));
    let note = parse_filter(&json!({"kind": "note"})).unwrap();
    assert_eq!(
        storage
            .update_by_query(C, &note, &json!({"$set": {"seen": true}}))
            .unwrap(),
        3
    );
    storage.delete_document(C, "b").unwrap();
    let task = parse_filter(&json!({"kind": "task"})).unwrap();
    assert_eq!(storage.delete_by_query(C, &task).unwrap(), 1);
}

/// Every write to a replicated collection is a change of this replica's
/// stream, in the batch that writes the document: numbered in the order of
/// the commits, each naming the one before it, each signed, and the
/// document carries the version of its last change. Each write is on the
/// disk before it returns; a write to another collection is as it was.
#[test]
fn every_write_is_a_change_of_the_stream_in_the_batch_of_its_document() {
    for engine in engines() {
        let (_tmp, storage) = replica(engine);
        let origin = storage.replication_status(C).unwrap().origin;
        let before = storage.sync_count();
        write_a_mix(&storage);
        // 2 inserts, a replace, a patch, 3 of the bulk, 3 updates, 2 deletes.
        let changes = all(&storage);
        assert_eq!(changes.len(), 12, "{engine}");
        let mut prev = Hash::NONE;
        for (at, one) in changes.iter().enumerate() {
            let change = &one.change;
            assert_eq!(
                (one.lseq, change.oseq, change.origin),
                (at as u64 + 1, at as u64 + 1, origin)
            );
            assert_eq!(change.prev, prev);
            assert_eq!(change.verify(C), Ok(()));
            if let Some(doc) = &change.doc {
                assert_eq!(
                    version_of_doc(doc),
                    Some(change.version()),
                    "the document carries its change's version"
                );
                assert_eq!(doc["_id"], json!(change.id));
            }
            prev = change.hash;
        }
        let ops: Vec<Op> = changes.iter().map(|one| one.change.op).collect();
        assert_eq!(ops.iter().filter(|op| **op == Op::Delete).count(), 2);
        // A write over a document names the version it was written over; a new id names none.
        assert_eq!(changes[0].change.base, None);
        assert_eq!(
            changes[2].change.base,
            Some(changes[1].change.version()),
            "the replace, over the insert"
        );
        assert_eq!(
            changes[3].change.base,
            Some(changes[2].change.version()),
            "the patch, over the replace"
        );
        // What is stored is what the last change of each document says.
        for doc in docs(&storage) {
            let version = version_of_doc(&doc).unwrap();
            let last = changes
                .iter()
                .rev()
                .find(|one| one.change.id == doc["_id"].as_str().unwrap())
                .unwrap();
            assert_eq!(
                (last.change.version(), last.change.doc.as_ref()),
                (version, Some(&doc))
            );
        }
        let status = storage.replication_status(C).unwrap();
        assert_eq!(
            (status.journal, status.synced, status.conflicts),
            (12, 12, 0)
        );
        // The feed ends where the journal is on the disk, whatever lies
        // behind that place.
        let replicated = storage.replication.get(C).unwrap();
        replicated
            .synced
            .store(5, std::sync::atomic::Ordering::Release);
        let page = storage.changes_after(C, 0, 1_000).unwrap();
        assert_eq!((page.changes.len(), page.head), (5, 5));
        assert!(storage.changes_after(C, 5, 10).unwrap().changes.is_empty());
        replicated
            .synced
            .store(12, std::sync::atomic::Ordering::Release);
        assert_eq!(
            (
                status.streams.len(),
                status.streams[0].oseq,
                status.streams[0].hash
            ),
            (1, 12, prev)
        );
        // One sync a commit: 4 single writes, one bulk, one chunk of updates, a delete, one chunk of deletes.
        assert_eq!(storage.sync_count() - before, 8, "{engine}");

        // A collection that is not replicated: no journal, no version, no sync.
        storage.create_collection("plain").unwrap();
        let before = storage.sync_count();
        let doc = storage
            .insert_document("plain", json!({"_id": "p", "_origin": "mine", "n": 1}))
            .unwrap();
        assert_eq!(
            (doc["_origin"].as_str(), doc.get("_oseq")),
            (Some("mine"), None),
            "a field of the client's own"
        );
        storage.delete_document("plain", "p").unwrap();
        assert_eq!(storage.sync_count(), before);
        assert!(matches!(
            storage.changes_after("plain", 0, 10),
            Err(AppError::NotReplicated(_))
        ));
    }
}

/// The changes of one replica, applied at another, make it equal to the
/// first: the documents byte for byte, the index entries, the count. They
/// are taken a page at a time, a replay writes nothing, and a third
/// replica takes them from the second.
#[test]
fn one_replicas_changes_make_another_equal_to_it_and_a_replay_writes_nothing() {
    for engine in engines() {
        let other = engines()
            .into_iter()
            .find(|other| *other != engine)
            .unwrap_or(engine);
        let (_ta, a) = replica(engine);
        let (_tb, b) = replica(other);
        let (_tc, c) = replica(engine);
        for storage in [&a, &b, &c] {
            storage
                .create_index(C, "by_kind", &["kind".to_string()])
                .unwrap();
        }
        write_a_mix(&a);

        let before = b.sync_count();
        let outcomes = pull(&b, &a, "a");
        assert_eq!(outcomes, vec![Outcome::Applied; 12]);
        assert_eq!(
            b.sync_count() - before,
            3,
            "three pages of four, each on the disk before it is answered"
        );
        assert_eq!(docs(&b), docs(&a), "{engine} to {other}");
        assert_eq!(
            b.collection_doc_count(C).unwrap(),
            a.collection_doc_count(C).unwrap()
        );
        for kind in ["note", "finding", "task"] {
            assert_eq!(by_kind(&b, kind), by_kind(&a, kind), "{kind}");
        }
        let (sa, sb) = (
            a.replication_status(C).unwrap(),
            b.replication_status(C).unwrap(),
        );
        assert_eq!((sb.journal, sb.synced), (12, 12));
        assert_eq!(sb.streams.len(), 1, "it wrote nothing of its own");
        assert_eq!(
            (sb.streams[0].origin, sb.streams[0].oseq, sb.streams[0].hash),
            (sa.origin, 12, sa.streams[0].hash)
        );
        assert_eq!(
            (
                sb.pulls.len(),
                sb.pulls[0].source.as_str(),
                sb.pulls[0].checkpoint
            ),
            (1, "a", 12)
        );

        // Everything again, from the start: nothing is written.
        let again = b
            .apply_changes(C, None, a.changes_after(C, 0, 1_000).unwrap().changes)
            .unwrap();
        assert_eq!(
            (again.outcomes, again.stopped, again.checkpoint),
            (vec![Outcome::Same; 12], None, None)
        );
        let again = b
            .apply_changes(C, Some("a"), a.changes_after(C, 6, 1_000).unwrap().changes)
            .unwrap();
        assert_eq!(again.outcomes, vec![Outcome::Same; 6]);
        assert_eq!(b.replication_status(C).unwrap().journal, 12);
        assert_eq!(docs(&b), docs(&a));

        // The third takes them from the second.
        assert_eq!(pull(&c, &b, "b"), vec![Outcome::Applied; 12]);
        assert_eq!(docs(&c), docs(&a));
        // And what the third writes reaches the first through the second.
        c.insert_document(C, json!({"_id": "z", "kind": "note"}))
            .unwrap();
        assert_eq!(
            pull(&b, &c, "c"),
            [vec![Outcome::Same; 12], vec![Outcome::Applied]].concat()
        );
        assert_eq!(
            pull(&a, &b, "b"),
            [vec![Outcome::Same; 12], vec![Outcome::Applied]].concat()
        );
        assert_eq!(docs(&a), docs(&c));
        assert_eq!(a.replication_status(C).unwrap().streams.len(), 2);
    }
}

/// A change written over another version than the document has here is
/// journaled and recorded, and the document keeps its local value; the
/// stream goes on, and the record is there after a restart.
#[test]
fn a_change_over_another_version_is_a_conflict_that_is_recorded_and_kept() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = open_at(tmp.path(), engine, true);
        a.create_collection(C).unwrap();
        a.enable_replication(C, Admit::All).unwrap();
        let (_tb, b) = replica(engine);
        a.insert_document(C, json!({"_id": "k", "v": "first"}))
            .unwrap();
        assert_eq!(pull(&b, &a, "a"), [Outcome::Applied]);
        let first = version_of_doc(&a.get_document(C, "k").unwrap()).unwrap();

        // Both change it, neither having the other's change.
        a.partial_update_document(C, "k", json!({"v": "a's"}))
            .unwrap();
        b.partial_update_document(C, "k", json!({"v": "b's"}))
            .unwrap();
        b.insert_document(C, json!({"_id": "after", "v": 1}))
            .unwrap();
        let (at_a, at_b) = (
            version_of_doc(&a.get_document(C, "k").unwrap()).unwrap(),
            version_of_doc(&b.get_document(C, "k").unwrap()).unwrap(),
        );

        assert_eq!(
            pull(&a, &b, "b"),
            [Outcome::Same, Outcome::Conflict, Outcome::Applied],
            "the stream goes on past its conflict"
        );
        assert_eq!(
            pull(&b, &a, "a"),
            [Outcome::Conflict, Outcome::Same, Outcome::Same]
        );
        assert_eq!(a.get_document(C, "k").unwrap()["v"], "a's");
        assert_eq!(b.get_document(C, "k").unwrap()["v"], "b's");
        assert_eq!(
            a.get_document(C, "after").unwrap(),
            b.get_document(C, "after").unwrap()
        );

        let conflicts = a.replication_conflicts(C).unwrap();
        assert_eq!(
            conflicts,
            [Conflict {
                lseq: 3,
                id: "k".into(),
                change: at_b,
                base: Some(first),
                local: Some(at_a)
            }]
        );
        let conflicts = b.replication_conflicts(C).unwrap();
        assert_eq!(
            (conflicts.len(), conflicts[0].change, conflicts[0].local),
            (1, at_a, Some(at_b))
        );
        // Both journals hold both changes: a third replica is shown the same two.
        let held = |storage: &Storage| -> BTreeSet<(String, u64)> {
            all(storage)
                .iter()
                .map(|one| (one.change.origin.to_hex(), one.change.oseq))
                .collect()
        };
        assert_eq!(held(&a), held(&b));
        assert_eq!(a.replication_status(C).unwrap().conflicts, 1);
        // Offered again: the same change, and no second record.
        let again = a
            .apply_changes(C, None, b.changes_after(C, 0, 100).unwrap().changes)
            .unwrap();
        assert!(
            again
                .outcomes
                .iter()
                .all(|outcome| *outcome == Outcome::Same),
            "{:?}",
            again.outcomes
        );
        assert_eq!(a.replication_conflicts(C).unwrap().len(), 1);

        drop(a);
        let a = open_at(tmp.path(), engine, true);
        assert_eq!(a.replication_status(C).unwrap().conflicts, 1);
        assert_eq!(a.replication_conflicts(C).unwrap().len(), 1);
        assert_eq!(a.get_document(C, "k").unwrap()["v"], "a's");
    }
}

/// A document that was deleted stays deleted: a put of it that comes again
/// is the same change, a put written over a version from before the
/// deletion is a conflict, and a new document under its id is written over
/// the deletion, here and everywhere.
#[test]
fn a_deleted_document_is_not_brought_back() {
    for engine in engines() {
        let (_ta, a) = replica(engine);
        let (_tb, b) = replica(engine);
        let (_tc, c) = replica(engine);
        a.insert_document(C, json!({"_id": "d", "v": 1})).unwrap();
        pull(&b, &a, "a");
        pull(&c, &a, "a");
        a.delete_document(C, "d").unwrap();
        assert_eq!(pull(&b, &a, "a"), [Outcome::Applied]);
        assert!(matches!(
            b.get_document(C, "d"),
            Err(AppError::DocumentNotFound(_))
        ));
        assert_eq!(b.collection_doc_count(C).unwrap(), 0);
        let deleted = all(&a)[1].change.version();

        // The put again, from the journal's start.
        let again = b.apply_changes(C, None, all(&a)).unwrap();
        assert_eq!(again.outcomes, [Outcome::Same, Outcome::Same]);
        assert!(b.get_document(C, "d").is_err());

        // The third replica never took the deletion, and changes the document it still has.
        c.partial_update_document(C, "d", json!({"v": 2})).unwrap();
        assert_eq!(pull(&b, &c, "c"), [Outcome::Same, Outcome::Conflict]);
        assert!(
            b.get_document(C, "d").is_err(),
            "a change of the version before the deletion brings nothing back"
        );
        assert_eq!(b.replication_conflicts(C).unwrap()[0].local, Some(deleted));

        // A new document under the id, written at the second replica: over the deletion.
        let anew = b
            .insert_document(C, json!({"_id": "d", "v": "anew"}))
            .unwrap();
        let change = all(&b).pop().unwrap().change;
        assert_eq!((change.base, change.op), (Some(deleted), Op::Put));
        assert_eq!(
            pull(&a, &b, "b"),
            [
                Outcome::Same,
                Outcome::Same,
                Outcome::Conflict,
                Outcome::Applied
            ]
        );
        assert_eq!(a.get_document(C, "d").unwrap(), anew);
        assert_eq!(a.collection_doc_count(C).unwrap(), 1);
        // And deleted again there: its id keeps the last deletion.
        a.delete_document(C, "d").unwrap();
        assert_eq!(
            pull(&b, &a, "a"),
            [Outcome::Same, Outcome::Same, Outcome::Applied]
        );
        assert!(b.get_document(C, "d").is_err());
    }
}

fn offered(lseq: u64, change: &Change) -> Offered {
    Offered {
        lseq,
        change: change.clone(),
    }
}

fn put_of(
    key: &StreamKey,
    oseq: u64,
    prev: Hash,
    id: &str,
    base: Option<Version>,
    body: Value,
) -> Change {
    let mut doc = body;
    doc["_id"] = json!(id);
    doc["_origin"] = json!(key.origin().to_hex());
    doc["_oseq"] = json!(oseq);
    Change::signed(
        C,
        key,
        Draft {
            oseq,
            prev,
            op: Op::Put,
            id: id.to_string(),
            base,
            doc: Some(doc),
        },
    )
}

/// A change that is not its origin's next one stops the batch; one that
/// does not continue the history held here ends its stream, and what the
/// origin wrote twice is kept; a stream the collection does not admit is
/// not taken; a change that does not verify stops the batch before it.
#[test]
fn a_gap_stops_a_second_history_ends_its_stream_and_a_forged_change_is_not_taken() {
    for engine in engines() {
        let (_tb, b) = replica(engine);
        let key = StreamKey::generate().unwrap();
        let one = put_of(&key, 1, Hash::NONE, "x", None, json!({"v": 1}));
        let two = put_of(&key, 2, one.hash, "y", None, json!({"v": 2}));
        let three = put_of(&key, 3, two.hash, "z", None, json!({"v": 3}));

        // A gap: the first is taken, the third is not looked at further.
        let applied = b
            .apply_changes(
                C,
                Some("s"),
                vec![offered(1, &one), offered(3, &three), offered(2, &two)],
            )
            .unwrap();
        assert_eq!(
            (applied.outcomes, applied.checkpoint),
            (vec![Outcome::Applied], Some(1))
        );
        let stopped = applied.stopped.unwrap();
        assert_eq!(stopped.at, 1);
        assert!(
            stopped.why.starts_with("a gap: change 3 of stream")
                && stopped.why.ends_with("as far as 1"),
            "{}",
            stopped.why
        );
        assert!(b.get_document(C, "z").is_err());
        // In their order they are taken.
        let applied = b
            .apply_changes(C, Some("s"), vec![offered(2, &two), offered(3, &three)])
            .unwrap();
        assert_eq!(
            (applied.outcomes, applied.stopped, applied.checkpoint),
            (vec![Outcome::Applied; 2], None, Some(3))
        );

        // A change it does not verify stops the batch before it, with why.
        let four = put_of(&key, 4, three.hash, "w", None, json!({"v": 4}));
        let mut altered = four.clone();
        altered.doc.as_mut().unwrap()["v"] = json!(5);
        let other = StreamKey::generate().unwrap();
        let resigned = Change {
            sig: put_of(&other, 4, three.hash, "w", None, json!({"v": 4})).sig,
            ..four.clone()
        };
        let draft = |doc: Value| Draft {
            oseq: 4,
            prev: three.hash,
            op: Op::Put,
            id: "w".into(),
            base: None,
            doc: Some(doc),
        };
        let no_version = Change::signed(C, &key, draft(json!({"_id": "w", "v": 4})));
        let another_id = Change::signed(
            C,
            &key,
            draft(json!({"_id": "q", "_origin": key.origin().to_hex(), "_oseq": 4})),
        );
        let no_segment = put_of(&key, 4, three.hash, "a/b", None, json!({}));
        for (bad, why) in [
            (altered, "hash"),
            (resigned, "signature"),
            (no_version, "does not carry the change's version"),
            (another_id, "does not carry the change's id"),
            (no_segment, "path separator"),
        ] {
            let applied = b
                .apply_changes(C, Some("s"), vec![offered(4, &bad), offered(5, &four)])
                .unwrap();
            assert!(applied.outcomes.is_empty() && applied.checkpoint.is_none());
            let stopped = applied.stopped.unwrap();
            assert!(
                stopped.at == 0 && stopped.why.contains(why),
                "{}",
                stopped.why
            );
        }
        assert_eq!(
            b.replication_status(C).unwrap().journal,
            3,
            "nothing of them was written"
        );

        // A second history: another change under a number that was taken.
        let two_again = put_of(&key, 2, one.hash, "y", None, json!({"v": "another"}));
        let applied = b
            .apply_changes(C, None, vec![offered(9, &two_again), offered(10, &four)])
            .unwrap();
        assert_eq!(
            applied.outcomes,
            [Outcome::Forked, Outcome::Forked],
            "and its stream is followed no further"
        );
        let status = b.replication_status(C).unwrap();
        assert_eq!(
            (
                status.journal,
                status.streams[0].oseq,
                status.streams[0].forked
            ),
            (3, 3, true)
        );
        assert_eq!(
            b.get_document(C, "y").unwrap()["v"],
            2,
            "the history held here is as it was"
        );
        assert!(b.get_document(C, "w").is_err());

        // The same by the next number: it names another change before it.
        let (_td, d) = replica(engine);
        d.apply_changes(C, None, vec![offered(1, &one)]).unwrap();
        let two_elsewhere = put_of(&key, 2, Hash([9; 32]), "y", None, json!({"v": 2}));
        assert_eq!(
            d.apply_changes(C, None, vec![offered(2, &two_elsewhere)])
                .unwrap()
                .outcomes,
            [Outcome::Forked]
        );
        assert_eq!(
            d.apply_changes(C, None, vec![offered(2, &two)])
                .unwrap()
                .outcomes,
            [Outcome::Forked]
        );
        // The fork is there after a restart.
        let dir = _td.path().to_path_buf();
        drop(d);
        let d = open_at(&dir, engine, true);
        assert!(d.replication_status(C).unwrap().streams[0].forked);

        // A collection that admits listed streams takes those, and its own.
        let (_te, e) = replica(engine);
        let admitted = StreamKey::generate().unwrap();
        e.enable_replication(C, Admit::Listed(BTreeSet::from([admitted.origin()])))
            .unwrap();
        let theirs = put_of(&admitted, 1, Hash::NONE, "t", None, json!({}));
        let applied = e
            .apply_changes(C, Some("s"), vec![offered(1, &one), offered(2, &theirs)])
            .unwrap();
        assert_eq!(
            (applied.outcomes, applied.checkpoint),
            (vec![Outcome::Unadmitted, Outcome::Applied], Some(2))
        );
        assert!(e.get_document(C, "x").is_err() && e.get_document(C, "t").is_ok());
        e.insert_document(C, json!({"_id": "own"})).unwrap();
        assert_eq!(
            e.replication_status(C).unwrap().journal,
            2,
            "the unadmitted change is in no journal"
        );
        // The rule is the stored one after a restart.
        let dir = _te.path().to_path_buf();
        drop(e);
        let e = open_at(&dir, engine, true);
        assert_eq!(
            e.replication_status(C).unwrap().admit,
            Admit::Listed(BTreeSet::from([admitted.origin()]))
        );
        assert_eq!(
            e.apply_changes(C, None, vec![offered(1, &one)])
                .unwrap()
                .outcomes,
            [Outcome::Unadmitted]
        );
    }
}

/// A database that is opened again holds its journal, its streams' heads
/// and its key: the feed is the one it was, its next change continues its
/// stream, and a replica that read it before reads on. Without
/// `--replication` a replicated collection takes no write, since one that
/// bypassed the journal is a change no other replica ever sees; it is read
/// as before, and another collection is written as before.
#[test]
fn a_database_that_is_opened_again_goes_on_where_its_journal_ended() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (_tb, b) = replica(engine);
        let (origin, feed) = {
            let a = open_at(tmp.path(), engine, true);
            a.create_collection(C).unwrap();
            a.create_collection("plain").unwrap();
            a.enable_replication(C, Admit::All).unwrap();
            write_a_mix(&a);
            pull(&b, &a, "a");
            (a.replication_status(C).unwrap().origin, all(&a))
        };

        let a = open_at(tmp.path(), engine, true);
        let status = a.replication_status(C).unwrap();
        assert_eq!(
            (status.origin, status.journal, status.synced),
            (origin, 12, 12)
        );
        assert_eq!(all(&a), feed);
        a.insert_document(C, json!({"_id": "later"})).unwrap();
        let last = all(&a).pop().unwrap().change;
        assert_eq!(
            (last.oseq, last.prev, last.verify(C)),
            (13, feed[11].change.hash, Ok(()))
        );
        assert_eq!(pull(&b, &a, "a"), [Outcome::Applied]);
        assert_eq!(docs(&b), docs(&a));
        drop(a);

        let a = open_at(tmp.path(), engine, false);
        assert_eq!(a.replication.names(), [C]);
        for refused in [
            a.insert_document(C, json!({"n": 1})).err(),
            a.replace_document(C, "later", json!({"n": 1})).err(),
            a.partial_update_document(C, "later", json!({"n": 1})).err(),
            a.delete_document(C, "later").err(),
            a.bulk_insert_documents(C, vec![json!({"n": 1})]).err(),
            a.delete_by_query(C, &parse_filter(&json!({"_id": "later"})).unwrap())
                .err(),
            a.update_by_query(
                C,
                &parse_filter(&json!({"_id": "later"})).unwrap(),
                &json!({"$set": {"n": 1}}),
            )
            .err(),
            a.changes_after(C, 0, 10).err(),
            a.apply_changes(C, None, Vec::new()).err(),
            a.replication_status(C).err(),
            a.enable_replication("plain", Admit::All).err(),
        ] {
            assert!(
                matches!(refused, Some(AppError::ReplicationOff)),
                "{refused:?}"
            );
        }
        assert_eq!(a.get_document(C, "later").unwrap()["_oseq"], 13);
        assert_eq!(docs(&a).len(), docs(&b).len());
        a.insert_document("plain", json!({"n": 1})).unwrap();
    }
}

/// Replication is enabled on a collection that is empty and has no TTL
/// policy, and a replicated collection takes none; a collection that is
/// dropped takes its journal and its key with it.
#[test]
fn replication_is_enabled_on_an_empty_collection_and_goes_with_it() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = open_at(tmp.path(), engine, true);
        assert!(matches!(
            storage.enable_replication(C, Admit::All),
            Err(AppError::CollectionNotFound(_))
        ));
        storage.create_collection(C).unwrap();
        assert!(matches!(
            storage.replication_status(C),
            Err(AppError::NotReplicated(_))
        ));
        storage.insert_document(C, json!({"_id": "there"})).unwrap();
        let refused = storage.enable_replication(C, Admit::All).unwrap_err();
        assert!(
            matches!(&refused, AppError::InvalidReplication(why) if why.contains("holds documents")),
            "{refused}"
        );
        storage.delete_document(C, "there").unwrap();
        storage.set_ttl(C, 7, "_created_at").unwrap();
        let refused = storage.enable_replication(C, Admit::All).unwrap_err();
        assert!(
            matches!(&refused, AppError::InvalidReplication(why) if why.contains("TTL")),
            "{refused}"
        );
        storage.delete_ttl(C).unwrap();

        let first = storage.enable_replication(C, Admit::All).unwrap();
        assert_eq!(
            (first.journal, first.streams.len(), first.admit.clone()),
            (0, 0, Admit::All)
        );
        let refused = storage.set_ttl(C, 7, "_created_at").unwrap_err();
        assert!(
            matches!(&refused, AppError::InvalidReplication(why) if why.contains("is replicated")),
            "{refused}"
        );
        storage.insert_document(C, json!({"_id": "one"})).unwrap();
        // Enabled again: the stream is the one it was.
        let again = storage.enable_replication(C, Admit::All).unwrap();
        assert_eq!((again.origin, again.journal), (first.origin, 1));

        storage.drop_collection(C).unwrap();
        assert!(storage.replication.names().is_empty());
        storage.create_collection(C).unwrap();
        assert!(matches!(
            storage.replication_status(C),
            Err(AppError::NotReplicated(_))
        ));
        let anew = storage.enable_replication(C, Admit::All).unwrap();
        assert_ne!(
            anew.origin, first.origin,
            "a collection made again has a stream of its own"
        );
        assert_eq!(
            (anew.journal, all(&storage).len()),
            (0, 0),
            "and nothing of the journal that went"
        );
        drop(storage);
        // Opened again, the journal is read from the disk: nothing of the
        // collection that was dropped is in it.
        let storage = open_at(tmp.path(), engine, true);
        let status = storage.replication_status(C).unwrap();
        assert_eq!(
            (status.origin, status.journal, status.streams.len()),
            (anew.origin, 0, 0)
        );
        storage.insert_document(C, json!({"_id": "two"})).unwrap();
        let changes = all(&storage);
        assert_eq!(
            (
                changes.len(),
                changes[0].change.oseq,
                changes[0].change.origin
            ),
            (1, 1, anew.origin)
        );
    }
}

/// Writers at once: the journal's order is the order of the commits, and
/// the stream is one chain whatever the writers' order was.
#[test]
fn writers_at_once_make_one_chain_in_the_order_of_their_commits() {
    for engine in engines() {
        let (_tmp, storage) = replica(engine);
        let storage = std::sync::Arc::new(storage);
        let writers: Vec<_> = (0..8)
            .map(|writer| {
                let storage = storage.clone();
                std::thread::spawn(move || {
                    for n in 0..25 {
                        storage
                            .insert_document(C, json!({"_id": format!("w{writer}-{n}"), "n": n}))
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let changes = all(&storage);
        assert_eq!(changes.len(), 200);
        let mut prev = Hash::NONE;
        for (at, one) in changes.iter().enumerate() {
            assert_eq!(
                (one.lseq, one.change.oseq, one.change.prev),
                (at as u64 + 1, at as u64 + 1, prev)
            );
            assert_eq!(one.change.verify(C), Ok(()));
            prev = one.change.hash;
        }
        // And another replica takes them to the same 200 documents.
        let (_tb, b) = replica(engine);
        assert_eq!(pull(&b, &storage, "a").len(), 200);
        assert_eq!(docs(&b), docs(&storage));
    }
}
