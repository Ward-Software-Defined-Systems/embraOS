//! The journal and the apply, on both engines.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::engine::backend::StorageBackend;
use crate::engine::storage::{MemoryConfig, Storage};
use crate::error::AppError;
use crate::query::aggregate::{AggregateRequest, execute_aggregate};
use crate::query::executor::execute_query;
use crate::query::filter::parse_filter;
use crate::query::parser::ParsedQuery;

use super::apply::{Applied, Outcome, Read};
use super::change::{Change, Draft, Hash, JournalId, Op, Origin, StreamKey, Version};
use super::journal::{Offered, mark_key, version_of_doc};
use super::seal::{ASIDE_CHANGES, STATEMENT_MAX, Seal, SealedHead, digest_of};
use super::{Admit, Conflict, Fork, Head, STREAMS_MAX, StreamHead, Why};

const C: &str = "ledger";

/// The engines this build has.
fn engines() -> Vec<&'static str> {
    let mut engines = Vec::new();
    if cfg!(feature = "fjall") {
        engines.push("fjall");
    }
    if cfg!(feature = "rocksdb") {
        engines.push("rocksdb");
    }
    engines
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
    storage
        .enable_replication(C, Admit::All, None, None)
        .unwrap();
    (tmp, storage)
}

fn all(storage: &Storage) -> Vec<Offered> {
    let mut out = Vec::new();
    loop {
        let after = out.last().map_or(0, |one: &Offered| one.lseq);
        let page = storage.changes_after(C, after, 3).unwrap();
        if page.changes.is_empty() {
            // A seal leaves the places of what it set aside unused.
            if page.sealed.is_none() {
                assert_eq!(
                    page.head, after,
                    "the feed ends at the journal's last place on the disk"
                );
            }
            assert!(page.head >= after);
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

/// While the disk is nearly full another database's changes are refused, and
/// so are this one's own. The place the other journal is read to stays where
/// it was, so that they are taken from there once there is room.
#[test]
fn changes_that_find_no_room_are_taken_once_there_is_some() {
    for engine in engines() {
        let ((_a_dir, a), (_b_dir, b)) = (replica(engine), replica(engine));
        a.insert_document(C, json!({"_id": "x", "kind": "note"}))
            .unwrap();
        b.set_min_free(u64::MAX);
        let page = a.changes_after(C, 0, 4).unwrap().changes;
        for refused in [
            b.apply_changes(C, Some("a"), page).err(),
            b.insert_document(C, json!({"kind": "note"})).err(),
        ] {
            assert!(
                matches!(refused, Some(AppError::InsufficientStorage { .. })),
                "{engine}: {refused:?}"
            );
        }
        assert!(b.replication_status(C).unwrap().pulls.is_empty());
        // What it is asked to be and is already, it goes on being.
        b.enable_replication(C, Admit::All, None, None).unwrap();

        b.set_min_free(0);
        assert_eq!(pull(&b, &a, "a"), [Outcome::Applied], "{engine}");
        assert_eq!(by_kind(&b, "note"), ["x"], "{engine}");
    }
}

/// A source with nothing new is read on while the disk is nearly full: a
/// page without a change adds nothing, and refused, it stood on the source's
/// link as if the source had not answered. A page is held to its own size,
/// as a batch of a client's is.
#[test]
fn a_page_that_brings_nothing_asks_for_no_room() {
    for engine in engines() {
        let ((_a_dir, a), (_b_dir, b)) = (replica(engine), replica(engine));
        let free = |bytes: u64| *b.free_in_a_test.lock() = Some(bytes);
        const FLOOR: u64 = 256 << 20;
        b.set_min_free(FLOOR);
        let page = || a.changes_after(C, 0, 4).unwrap().changes;
        let read = |head: u64, offered| {
            let of = Read {
                source: "a",
                after: 0,
                head,
                journal_id: a.replication_status(C).unwrap().journal_id,
                own: None,
            };
            b.apply_read(C, of, offered)
        };
        let no_room = |refused: Result<Applied, AppError>| {
            matches!(refused, Err(AppError::InsufficientStorage { .. }))
        };

        free(FLOOR - 1);
        assert_eq!(read(0, page()).unwrap().outcomes, [], "{engine}");
        a.insert_document(C, json!({"_id": "x", "text": "t".repeat(1 << 20)}))
            .unwrap();
        assert!(no_room(read(1, page())), "{engine}: below the floor");
        free(FLOOR + (1 << 20));
        assert!(no_room(read(1, page())), "{engine}: it does not fit");
        free(FLOOR + (3 << 20));
        assert_eq!(
            read(1, page()).unwrap().outcomes,
            [Outcome::Applied],
            "{engine}"
        );
    }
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
        a.enable_replication(C, Admit::All, None, None).unwrap();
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
                local: Some(at_a),
                why: Why::Version,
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
        // Ids a client of this database could not give. The longest is over
        // what an engine takes for a key.
        let of_id = |id: &str| put_of(&key, 4, three.hash, id, None, json!({}));
        let (long, longer, inner) = (
            of_id(&"i".repeat(513)),
            of_id(&"i".repeat(70_000)),
            of_id("_schema"),
        );
        for (bad, why) in [
            (altered, "hash"),
            (resigned, "signature"),
            (no_version, "does not carry the change's version"),
            (another_id, "does not carry the change's id"),
            (no_segment, "path separator"),
            (long, "maximum length"),
            (longer, "maximum length"),
            (inner, "underscore"),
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
        e.enable_replication(
            C,
            Admit::Listed(BTreeSet::from([admitted.origin()])),
            None,
            None,
        )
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

/// What is kept of a second history is the change's number, its hash and
/// its origin's signature, however large the change: a head is read with
/// every look at its stream, and every head when the database opens. A head
/// that an earlier version stored with the whole change reads as well.
#[test]
fn a_second_history_is_kept_by_its_hash_and_its_signature() {
    for engine in engines() {
        let (tmp, b) = replica(engine);
        let key = StreamKey::generate().unwrap();
        let one = put_of(&key, 1, Hash::NONE, "x", None, json!({"v": 1}));
        let large = json!({"v": "w".repeat(1 << 20)});
        let again = put_of(&key, 1, Hash::NONE, "x", None, large);
        b.apply_changes(C, None, vec![offered(1, &one), offered(2, &again)])
            .unwrap();
        let head = |b: &Storage| {
            let partition = b.replicated(C).unwrap().partition.clone();
            b.engine
                .get(&partition, &mark_key(&key.origin()))
                .unwrap()
                .unwrap()
        };
        let stored = head(&b);
        assert!(stored.len() < 1_024, "{} bytes", stored.len());
        let kept = serde_json::from_slice::<Head>(&stored)
            .unwrap()
            .fork
            .unwrap();
        assert_eq!(kept, Fork::of(&again));
        // A version that kept the whole change here reads it as one.
        #[derive(serde::Deserialize)]
        struct Earlier {
            fork: Option<Box<Change>>,
        }
        let theirs = serde_json::from_slice::<Earlier>(&stored).unwrap().fork;
        let theirs = theirs.unwrap();
        assert_eq!(
            (theirs.version(), theirs.hash, theirs.doc),
            (again.version(), again.hash, None)
        );
        aws_lc_rs::signature::UnparsedPublicKey::new(
            &aws_lc_rs::signature::ED25519,
            key.origin().0,
        )
        .verify(&kept.hash.0, &kept.sig.0)
        .expect("its origin signed it");

        // As it was stored before: the change whole.
        let earlier = json!({"oseq": 1, "hash": one.hash, "fork": again});
        let mut batch = b.write_batch();
        batch
            .insert(
                &b.replicated(C).unwrap().partition,
                &mark_key(&key.origin()),
                &serde_json::to_vec(&earlier).unwrap(),
            )
            .unwrap();
        b.commit_batch(batch).unwrap();
        b.sync().unwrap();
        drop(b);
        let b = open_at(tmp.path(), engine, true);
        assert!(b.replication_status(C).unwrap().streams[0].forked);
        let two = put_of(&key, 2, one.hash, "y", None, json!({"v": 2}));
        let applied = b.apply_changes(C, None, vec![offered(3, &two)]).unwrap();
        assert_eq!(
            applied.outcomes,
            [Outcome::Forked],
            "the stream stays ended"
        );
        assert_eq!(
            serde_json::from_slice::<Head>(&head(&b)).unwrap().fork,
            Some(Fork::of(&again))
        );
    }
}

/// A collection may be given its largest document. A larger one is refused
/// where it is written; one another replica wrote is journaled, since its
/// stream goes on, and left out of the documents, so that no query reads
/// it. The bound was fixed when the collection was enabled.
#[test]
fn a_collections_largest_document_is_held_to_on_every_replica() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let b = open_at(tmp.path(), engine, true);
        b.create_collection(C).unwrap();
        let enable = |append_only, max| b.enable_replication(C, Admit::All, append_only, max);
        assert!(matches!(
            enable(None, Some(0)),
            Err(AppError::InvalidReplication(_))
        ));
        assert_eq!(enable(None, Some(400)).unwrap().document_max, Some(400));
        assert_eq!(enable(None, None).unwrap().document_max, Some(400));
        assert!(matches!(
            enable(None, Some(500)),
            Err(AppError::InvalidReplication(_))
        ));

        let refused = b
            .insert_document(C, json!({"v": "w".repeat(400)}))
            .unwrap_err();
        assert!(
            matches!(&refused, AppError::InvalidDocument(why) if why.contains("takes 400 at most")),
            "{refused}"
        );
        assert_eq!(b.replication_status(C).unwrap().journal, 0);
        b.insert_document(C, json!({"_id": "own", "v": 1})).unwrap();

        let key = StreamKey::generate().unwrap();
        let large = json!({"v": "w".repeat(400)});
        let one = put_of(&key, 1, Hash::NONE, "x", None, large);
        let two = put_of(&key, 2, one.hash, "y", None, json!({"v": 2}));
        let applied = b
            .apply_changes(C, None, vec![offered(1, &one), offered(2, &two)])
            .unwrap();
        assert_eq!(applied.outcomes, [Outcome::Conflict, Outcome::Applied]);
        let ids: Vec<String> = docs(&b)
            .iter()
            .map(|doc| doc["_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["own", "y"]);
        let conflicts: Vec<Conflict> = b.replication_conflicts(C).unwrap();
        assert_eq!(
            conflicts
                .iter()
                .map(|one| (one.id.as_str(), one.why))
                .collect::<Vec<_>>(),
            [("x", Why::Size)]
        );
        // The bound is the stored one after a restart.
        drop(b);
        let b = open_at(tmp.path(), engine, true);
        assert_eq!(b.replication_status(C).unwrap().document_max, Some(400));
        assert!(b.insert_document(C, json!({"v": "w".repeat(400)})).is_err());
    }
}

/// A document over its collection's size is refused by every way of writing
/// one, and is as it was. A bulk insert names it and writes the others.
#[test]
fn a_document_over_its_collections_size_is_refused_by_every_way_of_writing_it() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let b = open_at(tmp.path(), engine, true);
        b.create_collection(C).unwrap();
        b.enable_replication(C, Admit::All, None, Some(400))
            .unwrap();
        let large = || json!({"v": "w".repeat(400)});
        let (inserted, errors) = b
            .bulk_insert_documents(C, vec![json!({"_id": "a"}), large(), json!({"_id": "c"})])
            .unwrap();
        assert_eq!((inserted, errors.len()), (2, 1));
        assert!(
            errors[0].starts_with("Document 1: the document is")
                && errors[0].ends_with("takes 400 at most"),
            "{errors:?}"
        );
        let held = docs(&b);
        let every = parse_filter(&json!({})).unwrap();
        for refused in [
            b.insert_document(C, large()).err(),
            b.replace_document(C, "a", large()).err(),
            b.partial_update_document(C, "a", large()).err(),
            b.update_by_query(C, &every, &json!({"$set": large()}))
                .err(),
        ] {
            assert!(
                matches!(&refused, Some(AppError::InvalidDocument(why)) if why.contains("takes 400 at most")),
                "{refused:?}"
            );
        }
        assert_eq!(docs(&b), held);
        assert_eq!(b.replication_status(C).unwrap().journal, 2);
    }
}

/// A collection has places for so many streams. A stream that has one keeps
/// it, this replica's own is always taken, and a change of a further one is
/// passed by: the reading goes on behind it.
#[test]
fn a_collection_admits_no_more_streams_than_it_has_places_for() {
    for engine in engines() {
        let (tmp, b) = replica(engine);
        let first = StreamKey::generate().unwrap();
        let one = put_of(&first, 1, Hash::NONE, "first", None, json!({}));
        let mut feed = vec![offered(1, &one)];
        for n in 2..STREAMS_MAX as u64 + 6 {
            let key = StreamKey::generate().unwrap();
            let change = put_of(&key, 1, Hash::NONE, &format!("s{n}"), None, json!({}));
            feed.push(offered(n, &change));
        }
        let mut outcomes = Vec::new();
        for page in feed.chunks(600) {
            let applied = b.apply_changes(C, Some("peer"), page.to_vec()).unwrap();
            outcomes.extend(applied.outcomes);
        }
        let (taken, passed) = outcomes.split_at(STREAMS_MAX);
        assert!(taken.iter().all(|outcome| *outcome == Outcome::Applied));
        assert_eq!(passed, [Outcome::Unadmitted; 5]);
        // The same after a restart.
        drop(b);
        let b = open_at(tmp.path(), engine, true);
        b.insert_document(C, json!({"_id": "own"})).unwrap();
        let two = put_of(&first, 2, one.hash, "second", None, json!({}));
        let further = StreamKey::generate().unwrap();
        let further = put_of(&further, 1, Hash::NONE, "further", None, json!({}));
        let page = vec![offered(9_000, &further), offered(9_001, &two)];
        let applied = b.apply_changes(C, Some("peer"), page).unwrap();
        assert_eq!(applied.outcomes, [Outcome::Unadmitted, Outcome::Applied]);
        assert_eq!(applied.checkpoint, Some(9_001));
        let status = b.replication_status(C).unwrap();
        assert_eq!(status.streams.len(), STREAMS_MAX + 1);
    }
}

/// A replica that holds every change a seal names, and much that lies past
/// it: a stranger's changes, a member's last record, one of another that was
/// journaled and applied nowhere, and a late one of its own.
struct PastASeal {
    dir: tempfile::TempDir,
    b: Storage,
    own: Origin,
    /// How many the stranger wrote.
    strangers: u64,
    /// The peer's journal it read, and the documents before the seal.
    feed: Vec<Change>,
    before: Vec<Value>,
    heads: std::collections::BTreeMap<Origin, SealedHead>,
}

fn past_a_seal(engine: &str) -> PastASeal {
    let dir = tempfile::TempDir::new().unwrap();
    let b = open_at(dir.path(), engine, true);
    b.create_collection(C).unwrap();
    let own = b
        .enable_replication(C, Admit::All, Some(true), None)
        .unwrap()
        .origin;
    b.create_index(C, "by_kind", &["kind".to_string()]).unwrap();
    let (member, stranger, another) = (
        StreamKey::generate().unwrap(),
        StreamKey::generate().unwrap(),
        StreamKey::generate().unwrap(),
    );
    let record = |key: &StreamKey, oseq: u64, prev: Hash, kind: &str| {
        let id = format!("{}.r{oseq}", key.origin().to_hex());
        put_of(key, oseq, prev, &id, None, json!({"kind": kind}))
    };
    let strangers = 2 * ASIDE_CHANGES as u64 + 300;
    let (mut feed, mut members, mut prev): (Vec<Change>, Vec<Change>, Hash) =
        (Vec::new(), Vec::new(), Hash::NONE);
    for n in 1..=strangers {
        let change = record(&stranger, n, prev, "noise");
        prev = change.hash;
        feed.push(change);
        if n % 1_000 == 0 || n == strangers {
            let before = members.last().map_or(Hash::NONE, |last| last.hash);
            let change = record(&member, members.len() as u64 + 1, before, "note");
            members.push(change.clone());
            feed.push(change);
        }
    }
    feed.push(put_of(
        &another,
        1,
        Hash::NONE,
        "misplaced",
        None,
        json!({}),
    ));
    assert_eq!(members.len(), 3);
    b.insert_document(C, json!({"kind": "note"})).unwrap();
    read_the_feed(&b, &feed);
    let own_head = head_of(&b, own);
    b.insert_document(C, json!({"kind": "late"})).unwrap();
    let before = docs(&b);
    assert_eq!(before.len() as u64, strangers + 5);
    // The seal names a member's first two records and this replica's first.
    let heads = [
        (own, sealed_head(own_head)),
        (
            member.origin(),
            SealedHead {
                oseq: 2,
                hash: members[1].hash,
            },
        ),
    ]
    .into();
    PastASeal {
        dir,
        b,
        own,
        strangers,
        feed,
        before,
        heads,
    }
}

fn read_the_feed(b: &Storage, feed: &[Change]) {
    for (at, page) in feed.chunks(900).enumerate() {
        let page = page.iter().zip(at as u64 * 900 + 1..);
        let page = page.map(|(change, lseq)| offered(lseq, change)).collect();
        assert_eq!(
            b.apply_changes(C, Some("peer"), page).unwrap().stopped,
            None
        );
    }
}

/// The seal at `heads` waits at `b`, and nothing was done for it yet.
fn waits_for(
    b: &Storage,
    heads: &std::collections::BTreeMap<Origin, SealedHead>,
    statement: &Value,
) {
    let seal = Seal {
        digest: digest_of(C, heads, statement),
        heads: heads.clone(),
        statement: statement.clone(),
        sealed_at: String::new(),
    };
    let replicated = b.replicated(C).unwrap();
    let mut state = replicated.state.lock();
    let mut batch = b.write_batch();
    b.stage_stored(&mut batch, &replicated, &state, |stored| {
        stored.sealing = Some(seal.clone())
    })
    .unwrap();
    b.commit_batch(batch).unwrap();
    state.sealing = Some(seal);
}

/// What others wrote past a seal is set aside in pieces, however much it
/// is. A stop between a piece and the seal leaves a collection that waits
/// for its seal, and the next start seals it as it would have been. A thaw
/// there finds this replica's own changes where they were, and reads the
/// others' again.
#[test]
fn what_others_wrote_past_a_seal_is_set_aside_in_pieces() {
    #[derive(Clone, Copy, PartialEq)]
    enum Goes {
        On,
        Again,
        Thawed,
    }
    let statement = json!("the end");
    for (engine, goes) in engines()
        .into_iter()
        .flat_map(|engine| [Goes::On, Goes::Again, Goes::Thawed].map(|goes| (engine, goes)))
    {
        let PastASeal {
            dir,
            b,
            own,
            strangers,
            feed,
            before,
            heads,
        } = past_a_seal(engine);
        waits_for(&b, &heads, &statement);
        let b = if goes == Goes::On {
            assert_eq!(b.complete_seal(C).unwrap(), Some(3), "in so many pieces");
            b
        } else {
            // The machine stops before the seal is there.
            let replicated = b.replicated(C).unwrap();
            assert_eq!(b.set_aside_the_others(&replicated).unwrap(), 3);
            b.sync().unwrap();
            drop(replicated);
            drop(b);
            let b = open_at(dir.path(), engine, true);
            let status = b.replication_status(C).unwrap();
            assert!(status.sealing.is_some() && status.sealed.is_none());
            assert_eq!(status.discarded, strangers + 2);
            let mut told: Vec<_> = status.streams.iter().map(|one| one.oseq).collect();
            told.sort_unstable();
            assert_eq!(told, [2, 2], "its own two changes, and the member's two");
            assert_eq!(status.conflicts, 0);
            assert!(by_kind(&b, "noise").is_empty());
            assert_eq!((docs(&b).len(), by_kind(&b, "late").len()), (4, 1));
            if goes == Goes::Thawed {
                b.thaw_replication(C).unwrap();
                read_the_feed(&b, &feed);
                assert_eq!(docs(&b), before, "everything is there again");
                assert_eq!(b.replication_status(C).unwrap().conflicts, 1);
                b.seal_replication(C, heads, statement.clone()).unwrap();
            } else {
                b.complete_waiting_seals();
            }
            b
        };
        let status = b.replication_status(C).unwrap();
        assert!(status.sealed.is_some() && status.sealing.is_none());
        assert_eq!((docs(&b).len(), by_kind(&b, "note").len()), (3, 3));
        let set_aside = b.replication_discarded(C).unwrap();
        let late = set_aside.iter().filter(|one| one.change.origin == own);
        assert_eq!(late.count(), 1);
        assert_eq!(status.discarded, set_aside.len() as u64);
    }
}

/// What an index has no entry for is counted from the collection's documents
/// and the index of one instant, also while changes are set aside and read
/// again. Every document here has the field.
#[test]
fn an_index_finds_no_document_without_its_field_while_changes_come_and_go() {
    for engine in engines() {
        let PastASeal {
            dir: _dir,
            b,
            feed,
            heads,
            ..
        } = past_a_seal(engine);
        waits_for(&b, &heads, &json!("the end"));
        let kinds = AggregateRequest {
            pipeline: vec![json!({"$group": {"_id": "kind", "n": {"$count": {}}}})],
        };
        std::thread::scope(|scope| {
            let changes = scope.spawn(|| {
                let replicated = b.replicated(C).unwrap();
                b.set_aside_the_others(&replicated).unwrap();
                b.thaw_replication(C).unwrap();
                read_the_feed(&b, &feed);
                b.seal_replication(C, heads, json!("the end")).unwrap();
            });
            while !changes.is_finished() {
                let result = execute_aggregate(&b, C, &kinds).unwrap();
                let by = result.scan_strategy.as_deref();
                assert_eq!(by, Some("index_only_aggregate"));
                let without = result.docs.iter().find(|group| group["_id"].is_null());
                assert_eq!(without, None, "{engine}");
            }
        });
    }
}

/// The same between a commit and its count: a group by an index waits for a
/// change that is being applied.
#[test]
fn a_group_by_an_index_waits_for_a_change_that_is_being_applied() {
    for engine in engines() {
        let ((_a_dir, a), (_b_dir, b)) = (replica(engine), replica(engine));
        b.create_index(C, "by_kind", &["kind".to_string()]).unwrap();
        for id in ["x", "y"] {
            a.insert_document(C, json!({"_id": id, "kind": "note"}))
                .unwrap();
        }
        pull(&b, &a, "a");
        a.delete_document(C, "x").unwrap();
        let page = a.changes_after(C, 2, 4).unwrap().changes;
        let kinds = AggregateRequest {
            pipeline: vec![json!({"$group": {"_id": "kind", "n": {"$count": {}}}})],
        };
        let mut groups = Vec::new();
        b.scan_accelerator.before_a_hook.between(
            || drop(b.apply_changes(C, Some("a"), page).unwrap()),
            || groups = execute_aggregate(&b, C, &kinds).unwrap().docs,
        );
        assert_eq!(groups, [json!({"_id": "note", "n": 1})], "{engine}");
    }
}

/// A change that is applied reaches the scan accelerator before the next
/// write of its document does.
#[test]
fn the_accelerator_is_told_of_an_applied_change_before_the_next_write() {
    for engine in engines() {
        let ((_a_dir, a), (_b_dir, b)) = (replica(engine), replica(engine));
        let accelerator = &b.scan_accelerator;
        accelerator.configure_fields(vec!["n".into()]);
        accelerator.set_ready(true);
        a.insert_document(C, json!({"_id": "x", "n": 1})).unwrap();
        let page = a.changes_after(C, 0, 4).unwrap().changes;
        accelerator.before_a_hook.between(
            || drop(b.apply_changes(C, Some("a"), page).unwrap()),
            || drop(b.replace_document(C, "x", json!({"n": 2})).unwrap()),
        );
        let held = accelerator.count_by_field(C, "n", None);
        assert_eq!(held, Some(vec![("n2".to_string(), 1)]), "{engine}");
    }
}

/// Every page a reader applies while a seal waits may complete it, and so
/// may the call that asks for it: one thread at a time does. Two that read
/// the same piece both set it aside: it was counted twice, and a stream was
/// told further than it is held.
#[test]
fn a_seal_is_completed_by_one_thread_at_a_time() {
    for engine in engines() {
        let PastASeal {
            dir,
            b,
            strangers,
            heads,
            ..
        } = past_a_seal(engine);
        waits_for(&b, &heads, &json!("the end"));
        let at_once = std::sync::Barrier::new(6);
        let sealed: usize = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        at_once.wait();
                        usize::from(b.complete_seal(C).unwrap().is_some())
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .sum()
        });
        assert_eq!(sealed, 1);
        let is_as_sealed = |b: &Storage| {
            let status = b.replication_status(C).unwrap();
            assert_eq!((status.discarded, status.streams.len()), (strangers + 3, 2));
            assert!(
                status
                    .streams
                    .iter()
                    .all(|one| one.oseq == heads[&one.origin].oseq)
            );
        };
        is_as_sealed(&b);
        drop(b);
        is_as_sealed(&open_at(dir.path(), engine, true));
    }
}

/// A piece is held to its bytes too: large changes are set aside a few at a
/// time.
#[test]
fn a_piece_that_is_set_aside_is_held_to_its_bytes() {
    let (_tmp, b) = replica(engines()[0]);
    let key = StreamKey::generate().unwrap();
    let mut prev = Hash::NONE;
    for n in 1..=6 {
        let change = put_of(
            &key,
            n,
            prev,
            &format!("large{n}"),
            None,
            json!({"v": "w".repeat(5 << 20)}),
        );
        prev = change.hash;
        b.apply_changes(C, Some("peer"), vec![offered(n, &change)])
            .unwrap();
    }
    let replicated = b.replicated(C).unwrap();
    let own = replicated.origin();
    let piece = b
        .newest_past(&replicated, &Default::default(), &own, u64::MAX)
        .unwrap();
    assert_eq!(
        piece.iter().map(|one| one.lseq).collect::<Vec<_>>(),
        [6, 5, 4, 3]
    );
}

/// One writer that fills the places a collection has for streams keeps no
/// other replica's out: the stream a peer says is its own is taken from it
/// beyond them, one from each, and so are the ones a waiting seal names and
/// the ones the collection's rule lists.
#[test]
fn one_writer_that_fills_the_places_keeps_no_other_replica_out() {
    let first_of = |key: &StreamKey, id: &str| put_of(key, 1, Hash::NONE, id, None, json!({}));
    for engine in engines() {
        let (_tmp, b) = replica(engine);
        let many: Vec<Offered> = (1..=STREAMS_MAX as u64)
            .map(|n| {
                offered(
                    n,
                    &first_of(&StreamKey::generate().unwrap(), &format!("s{n}")),
                )
            })
            .collect();
        for page in many.chunks(1_000) {
            b.apply_changes(C, Some("stranger"), page.to_vec()).unwrap();
        }
        assert_eq!(b.replication_status(C).unwrap().streams.len(), STREAMS_MAX);
        let [member, relayed, after_a_copy, sealed, listed] =
            std::array::from_fn(|_| StreamKey::generate().unwrap());
        let journal_id = JournalId([7; 16]);
        let read = |source: &'static str, after: u64, own: &StreamKey, changes: Vec<Offered>| {
            let read = Read {
                source,
                after,
                journal_id,
                head: 9,
                own: Some(own.origin()),
            };
            b.apply_read(C, read, changes).unwrap().outcomes
        };
        // A member's journal: a stream it passes on, and its own.
        let page = vec![
            offered(1, &first_of(&relayed, "relayed")),
            offered(2, &first_of(&member, "member")),
        ];
        assert_eq!(
            read("member", 0, &member, page),
            [Outcome::Unadmitted, Outcome::Applied]
        );
        // It is held from then on, whoever passes it on; and the member
        // names no second one.
        let two = put_of(
            &member,
            2,
            first_of(&member, "member").hash,
            "member2",
            None,
            json!({}),
        );
        assert_eq!(
            read("another", 0, &relayed, vec![offered(1, &two)]),
            [Outcome::Applied]
        );
        assert_eq!(
            read(
                "member",
                2,
                &after_a_copy,
                vec![offered(3, &first_of(&after_a_copy, "again"))]
            ),
            [Outcome::Unadmitted]
        );
        // The rule lists one.
        let last = first_of(&listed, "listed");
        let mut origins: std::collections::BTreeSet<Origin> = b
            .replication_status(C)
            .unwrap()
            .streams
            .iter()
            .map(|one| one.origin)
            .collect();
        origins.insert(listed.origin());
        b.enable_replication(C, Admit::Listed(origins), None, None)
            .unwrap();
        assert_eq!(
            b.apply_changes(C, Some("peer"), vec![offered(1, &last)])
                .unwrap()
                .outcomes,
            [Outcome::Applied]
        );
        b.enable_replication(C, Admit::All, None, None).unwrap();
        assert!(
            b.replication_status(C).unwrap().pulls.is_empty(),
            "every journal is read again"
        );
        // A seal names one that was passed by: it is met again, and taken.
        let named = first_of(&sealed, "sealed");
        assert_eq!(
            b.apply_changes(C, Some("peer"), vec![offered(5, &named)])
                .unwrap()
                .outcomes,
            [Outcome::Unadmitted]
        );
        let heads = [(
            sealed.origin(),
            SealedHead {
                oseq: 1,
                hash: named.hash,
            },
        )]
        .into();
        b.seal_replication(C, heads, json!("the end")).unwrap();
        let status = b.replication_status(C).unwrap();
        assert!(
            status.sealing.is_some() && status.pulls.is_empty(),
            "{:?}",
            status.pulls
        );
        assert_eq!(
            b.apply_changes(C, Some("peer"), vec![offered(5, &named)])
                .unwrap()
                .outcomes,
            [Outcome::Applied]
        );
        assert!(b.replication_status(C).unwrap().sealed.is_some());
    }
}

