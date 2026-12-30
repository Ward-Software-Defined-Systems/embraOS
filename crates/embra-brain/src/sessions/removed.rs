//! What stays behind once the database has removed a deleted session.
//!
//! The session's documents go by their retention when its grace period is
//! over (`SessionStore::schedule_reaping`), and its collections stand empty
//! until the next boot drops them. Its tool calls are on record in a
//! collection that all sessions share, and that one has no retention: for
//! one the database would read the whole collection every minute. So the
//! brain removes the calls itself. It takes the names that stand on the
//! record, looks each one up, and removes the calls of every session that is
//! there no more, whichever release removed it: at its start, every hour
//! after it, and before a name is given to a new session.
//!
//! So a call is recorded under the session it ran in and under nothing else:
//! what stands under another word is gone within the hour.

use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::json;

use crate::db::WardsonDbClient;
use crate::db::error::{is_invalid_name, is_not_found};

/// Where the tool calls of every session are on record.
pub(crate) const CALLS: &str = "tools.turn_trace";

/// How often the brain looks for calls of sessions that are there no more.
pub(crate) const LOOK_EVERY: Duration = Duration::from_secs(60 * 60);

/// The most names a look takes from the record.
const NAMES_MAX: usize = 100_000;

/// The most names one line of the log carries.
const NAMES_SAID: usize = 20;

/// Whether nothing is left of a session but its collections, if those: its
/// record is gone, and its history is gone or still marked as deleted. The
/// database removes the documents one collection at a time. A look that
/// fails says nothing: `false`.
pub(crate) async fn is_removed(db: &WardsonDbClient, name: &str) -> bool {
    let first = |of: &str| {
        let collection = format!("sessions.{name}.{of}");
        async move {
            match db.query(&collection, &super::deletion_mark_query()).await {
                Ok(docs) => Some(docs.into_iter().next()),
                Err(e) if is_not_found(&e) || is_invalid_name(&e) => Some(None),
                Err(_) => None,
            }
        }
    };
    matches!(first("meta").await, Some(None)) && first("history").await.is_some_and(|doc| doc.is_none_or(|doc| doc["deleted_at"].is_string()))
}

/// Removes the tool calls on record under `names`, all of them or those that
/// started before `before`, and says how many. The delete reads the whole
/// record once, for however many names, so the index on the session is asked
/// first whether it has any.
pub(crate) async fn remove_calls(db: &WardsonDbClient, names: &[&str], before: Option<DateTime<Utc>>) -> Result<u64> {
    let mut filter = json!({"session": {"$in": names}});
    if let Some(before) = before {
        filter["started_at"] = json!({"$lt": before.to_rfc3339()});
    }
    match db.query(CALLS, &json!({"filter": filter, "fields": ["_id"], "limit": 1})).await {
        Ok(found) if found.is_empty() => return Ok(0),
        Ok(_) => {}
        Err(e) if is_not_found(&e) => return Ok(0),
        Err(e) => return Err(e),
    }
    db.delete_by_query(CALLS, &filter).await
}

/// Removes the calls of every session that is there no more. One that cannot
/// be looked up keeps its calls until a look can tell. A session of such a
/// name can be made while this goes on, so it takes no call that started
/// after it did.
pub(crate) async fn look(db: &WardsonDbClient) {
    let began = Utc::now();
    let (names, more) = match db.distinct(CALLS, "session", NAMES_MAX).await {
        Ok(found) => found,
        // No tool has run on this instance.
        Err(e) if is_not_found(&e) => return,
        Err(e) => {
            tracing::warn!(target: "sessions", error = %e, "which sessions have tool calls on record could not be read: the next look is in an hour");
            return;
        }
    };
    if more {
        tracing::warn!(target: "wardsondb::window", collection = CALLS, limit = NAMES_MAX, "more sessions than this have tool calls on record: those behind them are not looked up");
    }
    let mut gone = Vec::new();
    for name in names.iter().filter_map(serde_json::Value::as_str) {
        if is_removed(db, name).await {
            gone.push(name);
        }
    }
    if gone.is_empty() {
        return;
    }
    match remove_calls(db, &gone, Some(began)).await {
        Ok(0) => {}
        Ok(calls) => tracing::info!(target: "sessions", calls, "the tool calls of sessions that are there no more are removed: {}", said(&gone)),
        Err(e) => tracing::warn!(target: "sessions", error = %e, "the tool calls of sessions that are there no more could not be removed, and the next look tries again: {}", said(&gone)),
    }
}

