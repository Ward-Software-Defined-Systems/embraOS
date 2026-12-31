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
//! after it, and before a name is given to a new session. A name that an
//! earlier release gave out again has the calls of both sessions, and there
//! the earlier one's go.
//!
//! So a call is recorded under the session it ran in and under nothing else:
//! what stands under another word is gone within the hour.

use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use serde_json::{Value, json};

use super::{SESSION_DELETE_RETENTION_DAYS, SessionMeta, SessionStore};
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

/// Removes the tool calls on record under `names` for which `which` holds
/// as well, a filter on their other fields, and says how many. The delete
/// reads the whole record once, for however many names, so the index on the
/// session is asked first whether it has any.
pub(crate) async fn remove_calls(db: &WardsonDbClient, names: &[&str], which: Value) -> Result<u64> {
    let mut filter = which;
    filter["session"] = json!({"$in": names});
    match db.query(CALLS, &json!({"filter": filter, "fields": ["_id"], "limit": 1})).await {
        Ok(found) if found.is_empty() => return Ok(0),
        Ok(_) => {}
        Err(e) if is_not_found(&e) => return Ok(0),
        Err(e) => return Err(e),
    }
    db.delete_by_query(CALLS, &filter).await
}

/// Starts the brain's look at the record, for the life of the brain: now,
/// and every hour. In the background, since a brain has half a minute to
/// start and the first look on this release can find months of calls.
/// `store` is the running service's: a look writes on a session's record,
/// under the lock that its turns take.
pub(crate) fn keep_looking(store: SessionStore) {
    crate::proactive::supervise("removed sessions", move || {
        let store = store.clone();
        async move {
            loop {
                look(&store).await;
                tokio::time::sleep(LOOK_EVERY).await;
            }
        }
    });
}

/// Removes the calls of every session that is there no more. One that cannot
/// be looked up keeps its calls until a look can tell.
///
/// A session of such a name can be made while this goes on, and its calls
/// start after the look did: none of those is taken. One that is dated an
/// hour ahead and more is no such call, but one from under a clock that was
/// ahead.
pub(super) async fn look(store: &SessionStore) {
    let db = &store.db;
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
    for name in names.iter().filter_map(Value::as_str) {
        if is_removed(db, name).await {
            gone.push(name);
        } else if let Ok(Some(meta)) = store.get_meta(name).await
            && !meta.own_calls
        {
            tell_apart(store, &meta).await;
        }
    }
    if gone.is_empty() {
        return;
    }
    let which = json!({"$or": [
        {"started_at": {"$lt": began.to_rfc3339()}},
        {"started_at": {"$gt": (began + chrono::Duration::hours(1)).to_rfc3339()}},
    ]});
    match remove_calls(db, &gone, which).await {
        Ok(0) => {}
        Ok(calls) => tracing::info!(target: "sessions", calls, "the tool calls of sessions that are there no more are removed: {}", said(&gone)),
        Err(e) => tracing::warn!(target: "sessions", error = %e, "the tool calls of sessions that are there no more could not be removed, and the next look tries again: {}", said(&gone)),
    }
}