/// A seal carries its statement to every reader of the collection, in every
/// page: one too large to be told is no statement.
#[test]
fn a_seals_statement_is_held_to_its_size() {
    let (_tmp, a) = replica(engines()[0]);
    a.insert_document(C, json!({"_id": "own"})).unwrap();
    let head = head_of(&a, a.replication_status(C).unwrap().origin);
    let heads = std::collections::BTreeMap::from([(head.origin, sealed_head(head))]);
    let refused = a
        .seal_replication(C, heads.clone(), json!("w".repeat(STATEMENT_MAX)))
        .unwrap_err();
    assert!(
        matches!(&refused, AppError::InvalidReplication(why) if why.contains("statement")),
        "{refused}"
    );
    assert!(a.replication_status(C).unwrap().sealed.is_none());
    a.seal_replication(C, heads, json!("w".repeat(STATEMENT_MAX - 2)))
        .unwrap();
}

/// A reader that waits is woken by something it can be told: a page that
/// brought nothing new moves this replica's own place in that journal alone.
#[test]
fn a_reader_is_woken_by_what_there_is_to_read() {
    for engine in engines() {
        let (_tmp, b) = replica(engine);
        let key = StreamKey::generate().unwrap();
        let one = put_of(&key, 1, Hash::NONE, "one", None, json!({}));
        b.apply_changes(C, Some("peer"), vec![offered(1, &one)])
            .unwrap();
        let mut waits = b.replicated(C).unwrap().moved.subscribe();
        waits.borrow_and_update();
        let again = b
            .apply_changes(C, Some("peer"), vec![offered(4, &one)])
            .unwrap();
        assert_eq!(
            (again.outcomes, again.checkpoint),
            (vec![Outcome::Same], Some(4))
        );
        b.sync().unwrap();
        assert!(!waits.has_changed().unwrap());
        let two = put_of(&key, 2, one.hash, "two", None, json!({}));
        b.apply_changes(C, Some("peer"), vec![offered(5, &two)])
            .unwrap();
        assert!(waits.has_changed().unwrap());
        waits.borrow_and_update();
        b.freeze_replication(C, "a pause").unwrap();
        assert!(waits.has_changed().unwrap());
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
            a.enable_replication(C, Admit::All, None, None).unwrap();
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
            a.enable_replication("plain", Admit::All, None, None).err(),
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

/// An apply, a freeze, a thaw, a rotation and a seal that looked at their
/// collection before it was dropped write nothing behind the drop. What they
/// wrote there was the next collection's of that name: a document nobody put
/// in, and from the next start on a replication nobody had enabled.
#[test]
fn a_drop_leaves_nothing_of_what_had_looked_before_it() {
    type Begun = fn(&Storage, &[Offered]) -> Result<(), AppError>;
    let all_of: [(&str, Begun); 5] = [
        ("an apply", |storage, changes| {
            storage
                .apply_changes(C, Some("a"), changes.to_vec())
                .map(drop)
        }),
        ("a freeze", |storage, _| {
            storage.freeze_replication(C, "pause").map(drop)
        }),
        ("a thaw", |storage, _| storage.thaw_replication(C).map(drop)),
        ("a rotation", |storage, _| {
            storage.rotate_replication(C).map(drop)
        }),
        ("a seal", |storage, _| {
            storage
                .seal_replication(C, Default::default(), json!({}))
                .map(drop)
        }),
    ];
    for engine in engines() {
        let (_from, from) = replica(engine);
        write_a_mix(&from);
        let changes = all(&from);
        for ((what, begun), made_again) in all_of
            .into_iter()
            .flat_map(|one| [(one, false), (one, true)])
        {
            let (tmp, storage) = replica(engine);
            if what == "a thaw" {
                storage.freeze_replication(C, "pause").unwrap();
            }
            storage.write_begins.until(
                || {
                    let refused = begun(&storage, &changes);
                    let told = match &refused {
                        Err(AppError::CollectionNotFound(c)) => !made_again && c == C,
                        Err(AppError::CollectionChanged(c)) => made_again && c == C,
                        _ => false,
                    };
                    assert!(told, "{engine}, {what}: {refused:?}");
                },
                || {
                    // Nothing of it is there before it has looked again.
                    let status = storage.replication_status(C).unwrap();
                    assert_eq!(
                        (status.frozen.is_some(), status.sealing, status.journal),
                        (what == "a thaw", None, 0),
                        "{engine}, {what}"
                    );
                    storage.drop_collection(C).unwrap();
                    if made_again {
                        storage.create_collection(C).unwrap();
                    }
                },
            );
            if !made_again {
                storage.create_collection(C).unwrap();
            }
            drop(storage);
            let storage = open_at(tmp.path(), engine, true);
            assert_eq!(docs(&storage), Vec::<Value>::new(), "{engine}, {what}");
            assert!(storage.replication.names().is_empty(), "{engine}, {what}");
            let anew = storage
                .enable_replication(C, Admit::All, None, None)
                .unwrap();
            assert_eq!(
                (anew.journal, anew.pulls.len(), all(&storage).len()),
                (0, 0, 0),
                "{engine}, {what}"
            );
        }
    }
}

/// A policy that is set while its collection is enabled for replication is
/// refused, or the enabling is. Each looked for the other before either was
/// stored, and a replicated collection lost documents by each replica's own
/// clock.
#[test]
fn of_an_enabling_and_a_ttl_policy_at_once_one_is_refused() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = open_at(tmp.path(), engine, true);
        for n in 0..40u32 {
            let name = format!("c{n}");
            storage.create_collection(&name).unwrap();
            let start = std::sync::Barrier::new(2);
            let (enabled, set) = std::thread::scope(|scope| {
                let enabling = scope.spawn(|| {
                    start.wait();
                    storage.enable_replication(&name, Admit::All, None, None)
                });
                start.wait();
                // A little later each time: somewhere between the other's
                // look and its end.
                std::thread::sleep(std::time::Duration::from_micros(50) * n);
                let set = storage.set_ttl(&name, 7, "_created_at");
                (enabling.join().unwrap(), set)
            });
            assert!(
                enabled.is_ok() != set.is_ok(),
                "{engine}, {n}: {enabled:?}, {set:?}"
            );
        }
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
            storage.enable_replication(C, Admit::All, None, None),
            Err(AppError::CollectionNotFound(_))
        ));
        storage.create_collection(C).unwrap();
        assert!(matches!(
            storage.replication_status(C),
            Err(AppError::NotReplicated(_))
        ));
        storage.insert_document(C, json!({"_id": "there"})).unwrap();
        let refused = storage
            .enable_replication(C, Admit::All, None, None)
            .unwrap_err();
        assert!(
            matches!(&refused, AppError::InvalidReplication(why) if why.contains("holds documents")),
            "{refused}"
        );
        storage.delete_document(C, "there").unwrap();
        storage.set_ttl(C, 7, "_created_at").unwrap();
        let refused = storage
            .enable_replication(C, Admit::All, None, None)
            .unwrap_err();
        assert!(
            matches!(&refused, AppError::InvalidReplication(why) if why.contains("TTL")),
            "{refused}"
        );
        storage.delete_ttl(C).unwrap();

        let first = storage
            .enable_replication(C, Admit::All, None, None)
            .unwrap();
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
        let again = storage
            .enable_replication(C, Admit::All, None, None)
            .unwrap();
        assert_eq!((again.origin, again.journal), (first.origin, 1));

        storage.drop_collection(C).unwrap();
        assert!(storage.replication.names().is_empty());
        storage.create_collection(C).unwrap();
        assert!(matches!(
            storage.replication_status(C),
            Err(AppError::NotReplicated(_))
        ));
        let anew = storage
            .enable_replication(C, Admit::All, None, None)
            .unwrap();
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