/// `names` in a line of the log: the first of them, and how many more.
fn said(names: &[&str]) -> String {
    let first = names[..names.len().min(NAMES_SAID)].join(", ");
    match names.len().saturating_sub(NAMES_SAID) {
        0 => first,
        more => format!("{first} and {more} more"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::mem::MemDb;
    use crate::sessions::{SessionManager, SessionStore};

    /// Two calls on record under `session`, the first an hour old.
    fn calls(mem: &MemDb, session: &str) {
        let now = Utc::now();
        for (back, tool) in [(60, "file_read"), (1, "git_status")] {
            mem.put(CALLS, json!({"session": session, "tool_name": tool, "started_at": (now - chrono::Duration::minutes(back)).to_rfc3339()}));
        }
    }

    /// The sessions that have calls on record, each named once for each.
    fn left(mem: &MemDb) -> Vec<String> {
        let mut names: Vec<String> = mem.docs(CALLS).iter().map(|doc| doc["session"].as_str().unwrap().to_string()).collect();
        names.sort();
        names
    }

    /// The documents of a deleted session, as the database leaves them once
    /// the session's time is over.
    fn time_is_over(mem: &MemDb, name: &str) {
        for of in ["meta", "history"] {
            mem.clear(&format!("sessions.{name}.{of}"));
        }
    }

    async fn store_with(names: &[&str], db: &WardsonDbClient, mem: &MemDb) -> SessionStore {
        let store = SessionManager::new(db.clone()).store();
        for name in names {
            store.create(name).await.unwrap();
            calls(mem, name);
        }
        store
    }

    /// A deleted session keeps its calls as long as it can be restored, and
    /// they go once the database has removed it, with its collections or
    /// without them, as an earlier release left them. No other session's go
    /// with them: not one that was restored, and not one whose record cannot
    /// be read or is missing beside a history that nobody deleted.
    #[tokio::test]
    async fn a_removed_sessions_tool_calls_go_and_no_other_sessions_do() {
        let (_server, mem, db) = MemDb::start().await;
        let store = store_with(&["kept", "back", "deleted", "over", "half", "unread", "bare"], &db, &mem).await;
        for name in ["back", "deleted", "over", "half", "unread"] {
            store.soft_delete(name, "done with it").await.unwrap();
        }
        store.restore("back").await.unwrap();
        for name in ["older", "oldest"] {
            calls(&mem, name);
        }
        assert_eq!(left(&mem).len(), 18);
        look(&db).await;
        assert_eq!(left(&mem).len(), 14, "each of the others can still be restored, or was never deleted");
        assert!(!left(&mem).iter().any(|name| name.starts_with("old")), "of these nothing else was left");

        time_is_over(&mem, "over");
        // The record went first, and the history is still marked.
        mem.clear("sessions.half.meta");
        time_is_over(&mem, "unread");
        mem.fail("sessions.unread.meta", true);
        mem.clear("sessions.bare.meta");
        // Made while the look goes on, by a new session of the name.
        mem.put(CALLS, json!({"session": "over", "tool_name": "recall", "started_at": (Utc::now() + chrono::Duration::minutes(1)).to_rfc3339()}));
        look(&db).await;
        assert_eq!(left(&mem), ["back", "back", "bare", "bare", "deleted", "deleted", "kept", "kept", "over", "unread", "unread"]);
        mem.fail("sessions.unread.meta", false);
        look(&db).await;
        assert_eq!(left(&mem), ["back", "back", "bare", "bare", "deleted", "deleted", "kept", "kept", "over"], "seen by the next look");

        // A look that cannot read the names, or cannot delete, leaves
        // everything for the next.
        time_is_over(&mem, "deleted");
        for skip in [0, 2] {
            mem.fail_calls(CALLS, skip, 1);
            look(&db).await;
            assert_eq!(left(&mem).len(), 9, "{skip}");
        }
        look(&db).await;
        assert_eq!(left(&mem), ["back", "back", "bare", "bare", "kept", "kept", "over"]);
    }

    /// The name of a removed session can be given to a new one before a look
    /// has come by. The new one does not begin with the other's calls, and
    /// no look that began before it takes its own.
    #[tokio::test]
    async fn a_new_session_of_the_name_has_its_own_calls_and_keeps_them() {
        let (_server, mem, db) = MemDb::start().await;
        let store = store_with(&["again"], &db, &mem).await;
        store.soft_delete("again", "done with it").await.unwrap();
        time_is_over(&mem, "again");

        // The delete fails: the name is not given out with the calls on it.
        mem.fail_calls(CALLS, 1, 1);
        let why = store.create("again").await.expect_err("its calls are still there").to_string();
        assert!(why.contains("tool calls") && !store.session_exists("again").await.unwrap(), "{why}");
        assert_eq!(left(&mem).len(), 2);

        store.create("again").await.expect("and when it is asked for once more");
        assert!(left(&mem).is_empty());

        // The same for a name of which nothing else is left.
        calls(&mem, "older");
        store.create("older").await.unwrap();
        assert!(left(&mem).is_empty());

        // A look that saw nothing of the session, and gets to its calls when
        // there is one again.
        let began = Utc::now() - chrono::Duration::minutes(30);
        calls(&mem, "again");
        assert_eq!(remove_calls(&db, &["again"], Some(began)).await.unwrap(), 1, "the one from before it began");
        assert_eq!(left(&mem).len(), 1);
    }

    /// The delete reads the whole record: once for all the sessions a look
    /// finds, and not where nothing is to be removed. A look and a new
    /// session cost a question by the index then.
    #[tokio::test]
    async fn the_whole_record_is_read_only_where_there_is_a_call_to_remove() {
        let (server, mem, db) = MemDb::start().await;
        let store = store_with(&["kept"], &db, &mem).await;
        for name in ["over", "older", "oldest"] {
            calls(&mem, name);
        }
        let before = server.received_requests().await.unwrap().len();
        for _ in 0..3 {
            look(&db).await;
        }
        store.create("new").await.unwrap();
        assert_eq!(left(&mem), ["kept", "kept"]);
        let asked: Vec<(String, serde_json::Value)> = server.received_requests().await.unwrap().iter().skip(before).filter(|r| r.url.path().starts_with(&format!("/{CALLS}/"))).map(|r| (r.url.path().rsplit('/').next().unwrap().to_string(), serde_json::from_slice(&r.body).unwrap())).collect();
        let kinds: Vec<&str> = asked.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(kinds, ["distinct", "query", "_delete_by_query", "distinct", "distinct", "query"], "{asked:?}");
        assert!(asked.iter().filter(|(kind, _)| kind == "distinct").all(|(_, body)| *body == json!({"field": "session", "limit": NAMES_MAX})), "no filter: with one the server reads the documents: {asked:?}");
        assert!(asked.iter().filter(|(kind, _)| kind == "query").all(|(_, body)| body["filter"]["session"]["$in"].is_array() && body["limit"] == 1 && body["fields"] == json!(["_id"])), "{asked:?}");

        // An instance on which no tool ever ran has no record.
        mem.drop_collection(CALLS);
        look(&db).await;
        assert_eq!(remove_calls(&db, &["over"], None).await.unwrap(), 0);
    }

    #[test]
    fn a_line_of_the_log_names_the_first_sessions_and_counts_the_rest() {
        assert_eq!(said(&["a", "b"]), "a, b");
        let many: Vec<String> = (0..NAMES_SAID + 3).map(|n| format!("s{n}")).collect();
        let line = said(&many.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(line.starts_with("s0, s1, ") && line.ends_with(", s19 and 3 more"), "{line}");
    }
}
