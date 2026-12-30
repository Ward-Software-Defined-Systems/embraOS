//! What stays behind once the database has removed a deleted session.
//!
//! The session's documents go by their retention when its grace period is
//! over (`SessionStore::schedule_reaping`), and its collections stand empty
//! until the next boot drops them. Its tool calls are on record in a
//! collection that all sessions share, and that one has no retention: for
//! one the database would read the whole collection every minute. So the
//! brain removes the calls itself, by the session's name, once nothing else
//! is left of the session: at an hourly look, at a boot, and before the name
//! is given to a new session.

use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::json;

use crate::db::WardsonDbClient;
use crate::db::error::{is_invalid_name, is_not_found};

/// Where the tool calls of every session are on record.
pub(crate) const CALLS: &str = "tools.turn_trace";

/// How often the brain looks for sessions that the database has removed.
pub(crate) const LOOK_EVERY: Duration = Duration::from_secs(60 * 60);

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

/// Removes the tool calls on record under `name`, all of them or those that
/// started before `before`, and says how many. The delete reads the whole
/// record, so the index on the session is asked first whether it has any.
pub(crate) async fn remove_calls(db: &WardsonDbClient, name: &str, before: Option<DateTime<Utc>>) -> Result<u64> {
    let mut filter = json!({"session": name});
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

/// The hourly look: the calls of every session that the database has removed
/// since the last one. A session of the same name can begin while it looks,
/// so it takes no call that started after it did.
pub(crate) async fn look(db: &WardsonDbClient) {
    let began = Utc::now();
    let collections = match db.list_collections().await {
        Ok(collections) => collections,
        Err(e) => {
            tracing::warn!(target: "sessions", error = %e, "whether a deleted session's time is over could not be seen: the next look is in an hour");
            return;
        }
    };
    for name in collections.iter().filter_map(|name| name.strip_prefix("sessions.")?.strip_suffix(".meta")) {
        if !is_removed(db, name).await {
            continue;
        }
        match remove_calls(db, name, Some(began)).await {
            Ok(0) => {}
            Ok(calls) => tracing::info!(target: "sessions", session = %name, calls, "a deleted session's time is over: its tool calls are removed as well"),
            Err(e) => tracing::warn!(target: "sessions", session = %name, error = %e, "a deleted session's time is over, and its tool calls could not be removed: the next look tries again"),
        }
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
    /// they go once the database has removed it. No other session's go with
    /// them: not one that was restored, and not one whose record cannot be
    /// read or is missing beside a history that nobody deleted.
    #[tokio::test]
    async fn a_removed_sessions_tool_calls_go_and_no_other_sessions_do() {
        let (_server, mem, db) = MemDb::start().await;
        let store = store_with(&["kept", "back", "deleted", "over", "half", "unread", "bare"], &db, &mem).await;
        for name in ["back", "deleted", "over", "half", "unread"] {
            store.soft_delete(name, "done with it").await.unwrap();
        }
        store.restore("back").await.unwrap();
        look(&db).await;
        assert_eq!(left(&mem).len(), 14, "each can still be restored, or was never deleted");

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

        // A look that saw nothing of the session, and gets to its calls when
        // there is one again.
        let began = Utc::now() - chrono::Duration::minutes(30);
        calls(&mem, "again");
        assert_eq!(remove_calls(&db, "again", Some(began)).await.unwrap(), 1, "the one from before it began");
        assert_eq!(left(&mem).len(), 1);
    }

    /// The delete reads the whole record, and a removed session is found by
    /// every look until the next boot: one without a call on record costs a
    /// question by the index and no more.
    #[tokio::test]
    async fn the_whole_record_is_read_only_where_there_is_a_call_to_remove() {
        let (server, mem, db) = MemDb::start().await;
        let store = store_with(&["over"], &db, &mem).await;
        store.soft_delete("over", "done with it").await.unwrap();
        time_is_over(&mem, "over");
        for _ in 0..3 {
            look(&db).await;
        }
        let asked: Vec<(String, serde_json::Value)> = server.received_requests().await.unwrap().iter().filter(|r| r.url.path().starts_with(&format!("/{CALLS}/"))).map(|r| (r.url.path().to_string(), serde_json::from_slice(&r.body).unwrap())).collect();
        assert_eq!(asked.iter().filter(|(path, _)| path.ends_with("/_delete_by_query")).count(), 1, "{asked:?}");
        let questions: Vec<_> = asked.iter().filter(|(path, _)| path.ends_with("/query")).collect();
        assert_eq!(questions.len(), 3);
        assert!(questions.iter().all(|(_, body)| body["filter"]["session"] == "over" && body["limit"] == 1 && body["fields"] == json!(["_id"])), "{questions:?}");

        // An instance on which no tool ever ran has no record.
        mem.drop_collection(CALLS);
        assert_eq!(remove_calls(&db, "over", None).await.unwrap(), 0);
    }
}