/// Read `from`'s journal the way a puller does: each page after the
/// checkpoint, applied under the place it was read after. The outcomes,
/// in the feed's order.
fn read_on(to: &Storage, from: &Storage, source: &str) -> Vec<Outcome> {
    let mut outcomes = Vec::new();
    for _ in 0..500 {
        let pulls = to.replication_status(C).unwrap().pulls;
        let (after, known) = pulls
            .iter()
            .find(|pull| pull.source == source)
            .map_or((0, None), |pull| (pull.checkpoint, pull.journal_id));
        let page = from.changes_after(C, after, 4).unwrap();
        if known.is_some_and(|known| known != page.journal_id) || page.head < after {
            to.reset_pull(C, source).unwrap();
            continue;
        }
        let done = page.changes.is_empty() && page.head == after;
        let applied = to
            .apply_read(
                C,
                Read {
                    source,
                    after,
                    journal_id: page.journal_id,
                    head: page.head,
                    own: Some(page.origin),
                },
                page.changes,
            )
            .unwrap();
        assert_eq!(applied.stopped, None);
        outcomes.extend(applied.outcomes);
        if done {
            return outcomes;
        }
    }
    panic!("the checkpoint for {source} does not move: the same page is read again")
}

/// The stream's head a replica holds on its disk.
fn head_of(storage: &Storage, origin: super::change::Origin) -> StreamHead {
    let status = storage.replication_status(C).unwrap();
    let stream = status
        .streams
        .iter()
        .find(|stream| stream.origin == origin)
        .expect("the stream is held");
    StreamHead {
        origin,
        oseq: stream.oseq,
        hash: stream.hash,
    }
}