/// Removes the calls that an earlier session of the name left under `meta`'s,
/// and notes on its record that the rest are its own. A release up to
/// `v0.39.0-phase2` gave a name out again with them on it.
///
/// A name is free a week after its session was deleted, so what that session
/// left is dated a week and more before this one was made, and nothing under
/// the name is dated in that week ([`SESSION_DELETE_RETENTION_DAYS`]). A call
/// of its own is dated before it only where the session was made under a
/// clock that was ahead: its last turn is then dated before its making, or a
/// call in that week is its own. Such a session keeps everything, since the
/// two cannot be told apart there; one that lay idle through that week and
/// was used after it shows neither.
async fn tell_apart(store: &SessionStore, meta: &SessionMeta) {
    let before = meta.created_at - chrono::Duration::days(SESSION_DELETE_RETENTION_DAYS as i64);
    let in_that_week = json!({"filter": {"session": meta.name, "started_at": {"$gte": before.to_rfc3339(), "$lt": meta.created_at.to_rfc3339()}}, "fields": ["_id"], "limit": 1});
    let removed = if meta.last_active < meta.created_at {
        Ok(0)
    } else {
        match store.db.query(CALLS, &in_that_week).await {
            Ok(own) if own.is_empty() => remove_calls(&store.db, &[&meta.name], json!({"started_at": {"$lt": before.to_rfc3339()}})).await,
            Ok(_) => Ok(0),
            Err(e) => Err(e),
        }
    };
    match removed {
        Ok(calls) => {
            if calls > 0 {
                tracing::info!(target: "sessions", session = %meta.name, calls, "the tool calls of an earlier session of this name are removed");
            }
            if let Err(e) = store.rewrite_meta(&meta.name, |meta| meta.own_calls = true).await {
                tracing::warn!(target: "sessions", session = %meta.name, error = %e, "that the tool calls on record are this session's own could not be noted: the next look asks again");
            }
        }
        Err(e) => tracing::warn!(target: "sessions", session = %meta.name, error = %e, "whether an earlier session of this name left tool calls could not be settled: the next look asks again"),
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
    use crate::sessions::SessionManager;

    /// One call of `session` on record, `back` minutes ago.
    fn call(mem: &MemDb, session: &str, back: i64) {
        mem.put(CALLS, json!({"session": session, "tool_name": "file_read", "started_at": (Utc::now() - chrono::Duration::minutes(back)).to_rfc3339()}));
    }

    /// Two calls on record under `session`, the first an hour old.
    fn calls(mem: &MemDb, session: &str) {
        call(mem, session, 60);
        call(mem, session, 1);
    }

    const DAY: i64 = 24 * 60;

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

    /// Sessions that were made two hours ago, each with two calls since.
    async fn store_with(names: &[&str], db: &WardsonDbClient, mem: &MemDb) -> SessionStore {
        let store = SessionManager::new(db.clone()).store();
        for name in names {
            store.create(name).await.unwrap();
            change_record(mem, name, |record| {
                record["created_at"] = json!((Utc::now() - chrono::Duration::hours(2)).to_rfc3339());
            });
            calls(mem, name);
        }
        store
    }

    /// `name`'s record as a release up to v0.39.0 left it, or as it is
    /// after `change`.
    fn change_record(mem: &MemDb, name: &str, change: impl FnOnce(&mut serde_json::Map<String, Value>)) {
        let collection = format!("sessions.{name}.meta");
        let mut record = mem.docs(&collection).remove(0);
        change(record.as_object_mut().unwrap());
        mem.put(&collection, record);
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
        look(&store).await;
        assert_eq!(left(&mem).len(), 14, "each of the others can still be restored, or was never deleted");
        assert!(!left(&mem).iter().any(|name| name.starts_with("old")), "of these nothing else was left");

        time_is_over(&mem, "over");
        // The record went first, and the history is still marked.
        mem.clear("sessions.half.meta");
        time_is_over(&mem, "unread");
        mem.fail("sessions.unread.meta", true);
        mem.clear("sessions.bare.meta");
        // Made while the look goes on, by a new session of the name; and one
        // from when the machine's clock was a month ahead.
        call(&mem, "over", -1);
        call(&mem, "over", -30 * DAY);
        look(&store).await;
        assert_eq!(left(&mem), ["back", "back", "bare", "bare", "deleted", "deleted", "kept", "kept", "over", "unread", "unread"]);
        mem.fail("sessions.unread.meta", false);
        look(&store).await;
        assert_eq!(left(&mem), ["back", "back", "bare", "bare", "deleted", "deleted", "kept", "kept", "over"], "seen by the next look");

        // A look that cannot read the names, or cannot delete, leaves
        // everything for the next.
        time_is_over(&mem, "deleted");
        for skip in [0, 2] {
            mem.fail_calls(CALLS, skip, 1);
            look(&store).await;
            assert_eq!(left(&mem).len(), 9, "{skip}");
        }
        look(&store).await;
        assert_eq!(left(&mem), ["back", "back", "bare", "bare", "kept", "kept", "over"]);
    }

    /// The name of a removed session can be given to a new one before a look
    /// has come by, and a name of which nothing else is left as well. The
    /// new one does not begin with the other's calls. A record that does not
    /// answer keeps no session from being made: it has the other's calls
    /// until the next look.
    #[tokio::test]
    async fn a_new_session_of_the_name_has_its_own_calls_and_keeps_them() {
        let (_server, mem, db) = MemDb::start().await;
        let store = store_with(&["again"], &db, &mem).await;
        store.soft_delete("again", "done with it").await.unwrap();
        time_is_over(&mem, "again");
        calls(&mem, "older");
        for name in ["again", "older"] {
            assert!(store.create(name).await.unwrap().own_calls);
        }
        assert!(left(&mem).is_empty());

        // The question fails, and then the delete behind it.
        for (name, answered) in [("question", 0), ("delete", 1)] {
            call(&mem, name, 9 * DAY);
            mem.fail_calls(CALLS, answered, 1);
            assert!(!store.create(name).await.expect("the session is made all the same").own_calls);
            for _ in 0..2 {
                call(&mem, name, 0);
            }
        }
        assert_eq!(left(&mem).len(), 6);
        look(&store).await;
        assert_eq!(left(&mem), ["delete", "delete", "question", "question"], "its own stay");
    }

    /// A session carries the provider it was made under, and one without
    /// counts as Anthropic's: under another provider it could never be
    /// attached again. None is made while the configuration cannot be read.
    #[tokio::test]
    async fn no_session_is_made_for_a_provider_that_could_not_be_read() {
        let (_server, mem, db) = MemDb::start().await;
        let mut config = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
        config["_id"] = json!("config");
        config["api_provider"] = json!("gemini");
        mem.put("config.system", config);
        let store = SessionManager::new(db.clone()).store();
        mem.fail("config.system", true);
        let why = store.create("new").await.unwrap_err().to_string();
        assert!(why.contains("the configuration could not be read"), "{why}");
        assert!(mem.docs("sessions.new.meta").is_empty() && mem.docs("sessions.new.history").is_empty());
        mem.fail("config.system", false);
        assert_eq!(store.create("new").await.unwrap().provider.as_deref(), Some("gemini"));
    }

    /// A release up to v0.39.0 gave a removed session's name out again with
    /// its calls on record. The new session keeps its own, the other's go,
    /// and its record says so from then on: it is told apart once. One that
    /// was made under a clock that was ahead keeps all it has, since a call
    /// that old can be its own: its last turn is dated before it was made, or
    /// a call is dated in the week in which the name was free.
    #[tokio::test]
    async fn a_name_an_earlier_release_gave_out_again_keeps_the_later_sessions_calls_alone() {
        let (server, mem, db) = MemDb::start().await;
        let store = store_with(&["again", "ahead", "caught", "alone"], &db, &mem).await;
        for name in ["again", "ahead", "caught", "alone"] {
            change_record(&mem, name, |record| {
                assert_eq!(record.remove("own_calls"), Some(json!(true)), "a session of this release has none but its own");
            });
        }
        change_record(&mem, "ahead", |record| {
            record["created_at"] = json!((Utc::now() + chrono::Duration::days(60)).to_rfc3339());
        });
        // Deleted eight days ago at the latest, for the name to be free. The
        // calls of `caught` go on from before its making to after it.
        for (name, back) in [("again", 8 * DAY), ("again", 40 * DAY), ("ahead", 8 * DAY), ("caught", 30 * DAY), ("caught", 3 * DAY)] {
            call(&mem, name, back);
        }
        look(&store).await;
        assert_eq!(left(&mem), ["again", "again", "ahead", "ahead", "ahead", "alone", "alone", "caught", "caught", "caught", "caught"]);
        let told_apart = |name: &str| mem.docs(&format!("sessions.{name}.meta"))[0]["own_calls"] == true;
        assert!(["again", "ahead", "caught", "alone"].into_iter().all(told_apart), "each is looked at once");

        // A record that cannot be written is asked again, and one that was
        // told apart is not.
        change_record(&mem, "alone", |record| {
            record.remove("own_calls");
        });
        mem.fail_writes("sessions.alone.meta", true);
        look(&store).await;
        assert!(!told_apart("alone"));
        mem.fail_writes("sessions.alone.meta", false);
        look(&store).await;
        assert!(told_apart("alone"));
        let before = server.received_requests().await.unwrap().len();
        look(&store).await;
        let asked = server.received_requests().await.unwrap();
        assert_eq!(asked.iter().skip(before).filter(|r| r.url.path().starts_with(&format!("/{CALLS}/"))).count(), 1, "the names, and nothing more");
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
            look(&store).await;
        }
        store.create("new").await.unwrap();
        assert_eq!(left(&mem), ["kept", "kept"]);
        let asked: Vec<(String, Value)> = server.received_requests().await.unwrap().iter().skip(before).filter(|r| r.url.path().starts_with(&format!("/{CALLS}/"))).map(|r| (r.url.path().rsplit('/').next().unwrap().to_string(), serde_json::from_slice(&r.body).unwrap())).collect();
        let kinds: Vec<&str> = asked.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(kinds, ["distinct", "query", "_delete_by_query", "distinct", "distinct", "query"], "{asked:?}");
        assert!(asked.iter().filter(|(kind, _)| kind == "distinct").all(|(_, body)| *body == json!({"field": "session", "limit": NAMES_MAX})), "no filter: with one the server reads the documents: {asked:?}");
        assert!(asked.iter().filter(|(kind, _)| kind == "query").all(|(_, body)| body["filter"]["session"]["$in"].is_array() && body["limit"] == 1 && body["fields"] == json!(["_id"])), "{asked:?}");

        // An instance on which no tool ever ran has no record.
        mem.drop_collection(CALLS);
        look(&store).await;
        assert_eq!(remove_calls(&db, &["over"], json!({})).await.unwrap(), 0);
    }

    #[test]
    fn a_line_of_the_log_names_the_first_sessions_and_counts_the_rest() {
        assert_eq!(said(&["a", "b"]), "a, b");
        let many: Vec<String> = (0..NAMES_SAID + 3).map(|n| format!("s{n}")).collect();
        let line = said(&many.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(line.starts_with("s0, s1, ") && line.ends_with(", s19 and 3 more"), "{line}");
    }
}