fn sealed_head(head: StreamHead) -> SealedHead {
    SealedHead {
        oseq: head.oseq,
        hash: head.hash,
    }
}

/// A frozen collection takes no write of its own, of any kind. It still
/// takes what other replicas hold, and tells as held what it held when it
/// was frozen; it is frozen after a restart, and thawed it is written
/// again.
#[test]
fn a_frozen_collection_takes_no_write_of_its_own_and_tells_what_it_held_when_it_froze() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = open_at(tmp.path(), engine, true);
        a.create_collection(C).unwrap();
        let origin_a = a
            .enable_replication(C, Admit::All, None, None)
            .unwrap()
            .origin;
        let (_tb, b) = replica(engine);
        let origin_b = b.replication_status(C).unwrap().origin;
        a.insert_document(C, json!({"_id": "one", "kind": "note"}))
            .unwrap();
        b.insert_document(C, json!({"_id": "theirs"})).unwrap();
        let own = head_of(&a, origin_a);

        let status = a.freeze_replication(C, "first pause").unwrap();
        let frozen = status.frozen.expect("frozen");
        assert_eq!(
            (frozen.label.as_str(), &frozen.streams),
            ("first pause", &vec![own])
        );
        assert!(status.sealing.is_none() && status.sealed.is_none());
        let refused = |refused: Option<AppError>| {
            assert!(
                matches!(refused, Some(AppError::CollectionFrozen(_))),
                "{refused:?}"
            )
        };
        let note = parse_filter(&json!({"kind": "note"})).unwrap();
        refused(a.insert_document(C, json!({"n": 1})).err());
        refused(a.replace_document(C, "one", json!({"n": 1})).err());
        refused(a.partial_update_document(C, "one", json!({"n": 1})).err());
        refused(a.delete_document(C, "one").err());
        refused(a.bulk_insert_documents(C, vec![json!({"n": 1})]).err());
        refused(a.delete_by_query(C, &note).err());
        refused(
            a.update_by_query(C, &note, &json!({"$set": {"n": 1}}))
                .err(),
        );
        assert_eq!(a.replication_status(C).unwrap().journal, 1);

        // It takes what another replica holds, and does not tell it as
        // held: the heads it tells are the ones it was frozen at.
        assert_eq!(read_on(&a, &b, "b"), [Outcome::Applied]);
        assert!(a.get_document(C, "theirs").is_ok());
        let page = a.changes_after(C, 0, 10).unwrap();
        assert_eq!(
            (page.frozen.as_deref(), &page.streams, page.changes.len()),
            (Some("first pause"), &vec![own], 2)
        );
        let theirs = head_of(&a, origin_b);
        assert_eq!(theirs.oseq, 1, "its status says what is on its disk");

        // The same label again changes nothing; another freezes it anew,
        // at what it holds now.
        let again = a.freeze_replication(C, "first pause").unwrap();
        assert_eq!(again.frozen.as_ref(), Some(&frozen));
        let anew = a
            .freeze_replication(C, "second pause")
            .unwrap()
            .frozen
            .unwrap();
        let mut both = vec![own, theirs];
        both.sort_by_key(|stream| stream.origin);
        assert_eq!(
            (anew.label.as_str(), &anew.streams),
            ("second pause", &both)
        );
        let long = "x".repeat(257);
        for label in [long.as_str(), "a\nb"] {
            assert!(matches!(
                a.freeze_replication(C, label),
                Err(AppError::InvalidReplication(_))
            ));
        }

        drop(a);
        let a = open_at(tmp.path(), engine, true);
        assert_eq!(a.replication_status(C).unwrap().frozen, Some(anew));
        refused(a.insert_document(C, json!({"n": 1})).err());
        let thawed = a.thaw_replication(C).unwrap();
        assert!(thawed.frozen.is_none());
        a.insert_document(C, json!({"n": 1})).unwrap();
        let page = a.changes_after(C, 0, 10).unwrap();
        assert_eq!(page.frozen, None);
        assert_eq!(
            page.streams.iter().map(|stream| stream.oseq).sum::<u64>(),
            3,
            "thawed, it tells what is on its disk"
        );
    }
}

/// A seal names each stream's last change. A replica that holds them all
/// seals at once: what it holds past them is taken back out of its
/// documents, newest first, and set aside. One that holds less waits,
/// takes the changes the seal names and no other, and is sealed by the
/// apply that brings the last. Replicas that sealed with one seal hold
/// the same documents and show one digest, and a sealed collection takes
/// nothing more.
#[test]
fn a_seal_takes_back_what_lies_past_its_heads_and_sets_it_aside() {
    use std::collections::BTreeMap;
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = open_at(tmp.path(), engine, true);
        a.create_collection(C).unwrap();
        a.enable_replication(C, Admit::All, None, None).unwrap();
        let (_tb, b) = replica(engine);
        let (_tc, c) = replica(engine);
        for storage in [&a, &b, &c] {
            storage
                .create_index(C, "by_kind", &["kind".to_string()])
                .unwrap();
        }
        // What every replica holds.
        a.insert_document(C, json!({"_id": "a1", "kind": "note", "v": 1}))
            .unwrap();
        a.insert_document(C, json!({"_id": "a2", "kind": "note", "v": 1}))
            .unwrap();
        a.insert_document(C, json!({"_id": "a3", "kind": "task", "v": 1}))
            .unwrap();
        pull(&b, &a, "a");
        b.insert_document(C, json!({"_id": "b1", "kind": "note"}))
            .unwrap();
        b.partial_update_document(C, "a3", json!({"v": 2})).unwrap();
        pull(&a, &b, "b");
        pull(&c, &a, "a");
        assert_eq!(docs(&a), docs(&b));
        assert_eq!(docs(&a), docs(&c));
        let at_the_heads = docs(&a);
        let (origin_a, origin_b) = (
            a.replication_status(C).unwrap().origin,
            b.replication_status(C).unwrap().origin,
        );
        let heads = BTreeMap::from([
            (origin_a, sealed_head(head_of(&a, origin_a))),
            (origin_b, sealed_head(head_of(&b, origin_b))),
        ]);
        let statement = json!({"why": "the work is done", "by": "the first"});

        // What lies past them, at the second replica alone: a new
        // document, a change of one of the first's, a deletion, and a
        // document made and changed.
        b.insert_document(C, json!({"_id": "late", "kind": "note"}))
            .unwrap();
        b.partial_update_document(C, "a1", json!({"v": "late"}))
            .unwrap();
        b.delete_document(C, "a2").unwrap();
        b.insert_document(C, json!({"_id": "twice", "kind": "task"}))
            .unwrap();
        b.partial_update_document(C, "twice", json!({"v": 2}))
            .unwrap();
        // And at the first, a change of its own past its head, and one of
        // the second's that it took and could not apply.
        a.partial_update_document(C, "a1", json!({"v": "the first's"}))
            .unwrap();
        let of_b = |oseq: u64| -> Vec<Offered> {
            all(&b)
                .into_iter()
                .filter(|one| one.change.origin == origin_b && one.change.oseq == oseq)
                .collect()
        };
        assert_eq!(
            a.apply_changes(C, None, [of_b(3), of_b(4)].concat())
                .unwrap()
                .outcomes,
            [Outcome::Applied, Outcome::Conflict]
        );
        assert_eq!(a.replication_status(C).unwrap().conflicts, 1);
        let journal_of_a = a.replication_status(C).unwrap().journal;

        // A seal that names another history than the one held is refused,
        // and changes nothing; so is one that names no change.
        let mut another = heads.clone();
        another.get_mut(&origin_a).unwrap().hash = Hash([7; 32]);
        let refused = a
            .seal_replication(C, another, statement.clone())
            .unwrap_err();
        assert!(
            matches!(&refused, AppError::InvalidReplication(why) if why.contains("another change")),
            "{refused}"
        );
        let mut none = heads.clone();
        none.get_mut(&origin_a).unwrap().oseq = 0;
        assert!(matches!(
            a.seal_replication(C, none, statement.clone()),
            Err(AppError::InvalidReplication(_))
        ));
        let untouched = a.replication_status(C).unwrap();
        assert!(untouched.frozen.is_none() && untouched.sealing.is_none());

        // Sealed: each holds what the heads name and nothing else.
        for storage in [&a, &b, &c] {
            let status = storage
                .seal_replication(C, heads.clone(), statement.clone())
                .unwrap();
            let seal = status.sealed.expect("sealed");
            assert_eq!(
                (seal.digest, &seal.heads, &seal.statement),
                (digest_of(C, &heads, &statement), &heads, &statement)
            );
            assert!(!seal.sealed_at.is_empty());
            assert!(status.frozen.is_some() && status.sealing.is_none());
            assert_eq!(status.streams.len(), 2);
            for stream in &status.streams {
                let sealed = &heads[&stream.origin];
                assert_eq!((stream.oseq, stream.hash), (sealed.oseq, sealed.hash));
            }
            assert_eq!(
                status.conflicts, 0,
                "a conflict past the heads went with its change"
            );
            assert_eq!(docs(storage), at_the_heads, "{engine}");
            assert_eq!(by_kind(storage, "note"), ["a1", "a2", "b1"]);
            assert_eq!(by_kind(storage, "task"), ["a3"]);
            assert_eq!(storage.collection_doc_count(C).unwrap(), 4);
            assert_eq!(
                all(storage).len(),
                5,
                "the journal holds the sealed changes"
            );
            // And nothing of what was set aside but the change itself.
            let partition = storage.replication.get(C).unwrap().partition.clone();
            let kept = |prefix: &[u8]| storage.engine.count_prefix(&partition, prefix).unwrap();
            assert_eq!((kept(b"j"), kept(b"s"), kept(b"c")), (5, 5, 0));
            // What it tells others it holds is the seal's.
            let page = storage.changes_after(C, 0, 1).unwrap();
            assert_eq!(
                page.sealed.as_ref().map(|seal| seal.digest),
                Some(seal.digest)
            );
            let told: Vec<(u64, Hash)> = page.streams.iter().map(|s| (s.oseq, s.hash)).collect();
            let named: Vec<(u64, Hash)> = heads.values().map(|h| (h.oseq, h.hash)).collect();
            assert_eq!(told, named);
        }
        // What was set aside is there to be read, in its order.
        let aside = |storage: &Storage| -> Vec<(bool, u64)> {
            storage
                .replication_discarded(C)
                .unwrap()
                .iter()
                .map(|one| (one.change.origin == origin_a, one.change.oseq))
                .collect()
        };
        assert_eq!(
            aside(&b),
            [(false, 3), (false, 4), (false, 5), (false, 6), (false, 7)]
        );
        assert_eq!(aside(&a), [(true, 4), (false, 3), (false, 4)]);
        assert!(aside(&c).is_empty());
        assert_eq!(
            (
                a.replication_status(C).unwrap().discarded,
                b.replication_status(C).unwrap().discarded
            ),
            (3, 5)
        );

        // A sealed collection takes nothing more, and its seal is the one
        // it has.
        let sealed = |refused: Option<AppError>| {
            assert!(
                matches!(refused, Some(AppError::CollectionSealed(_))),
                "{refused:?}"
            )
        };
        sealed(a.insert_document(C, json!({"n": 1})).err());
        sealed(a.delete_document(C, "a1").err());
        sealed(a.apply_changes(C, None, all(&b)).err());
        sealed(a.thaw_replication(C).err());
        sealed(a.rotate_replication(C).err());
        sealed(
            a.seal_replication(C, BTreeMap::new(), statement.clone())
                .err(),
        );
        // The same seal again is the seal it has, and a freeze leaves it.
        let again = a
            .seal_replication(C, heads.clone(), statement.clone())
            .unwrap();
        assert_eq!(again.discarded, 3);
        assert!(a.freeze_replication(C, "later").unwrap().sealed.is_some());

        // A replica that holds less than the seal names waits for it. It
        // is frozen, and takes the changes the seal names and no other.
        let (_td, d) = replica(engine);
        d.insert_document(C, json!({"_id": "mine", "kind": "note"}))
            .unwrap();
        let waiting = d
            .seal_replication(C, heads.clone(), statement.clone())
            .unwrap();
        assert!(waiting.sealed.is_none() && waiting.frozen.is_some());
        assert_eq!(
            waiting.sealing.as_ref().map(|seal| seal.digest),
            Some(digest_of(C, &heads, &statement))
        );
        assert!(matches!(
            d.insert_document(C, json!({"n": 1})),
            Err(AppError::CollectionFrozen(_))
        ));
        assert_eq!(d.changes_after(C, 0, 1).unwrap().sealed, None);
        // It waits, frozen, after a restart too.
        let waiting_dir = tempfile::TempDir::new().unwrap();
        let k = open_at(waiting_dir.path(), engine, true);
        k.create_collection(C).unwrap();
        k.enable_replication(C, Admit::All, None, None).unwrap();
        k.seal_replication(C, heads.clone(), statement.clone())
            .unwrap();
        drop(k);
        let k = open_at(waiting_dir.path(), engine, true);
        let kept = k.replication_status(C).unwrap();
        assert!(kept.sealing.is_some() && kept.frozen.is_some() && kept.sealed.is_none());
        assert!(matches!(
            k.insert_document(C, json!({"n": 1})),
            Err(AppError::CollectionFrozen(_))
        ));
        // A change past the seal, of a replica that did not seal yet.
        let (_te, e) = replica(engine);
        pull(&e, &c, "c");
        e.insert_document(C, json!({"_id": "after the seal"}))
            .unwrap();
        let outside: Vec<Offered> = all(&e).into_iter().rev().take(1).collect();
        assert_eq!(
            d.apply_changes(C, None, outside).unwrap().outcomes,
            [Outcome::Outside]
        );
        assert!(d.get_document(C, "after the seal").is_err());
        // The seal's own changes, from a replica that sealed: the apply
        // that brings the last of them seals.
        let page = c.changes_after(C, 0, 1_000).unwrap();
        let seal = page.sealed.clone().expect("the feed carries the seal");
        let (first, rest) = page.changes.split_at(3);
        d.apply_changes(C, Some("c"), first.to_vec()).unwrap();
        assert!(d.replication_status(C).unwrap().sealed.is_none());
        assert_eq!(
            d.apply_changes(C, Some("c"), rest.to_vec())
                .unwrap()
                .outcomes,
            vec![Outcome::Applied; 2]
        );
        let status = d.replication_status(C).unwrap();
        assert_eq!(
            (
                status.sealed.map(|seal| seal.digest),
                status.sealing,
                status.discarded
            ),
            (Some(seal.digest), None, 1)
        );
        assert_eq!(docs(&d), at_the_heads);
        assert_eq!(d.replication_discarded(C).unwrap()[0].change.id, "mine");

        // A seal that waits is forgotten by a thaw, and replaced by
        // another seal: what it passed by is then read again.
        let (_tf, f) = replica(engine);
        let (_tg, g) = replica(engine);
        for n in 0..4 {
            f.insert_document(C, json!({"_id": format!("f{n}")}))
                .unwrap();
        }
        let origin_f = f.replication_status(C).unwrap().origin;
        let as_far_as = |oseq: u64| {
            let hash = all(&f)[oseq as usize - 1].change.hash;
            BTreeMap::from([(origin_f, SealedHead { oseq, hash })])
        };
        // At the stream's fifth change, which is not written: g waits,
        // takes the four, and passes another stream's change by.
        let not_written = BTreeMap::from([(
            origin_f,
            SealedHead {
                oseq: 5,
                hash: Hash([1; 32]),
            },
        )]);
        let waiting = g.seal_replication(C, not_written, json!(null)).unwrap();
        assert!(waiting.sealing.is_some());
        assert!(matches!(
            g.rotate_replication(C),
            Err(AppError::CollectionFrozen(_))
        ));
        assert_eq!(pull(&g, &f, "f"), vec![Outcome::Applied; 4]);
        e.insert_document(C, json!({"_id": "of e"})).unwrap();
        let passed = pull(&g, &e, "e");
        assert!(!passed.is_empty() && passed.iter().all(|outcome| *outcome == Outcome::Outside));
        assert_eq!(g.replication_status(C).unwrap().pulls.len(), 2);
        let thawed = g.thaw_replication(C).unwrap();
        assert!(thawed.sealing.is_none() && thawed.frozen.is_none());
        assert!(thawed.pulls.is_empty(), "what was passed by is read again");
        assert!(pull(&g, &e, "e").contains(&Outcome::Applied));
        assert!(g.get_document(C, "of e").is_ok());
        g.insert_document(C, json!({"n": 1})).unwrap();
        // A thaw of a collection that waited for no seal keeps what was
        // read.
        g.freeze_replication(C, "a pause").unwrap();
        assert_eq!(g.thaw_replication(C).unwrap().pulls.len(), 1);

        // One seal in the place of another: the replica seals with the
        // second, and takes what the first had passed by.
        let (_th, h) = replica(engine);
        let first = h.seal_replication(C, as_far_as(2), json!(2)).unwrap();
        assert!(first.sealing.is_some());
        let feed = all(&f);
        h.apply_changes(C, Some("f"), feed[..1].to_vec()).unwrap();
        assert_eq!(
            h.apply_changes(C, Some("other"), feed[2..].to_vec())
                .unwrap()
                .outcomes,
            [Outcome::Outside; 2]
        );
        let replaced = h.seal_replication(C, as_far_as(4), json!(4)).unwrap();
        assert_eq!(replaced.sealing.map(|seal| seal.statement), Some(json!(4)));
        assert!(replaced.pulls.is_empty());
        assert_eq!(pull(&h, &f, "f")[1..], [Outcome::Applied; 3]);
        let sealed_with = h.replication_status(C).unwrap().sealed.unwrap();
        assert_eq!(sealed_with.statement, json!(4));
        assert_eq!(docs(&h), docs(&f));
        // The same seal again, while it waits, keeps what was read.
        let (_ti, i) = replica(engine);
        i.seal_replication(C, as_far_as(4), json!(4)).unwrap();
        i.apply_changes(C, Some("f"), feed[..1].to_vec()).unwrap();
        let again = i.seal_replication(C, as_far_as(4), json!(4)).unwrap();
        assert_eq!(again.pulls.len(), 1);

        // At the last number a seal names of a stream, the change it names
        // is taken and another one is not.
        let x = StreamKey::generate().unwrap();
        let x1 = put_of(&x, 1, Hash::NONE, "x", None, json!({"v": 1}));
        let x2 = put_of(&x, 2, x1.hash, "x", Some(x1.version()), json!({"v": 2}));
        let not_x2 = put_of(&x, 2, x1.hash, "x", Some(x1.version()), json!({"v": 0}));
        let (_tj, j) = replica(engine);
        let named = BTreeMap::from([(
            x.origin(),
            SealedHead {
                oseq: 2,
                hash: x2.hash,
            },
        )]);
        j.seal_replication(C, named, json!(null)).unwrap();
        assert_eq!(
            j.apply_changes(C, None, vec![offered(1, &x1), offered(2, &not_x2)])
                .unwrap()
                .outcomes,
            [Outcome::Applied, Outcome::Outside]
        );
        assert!(j.replication_status(C).unwrap().sealed.is_none());
        assert_eq!(
            j.apply_changes(C, None, vec![offered(2, &x2)])
                .unwrap()
                .outcomes,
            [Outcome::Applied]
        );
        assert!(j.replication_status(C).unwrap().sealed.is_some());
        assert_eq!(j.get_document(C, "x").unwrap()["v"], 2);

        // Sealed after a restart too, and the journal's last place is the
        // one it had.
        drop(a);
        let a = open_at(tmp.path(), engine, true);
        let status = a.replication_status(C).unwrap();
        assert_eq!(
            (
                status.sealed.as_ref().map(|seal| seal.digest),
                status.discarded,
                status.journal,
                status.conflicts
            ),
            (Some(seal.digest), 3, journal_of_a, 0)
        );
        assert_eq!(status.streams.len(), 2);
        for stream in &status.streams {
            let sealed = &heads[&stream.origin];
            assert_eq!((stream.oseq, stream.hash), (sealed.oseq, sealed.hash));
        }
        assert_eq!(docs(&a), at_the_heads);
        sealed(a.insert_document(C, json!({"n": 1})).err());

        // The digest is of the collection, the heads and the statement.
        let base = digest_of(C, &heads, &statement);
        assert_eq!(
            base,
            digest_of(
                C,
                &heads,
                &json!({"by": "the first", "why": "the work is done"})
            ),
            "whatever order the statement's keys are in"
        );
        // Each with what it is compared with at the same length: a
        // digest that hashed the length alone would not tell them apart.
        assert_ne!(base, digest_of("ledgex", &heads, &statement));
        assert_ne!(
            base,
            digest_of(
                C,
                &heads,
                &json!({"why": "the work is dona", "by": "the first"})
            )
        );
        let mut of_another = heads.clone();
        let moved = of_another.remove(&origin_b).unwrap();
        of_another.insert(super::change::Origin([4; 32]), moved);
        assert_ne!(base, digest_of(C, &of_another, &statement));
        let mut fewer = heads.clone();
        fewer.remove(&origin_b);
        assert_ne!(base, digest_of(C, &fewer, &statement));
        let mut further = heads.clone();
        further.get_mut(&origin_a).unwrap().oseq += 1;
        assert_ne!(base, digest_of(C, &further, &statement));
        let mut other_hash = heads.clone();
        other_hash.get_mut(&origin_a).unwrap().hash = Hash([9; 32]);
        assert_ne!(base, digest_of(C, &other_hash, &statement));
    }
}

/// A rotated replica writes a new stream from 1 under a new journal id:
/// the old stream stays where it ended and stays admitted, and a reader
/// reads the journal from its start.
#[test]
fn a_rotated_replica_writes_a_new_stream_and_is_read_from_the_start() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = open_at(tmp.path(), engine, true);
        a.create_collection(C).unwrap();
        let listed = Admit::Listed(BTreeSet::new());
        let before = a.enable_replication(C, listed, None, None).unwrap();
        let first = before.origin;
        let (_tb, b) = replica(engine);
        a.insert_document(C, json!({"_id": "before"})).unwrap();
        a.partial_update_document(C, "before", json!({"n": 1}))
            .unwrap();
        assert_eq!(read_on(&b, &a, "a"), vec![Outcome::Applied; 2]);

        let rotated = a.rotate_replication(C).unwrap();
        let second = rotated.origin;
        assert_ne!(second, first);
        assert_ne!(rotated.journal_id, before.journal_id);
        assert_ne!(rotated.journal_id, JournalId::NONE);
        assert_eq!(
            rotated.admit,
            Admit::Listed(BTreeSet::from([first])),
            "its old stream stays admitted"
        );
        a.partial_update_document(C, "before", json!({"n": 2}))
            .unwrap();
        a.insert_document(C, json!({"_id": "after"})).unwrap();
        let changes = all(&a);
        let said: Vec<_> = changes
            .iter()
            .map(|one| (one.change.origin == first, one.change.oseq))
            .collect();
        assert_eq!(said, [(true, 1), (true, 2), (false, 1), (false, 2)]);
        assert_eq!(changes[2].change.prev, Hash::NONE);
        assert_eq!(
            changes[2].change.base,
            Some(changes[1].change.version()),
            "written over the old stream's last version of the document"
        );
        for one in &changes {
            assert_eq!(one.change.verify(C), Ok(()));
        }

        // A page of the new journal is not applied under the place the
        // old one was read to: the reader reads from the start.
        let page = a.changes_after(C, 2, 10).unwrap();
        let stale = b.apply_read(
            C,
            Read {
                source: "a",
                after: 2,
                journal_id: page.journal_id,
                head: page.head,
                own: Some(page.origin),
            },
            page.changes,
        );
        assert!(
            matches!(stale, Err(AppError::CheckpointMoved(_))),
            "{stale:?}"
        );
        assert_eq!(
            read_on(&b, &a, "a"),
            [
                Outcome::Same,
                Outcome::Same,
                Outcome::Applied,
                Outcome::Applied
            ]
        );
        assert_eq!(docs(&b), docs(&a));
        let pulls = b.replication_status(C).unwrap().pulls;
        assert_eq!(
            (pulls[0].checkpoint, pulls[0].journal_id),
            (4, Some(rotated.journal_id))
        );

        let status = a.replication_status(C).unwrap();
        assert_eq!((status.origin, status.streams.len()), (second, 2));
        drop(a);
        let a = open_at(tmp.path(), engine, true);
        let status = a.replication_status(C).unwrap();
        assert_eq!(
            (status.origin, status.journal_id),
            (second, rotated.journal_id)
        );
        a.insert_document(C, json!({"_id": "later"})).unwrap();
        assert_eq!(all(&a)[4].change.oseq, 3);
    }
}

/// In an append-only collection every change is a new document of its
/// own stream: this replica's writes are such, nothing is replaced,
/// patched or deleted, and a change of another replica that is none is
/// journaled and left out of the documents.
#[test]
fn an_append_only_collection_takes_new_documents_of_their_own_streams_and_nothing_else() {
    for engine in engines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = open_at(tmp.path(), engine, true);
        a.create_collection(C).unwrap();
        let status = a
            .enable_replication(C, Admit::All, Some(true), None)
            .unwrap();
        assert!(status.append_only);
        let scope = format!("{}.", status.origin.to_hex());

        // Its own writes: an id it makes or is given, under its stream.
        let made = a.insert_document(C, json!({"kind": "note"})).unwrap();
        assert!(made["_id"].as_str().unwrap().starts_with(&scope));
        let given = format!("{scope}first");
        a.insert_document(C, json!({"_id": given, "kind": "note"}))
            .unwrap();
        for id in ["first", "x.first", &format!("{}first", &scope[..64])] {
            let refused = a.insert_document(C, json!({"_id": id})).unwrap_err();
            assert!(
                matches!(&refused, AppError::InvalidDocument(why) if why.contains(&scope)),
                "{refused}"
            );
        }
        let (inserted, errors) = a
            .bulk_insert_documents(
                C,
                vec![
                    json!({"kind": "task"}),
                    json!({"_id": "elsewhere"}),
                    json!({"_id": format!("{scope}second")}),
                ],
            )
            .unwrap();
        assert_eq!(inserted, 2);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("Document 1:"), "{errors:?}");
        // Nothing that is there is written again.
        let refused = |refused: Option<AppError>| {
            assert!(
                matches!(refused, Some(AppError::AppendOnly(_))),
                "{refused:?}"
            )
        };
        let note = parse_filter(&json!({"kind": "note"})).unwrap();
        refused(a.replace_document(C, &given, json!({"n": 1})).err());
        refused(a.partial_update_document(C, &given, json!({"n": 1})).err());
        refused(a.delete_document(C, &given).err());
        refused(a.delete_by_query(C, &note).err());
        refused(
            a.update_by_query(C, &note, &json!({"$set": {"n": 1}}))
                .err(),
        );
        assert_eq!(a.replication_status(C).unwrap().journal, 4);
        // What it is was fixed when it was enabled.
        assert!(matches!(
            a.enable_replication(C, Admit::All, Some(false), None),
            Err(AppError::InvalidReplication(_))
        ));
        assert!(
            a.enable_replication(C, Admit::All, None, None)
                .unwrap()
                .append_only
        );

        // Another replica takes them, and from a stream that breaks the
        // rule nothing but the journal's record.
        let tb = tempfile::TempDir::new().unwrap();
        let b = open_at(tb.path(), engine, true);
        b.create_collection(C).unwrap();
        b.enable_replication(C, Admit::All, Some(true), None)
            .unwrap();
        assert_eq!(read_on(&b, &a, "a"), vec![Outcome::Applied; 4]);
        assert_eq!(docs(&b), docs(&a));
        let held = docs(&b);
        let rogue = StreamKey::generate().unwrap();
        let rogue_scope = format!("{}.", rogue.origin().to_hex());
        let first_of_a = all(&a)[1].change.clone();
        assert_eq!(first_of_a.id, given);
        // Under another stream's name; over another stream's document;
        // a deletion of it; and a document of its own, which is taken.
        let squat = put_of(
            &rogue,
            1,
            Hash::NONE,
            &format!("{scope}squat"),
            None,
            json!({}),
        );
        let over = put_of(
            &rogue,
            2,
            squat.hash,
            &given,
            Some(first_of_a.version()),
            json!({"kind": "forged"}),
        );
        let gone = Change::signed(
            C,
            &rogue,
            Draft {
                oseq: 3,
                prev: over.hash,
                op: Op::Delete,
                id: given.clone(),
                base: Some(first_of_a.version()),
                doc: None,
            },
        );
        let own = put_of(
            &rogue,
            4,
            gone.hash,
            &format!("{rogue_scope}own"),
            None,
            json!({"kind": "note"}),
        );
        // Its own id a second time: a change over a version that is not
        // the document's.
        let twice = put_of(
            &rogue,
            5,
            own.hash,
            &format!("{rogue_scope}own"),
            None,
            json!({"kind": "again"}),
        );
        // A change of its own document, and a deletion of nothing.
        let rewritten = put_of(
            &rogue,
            6,
            twice.hash,
            &format!("{rogue_scope}own"),
            Some(own.version()),
            json!({"kind": "rewritten"}),
        );
        let unmade = Change::signed(
            C,
            &rogue,
            Draft {
                oseq: 7,
                prev: rewritten.hash,
                op: Op::Delete,
                id: format!("{rogue_scope}never"),
                base: None,
                doc: None,
            },
        );
        let offered: Vec<Offered> = [&squat, &over, &gone, &own, &twice, &rewritten, &unmade]
            .iter()
            .enumerate()
            .map(|(at, change)| offered(at as u64 + 1, change))
            .collect();
        let mut expected = vec![Outcome::Conflict; 7];
        expected[3] = Outcome::Applied;
        assert_eq!(
            b.apply_changes(C, None, offered).unwrap().outcomes,
            expected
        );
        let mut with_own = held.clone();
        with_own.push(own.doc.clone().unwrap());
        with_own.sort_by(|x, y| x["_id"].as_str().cmp(&y["_id"].as_str()));
        assert_eq!(docs(&b), with_own, "{engine}");
        let whys: Vec<Why> = b
            .replication_conflicts(C)
            .unwrap()
            .iter()
            .map(|conflict| conflict.why)
            .collect();
        let mut expected = vec![Why::AppendOnly; 6];
        expected[3] = Why::Version;
        assert_eq!(whys, expected);
        assert_eq!(all(&b).len(), 11, "each is in the journal");

        drop(b);
        let b = open_at(tb.path(), engine, true);
        assert!(b.replication_status(C).unwrap().append_only);
        refused(b.delete_document(C, &given).err());
    }
}

/// A page is applied under the place it was read after: an apply that
/// finds the journal read to another place writes nothing. A page without
/// a change moves the checkpoint to the journal's head. A stream that is
/// admitted later was passed by in every journal: each is read again.
#[test]
fn a_page_is_applied_under_the_place_it_was_read_after() {
    for engine in engines() {
        let (_ta, a) = replica(engine);
        let (_tb, b) = replica(engine);
        for n in 0..6 {
            a.insert_document(C, json!({"_id": format!("k{n}")}))
                .unwrap();
        }
        let status = a.replication_status(C).unwrap();
        let journal_id = status.journal_id;
        let read = |after: u64, head: u64| Read {
            source: "a",
            after,
            journal_id,
            head,
            own: Some(status.origin),
        };
        let page = a.changes_after(C, 0, 3).unwrap();
        assert_eq!(page.journal_id, journal_id);
        let first = b.apply_read(C, read(0, page.head), page.changes).unwrap();
        assert_eq!(first.checkpoint, Some(3));
        // The same page again, and a page read after a place this replica
        // is not at: nothing is written.
        let journal = b.replication_status(C).unwrap().journal;
        for after in [0, 2, 4] {
            let page = a.changes_after(C, after, 3).unwrap();
            let stale = b.apply_read(C, read(after, page.head), page.changes);
            assert!(
                matches!(stale, Err(AppError::CheckpointMoved(_))),
                "{stale:?}"
            );
        }
        assert_eq!(b.replication_status(C).unwrap().journal, journal);
        let page = a.changes_after(C, 3, 3).unwrap();
        assert_eq!(
            b.apply_read(C, read(3, page.head), page.changes)
                .unwrap()
                .checkpoint,
            Some(6)
        );
        // A page without a change: the journal holds none up to its head.
        let syncs = b.sync_count();
        assert_eq!(
            b.apply_read(C, read(6, 6), Vec::new()).unwrap().checkpoint,
            Some(6)
        );
        assert_eq!(b.sync_count(), syncs, "and nothing is written for it");
        assert_eq!(
            b.apply_read(C, read(6, 9), Vec::new()).unwrap().checkpoint,
            Some(9)
        );
        assert_eq!(
            b.replication_status(C).unwrap().pulls,
            [super::PullStatus {
                source: "a".to_string(),
                checkpoint: 9,
                journal_id: Some(journal_id),
            }]
        );
        // A page of another journal is not applied under this one's place.
        let other = Read {
            journal_id: JournalId([5; 16]),
            ..read(9, 9)
        };
        assert!(matches!(
            b.apply_read(C, other, Vec::new()),
            Err(AppError::CheckpointMoved(_))
        ));

        // A collection that admits one stream passes the other by, and
        // reads every journal again when it admits it.
        let te = tempfile::TempDir::new().unwrap();
        let e = open_at(te.path(), engine, true);
        e.create_collection(C).unwrap();
        let origin_b = b.replication_status(C).unwrap().origin;
        let origin_a = a.replication_status(C).unwrap().origin;
        e.enable_replication(C, Admit::Listed(BTreeSet::from([origin_b])), None, None)
            .unwrap();
        b.insert_document(C, json!({"_id": "of b"})).unwrap();
        let passed = read_on(&e, &b, "b");
        assert_eq!(passed[..6], [Outcome::Unadmitted; 6]);
        assert_eq!(passed[6], Outcome::Applied);
        assert_eq!(docs(&e).len(), 1);
        // The same rule again, and a narrower one, keep what was read.
        e.enable_replication(C, Admit::Listed(BTreeSet::from([origin_b])), None, None)
            .unwrap();
        e.enable_replication(C, Admit::Listed(BTreeSet::new()), None, None)
            .unwrap();
        assert_eq!(e.replication_status(C).unwrap().pulls.len(), 1);
        e.enable_replication(
            C,
            Admit::Listed(BTreeSet::from([origin_a, origin_b])),
            None,
            None,
        )
        .unwrap();
        assert!(e.replication_status(C).unwrap().pulls.is_empty());
        let again = read_on(&e, &b, "b");
        assert_eq!(again[..6], [Outcome::Applied; 6]);
        assert_eq!(again[6], Outcome::Same);
        assert_eq!(docs(&e), docs(&b));
        // Every stream, after the listed ones: read again; and back to
        // listed ones: kept.
        assert_eq!(e.replication_status(C).unwrap().pulls.len(), 1);
        let every = e.enable_replication(C, Admit::All, None, None).unwrap();
        assert!(every.pulls.is_empty());
        read_on(&e, &b, "b");
        let listed = e
            .enable_replication(C, Admit::Listed(BTreeSet::from([origin_a])), None, None)
            .unwrap();
        assert_eq!(listed.pulls.len(), 1);
    }
}

/// A peer is kept across a restart. What was read under its name is kept
/// while it is known by the same certificate, and forgotten when it is
/// known by another one or removed. A peer that does not read is refused.
#[test]
fn a_peer_is_kept_and_another_certificate_under_its_name_is_read_from_the_start() {
    use super::peers::{PeerConfig, Share};
    use std::collections::BTreeMap;
    let engine = engines()[0];
    let pem = || {
        rcgen::generate_simple_self_signed(vec!["replica.invalid".to_string()])
            .unwrap()
            .cert
            .pem()
    };
    let (one, two) = (pem(), pem());
    let config = |anchor: &str| PeerConfig {
        anchor: anchor.to_string(),
        addresses: vec!["192.0.2.7:8081".to_string()],
        collections: BTreeMap::from([(
            C.to_string(),
            Share {
                serve: true,
                pull: false,
            },
        )]),
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let a = open_at(tmp.path(), engine, true);
    a.create_collection(C).unwrap();
    a.enable_replication(C, Admit::All, None, None).unwrap();
    let (_tb, b) = replica(engine);
    b.insert_document(C, json!({"_id": "one"})).unwrap();

    let put = a.put_peer("b", config(&one)).unwrap();
    assert_eq!((put.name.as_str(), put.anchor.len()), ("b", 64));
    assert_eq!(put.addresses, ["192.0.2.7:8081"]);
    let share = &put.collections[C];
    assert_eq!(
        (
            share.serve,
            share.pull,
            share.checkpoint,
            share.link.is_none()
        ),
        (true, false, Some(0), true)
    );
    let read_to = |storage: &Storage| storage.peer_status("b").unwrap().collections[C].checkpoint;
    pull(&a, &b, "b");
    assert_eq!(read_to(&a), Some(1));
    // The same certificate again: what was read is kept. Another one:
    // another replica, read from its start.
    let again = a.put_peer("b", config(&one)).unwrap();
    assert_eq!((again.anchor == put.anchor, read_to(&a)), (true, Some(1)));
    let other = a.put_peer("b", config(&two)).unwrap();
    assert_ne!(other.anchor, put.anchor);
    assert_eq!(read_to(&a), Some(0));
    assert!(a.replication_status(C).unwrap().pulls.is_empty());
    pull(&a, &b, "b");
    assert_eq!(read_to(&a), Some(1));

    drop(a);
    let a = open_at(tmp.path(), engine, true);
    let kept = a.peers_status().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        (kept[0].anchor == other.anchor, read_to(&a)),
        (true, Some(1))
    );

    a.remove_peer("b").unwrap();
    assert!(a.replication_status(C).unwrap().pulls.is_empty());
    for gone in [a.peer_status("b").err(), a.remove_peer("b").err()] {
        assert!(matches!(gone, Some(AppError::PeerNotFound(_))), "{gone:?}");
    }
    assert!(a.peers_status().unwrap().is_empty());
    drop(a);
    let a = open_at(tmp.path(), engine, true);
    assert!(a.peers_status().unwrap().is_empty());

    // What does not read is refused, and nothing is kept of it.
    let refused = |name: &str, config: PeerConfig| {
        let refused = a.put_peer(name, config);
        assert!(
            matches!(refused, Err(AppError::InvalidReplication(_))),
            "{name}: {refused:?}"
        );
    };
    refused("b", config("no certificate"));
    refused("b", config(&format!("{one}{two}")));
    refused("b", config(""));
    refused("a/b", config(&one));
    refused("", config(&one));
    refused(&"n".repeat(129), config(&one));
    let mut many = config(&one);
    many.addresses = vec!["192.0.2.7:8081".to_string(); 17];
    refused("b", many);
    let mut nowhere = config(&one);
    nowhere.addresses = vec!["nowhere".to_string()];
    refused("b", nowhere);
    let mut unnamed = config(&one);
    unnamed
        .collections
        .insert("a/b".to_string(), Share::default());
    refused("b", unnamed);
    assert!(a.peers_status().unwrap().is_empty());
    let mut sixteen = config(&one);
    sixteen.addresses = vec!["192.0.2.7:8081".to_string(); 16];
    a.put_peer(&"n".repeat(128), sixteen).unwrap();

    // Without `--replication` there are no peers to speak of.
    let apart = tempfile::TempDir::new().unwrap();
    let off = open_at(apart.path(), engine, false);
    for said in [
        off.put_peer("b", config(&one)).err(),
        off.peers_status().err(),
        off.peer_status("b").err(),
        off.remove_peer("b").err(),
    ] {
        assert!(matches!(said, Some(AppError::ReplicationOff)), "{said:?}");
    }
}
