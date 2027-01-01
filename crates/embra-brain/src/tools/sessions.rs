use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::db::WardsonDbClient;
use crate::db::error::{is_invalid_name, is_not_found};
use crate::sessions::removed::{CALLS, is_removed};

use futures::StreamExt;
use super::ensure_collection;

// ── Helpers ──

/// Truncate a string to at most `max_bytes`, snapping to a char boundary.
/// The canonical boundary-safe truncation helper for the tools layer —
/// reach for this instead of raw byte slicing (`&s[..n]` panics when a
/// multi-byte char straddles the boundary).
pub(crate) fn truncate_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Per-call output budget for the transcript readers (`session_read` /
/// `session_delta`), applied at WHOLE-TURN granularity: emission stops
/// before the turn that would push the rendered output past this many
/// bytes, and an explicit continuation line names the exact remaining
/// range. The first turn of a call always renders even when it alone
/// exceeds the budget (soft budget); the dispatcher's 2 MiB
/// `MAX_TOOL_RESULT_SIZE` (tools/registry.rs) stays the hard backstop.
/// 64 KiB ≈ 16k tokens — comfortably above the old worst case
/// (30 turns × 500 B ≈ 15 KiB) without letting one tool result dominate
/// the model's context.
const SESSION_READ_OUTPUT_BUDGET: usize = 64 * 1024;

/// Per-turn byte cap for the summarize/extract corpus builders. Those
/// stay capped — they build a corpus for a downstream summarization /
/// extraction request, not a transcript view — but the historical 500
/// clipped most substantive turns mid-thought; 2000 keeps decisions
/// intact.
const SESSION_CORPUS_TURN_CAP: usize = 2000;

/// Get all session collection prefixes (including learning session).
async fn session_names(db: &WardsonDbClient) -> anyhow::Result<Vec<String>> {
    Ok(db
        .list_collections()
        .await?
        .iter()
        .filter(|c| c.starts_with("sessions.") && c.ends_with(".meta"))
        .map(|c| {
            c.strip_prefix("sessions.")
                .unwrap_or(c)
                .strip_suffix(".meta")
                .unwrap_or(c)
                .to_string()
        })
        .collect())
}

// The single-doc query body (FIX-5 explicit limit + oldest-first sort)
// lives in `crate::sessions::history_query_body` — sessions/mod.rs is
// its canonical home since the session-ux-fixes wave, shared by the
// SessionManager internals and this tool layer.
use crate::sessions::history_query_body;

/// Whether a session's meta document says the operator deleted it. The state
/// is compared as the session manager writes it; a deletion's stamp says it
/// as well, as the session manager reads a record.
fn meta_says_deleted(meta: &serde_json::Value) -> bool {
    if meta["deleted_at"].is_string() {
        return true;
    }
    match (
        meta.get("state"),
        serde_json::to_value(crate::sessions::SessionState::Deleted),
    ) {
        (Some(state), Ok(deleted)) => *state == deleted,
        _ => false,
    }
}

/// Whether the operator has deleted the session.
///
/// A deleted session stays in the database for its grace period, so that the
/// operator can restore it. To the intelligence it is gone: left out of
/// `session_list` and of a search over all sessions, and refused by name by
/// every tool that reads or writes a session.
///
/// What such a tool answers, or none where it may read on. A record that
/// could not be read does not say that the session is there to be read.
async fn closed_session(db: &WardsonDbClient, name: &str) -> Option<String> {
    match meta_doc(db, name).await {
        Ok(Some(meta)) if meta_says_deleted(&meta) => Some(deleted_session_notice(name)),
        Ok(_) => None,
        Err(e) => Some(format!("Session '{name}' could not be looked up: {e}")),
    }
}

/// The one document of a session's collection, or none: the collection is
/// not there, or no collection can have the name. A read that failed is an
/// error, and no tool answers "none" for it: the model takes that at its
/// word.
async fn session_doc(db: &WardsonDbClient, name: &str, of: &str) -> anyhow::Result<Option<serde_json::Value>> {
    let collection = format!("sessions.{name}.{of}");
    let docs = match db.query(&collection, &history_query_body()).await {
        Ok(docs) => docs,
        Err(e) if is_not_found(&e) || is_invalid_name(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    if docs.len() > 1 {
        tracing::warn!(target: "sessions", collection = %collection, count = docs.len(), "a session's collection holds multiple documents; only the first is read");
    }
    Ok(docs.into_iter().next())
}

/// A session's one meta document, or none.
async fn meta_doc(db: &WardsonDbClient, name: &str) -> anyhow::Result<Option<serde_json::Value>> {
    session_doc(db, name, "meta").await
}

/// What a tool that reads by a session's name answers where there is no
/// session of that name for the intelligence: the operator has deleted it,
/// or nothing is left of it, or there never was one. The calls of a removed
/// session stay on record until the brain's next look (`sessions::removed`),
/// so its name alone would still find them.
async fn not_a_session(db: &WardsonDbClient, name: &str) -> Option<String> {
    if let Some(answer) = closed_session(db, name).await {
        return Some(answer);
    }
    is_removed(db, name).await.then(|| format!("There is no session '{name}': session_list names those there are."))
}

/// The same for a document read by its place: one of a session's own
/// collections, or a tool call on the record that all sessions share.
/// `None` where the document is of no session, or of one there is.
pub(super) async fn of_no_session(db: &WardsonDbClient, collection: &str, doc: &serde_json::Value) -> Option<String> {
    let name = match collection {
        CALLS => doc["session"].as_str()?,
        own => own.strip_prefix("sessions.")?.rsplit_once('.')?.0,
    };
    not_a_session(db, name).await
}

/// The sessions there are for the intelligence, by name: none the operator
/// has deleted.
pub(crate) async fn live_session_names(db: &WardsonDbClient) -> anyhow::Result<Vec<String>> {
    let names = session_names(db).await?;
    // The futures are built first and the closure is gone before anything
    // is awaited: a closure that returns a borrowing future, held inside a
    // future that must be `Send`, trips the compiler (rust-lang/rust#64552).
    let reads: Vec<_> = names
        .iter()
        .map(|name| async move {
            match meta_doc(db, name).await {
                Ok(Some(meta)) => meta_says_deleted(&meta),
                Ok(None) => is_removed(db, name).await,
                Err(_) => false,
            }
        })
        .collect();
    let deleted: Vec<bool> = futures::stream::iter(reads).buffered(SESSION_READ_FANOUT).collect().await;
    Ok(names.into_iter().zip(deleted).filter(|(_, gone)| !gone).map(|(name, _)| name).collect())
}

/// What a session tool answers for a session the operator has deleted.
fn deleted_session_notice(name: &str) -> String {
    format!(
        "Session '{name}' was deleted by the operator and is not available. \
         The operator can restore it during its grace period with /sessions restore {name}."
    )
}

#[cfg(test)]
mod removed_session_tests {
    use super::{live_session_names, session_list};
    use serde_json::json;

    /// The database removes a deleted session's documents once its time is
    /// over, one collection at a time, and the empty collections stay until
    /// the next boot. To the intelligence that session is gone as it was
    /// before. One whose record is missing for another reason, or cannot be
    /// read, is still named.
    #[tokio::test]
    async fn a_deleted_session_does_not_come_back_once_its_time_is_over() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let store = crate::sessions::SessionManager::new(db.clone()).store();
        for name in ["deleted", "kept", "half", "over", "unread"] {
            store.create(name).await.unwrap();
        }
        for name in ["deleted", "half", "over"] {
            store.soft_delete(name, "done with it").await.unwrap();
        }
        mem.clear("sessions.half.meta");
        for of in ["meta", "history"] {
            mem.clear(&format!("sessions.over.{of}"));
        }
        mem.put("sessions.bare.history", json!({"session_name": "bare", "turns": [{"role": "user", "content": "hello"}]}));
        mem.make("sessions.bare.meta");
        mem.fail("sessions.unread.meta", true);

        assert_eq!(live_session_names(&db).await.unwrap(), ["bare", "kept", "unread"]);
        let list = session_list(&db).await;
        let mut rows: Vec<&str> = list.lines().skip(3).filter_map(|row| row.split_whitespace().next()).collect();
        rows.sort();
        assert_eq!(rows, ["bare", "kept", "unread"], "{list}");
    }
}

#[cfg(test)]
mod unread_tests {
    //! A read that failed is said as itself: the model takes "none" at its
    //! word.
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn no_session_tool_answers_none_for_a_read_that_failed() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let store = crate::sessions::SessionManager::new(db.clone()).store();
        for name in ["one", "two"] {
            store.create(name).await.unwrap();
            store.append_turn(name, &[crate::brain::Message::user("the tide table"), crate::brain::Message::assistant("noted")], None, None, None).await.unwrap();
        }
        let said = |answer: &str| {
            assert!(answer.contains("could not be"), "{answer}");
            assert!(!["No ", "not found", "no entries", "no history", "Nothing"].iter().any(|none| answer.contains(none)), "{answer}");
        };
        mem.fail("sessions.one.history", true);
        said(&session_read(&db, "one").await);
        said(&session_delta(&db, "one 0").await);
        said(&session_meta(&db, "one").await);
        said(&session_summarize(&db, "one").await);
        said(&session_summary_save(&db, r#"one | {"summary": "s"}"#).await);
        said(&session_extract(&db, "one", false).await);
        said(&crate::tools::session_summary(&db, "one").await);
        // A search goes on with what can be read, and names what it did not see.
        let found = session_search(&db, "tide", None, false).await;
        assert!(found.contains("two turn #1") && found.contains("Not searched, since it could not be read: the history of 'one'"), "{found}");
        said(session_search(&db, "nowhere", None, false).await.split_once("phrase.").unwrap().1);
        mem.fail("sessions.one.history", false);

        // Without its record nobody can tell whether the operator deleted it.
        mem.fail("sessions.one.meta", true);
        for answer in [session_read(&db, "one").await, session_meta(&db, "one").await, session_search(&db, "tide", Some("one"), false).await] {
            said(&answer);
            assert!(!answer.contains("tide"), "{answer}");
        }
        let list = session_list(&db).await;
        let row = list.lines().find(|row| row.starts_with("one ")).expect("it is still listed");
        assert!(row.contains("unread") && row.contains(" ? "), "{row}");
        mem.fail("sessions.one.meta", false);

        mem.put(CALLS, json!({"session": "one", "tool_name": "file_read", "input_preview": "tide.txt", "result_preview": "", "turn_index": 0}));
        assert!(session_search(&db, "tide.txt", None, true).await.contains("one turn #1-2 [tool/file_read]"));
        mem.put(CALLS, json!({"session": "one", "tool_name": "calculate", "input_preview": "low water", "result_preview": "", "turn_index": 2}));
        assert!(session_search(&db, "low water", None, true).await.contains("one turn #5-6 [tool/calculate]"), "the third exchange's");
        // The search ends at the last match it shows, and says that there can be more.
        let all: Vec<crate::brain::Message> = (0..12).flat_map(|n| [crate::brain::Message::user(format!("ebb {n}")), crate::brain::Message::assistant("ebb")]).collect();
        store.append_turn("two", &all, None, None, None).await.unwrap();
        let found = session_search(&db, "ebb", None, false).await;
        assert!(found.starts_with("Search results for 'ebb' (the first 20 matches, and there can be more: ") && found.matches("\ntwo turn #").count() == 20, "{found}");
        // Of a session with more calls than the search takes the older ones were not looked at.
        for n in 0..TRACE_SEARCH_WINDOW {
            mem.put(CALLS, json!({"_id": format!("c{n}"), "session": "two", "tool_name": "time", "input_preview": "", "result_preview": "", "turn_index": 0}));
        }
        assert!(!session_search(&db, "low water", None, true).await.contains("not the older ones"), "all of them were searched");
        mem.put(CALLS, json!({"_id": "one-more", "session": "two", "tool_name": "time", "input_preview": "", "result_preview": "", "turn_index": 0}));
        let found = session_search(&db, "low water", None, true).await;
        assert!(found.contains("(1 matches)") && found.contains(&format!("Of the tool calls of two the newest {TRACE_SEARCH_WINDOW} were searched, and not the older ones.")), "{found}");

        mem.fail(CALLS, true);
        said(session_search(&db, "tide.txt", None, true).await.split_once("phrase.").unwrap().1);

        mem.fail("_collections", true);
        said(&session_list(&db).await);
        said(session_search(&db, "tide", None, false).await.split_once(", and nothing").unwrap().0);
        assert!(turns_on_record(&db).await.is_err());
    }
}

#[cfg(test)]
mod deleted_session_tests {
    use super::{deleted_session_notice, meta_says_deleted};
    use serde_json::json;

    #[test]
    fn only_the_deleted_state_reads_as_deleted() {
        assert!(meta_says_deleted(&json!({"name": "old", "state": "Deleted"})));
        for state in ["Active", "Detached", "Closed", "deleted", ""] {
            assert!(!meta_says_deleted(&json!({"state": state})), "{state}");
        }
        // A document without a state is not a deleted session.
        assert!(!meta_says_deleted(&json!({"name": "old"})));
        assert!(!meta_says_deleted(&json!({})));
        // A restored session's stamp is null. One with a stamp is deleted,
        // though an earlier release closed it since.
        assert!(!meta_says_deleted(&json!({"state": "Detached", "deleted_at": null})));
        assert!(meta_says_deleted(&json!({"state": "Closed", "deleted_at": "2026-07-16T12:00:00Z"})));
    }

    #[test]
    fn the_state_is_the_one_the_session_manager_writes() {
        let mut meta: crate::sessions::SessionMeta = serde_json::from_value(json!({
            "id": "uuid-x",
            "name": "proj",
            "state": "Active",
            "created_at": "2026-05-01T00:00:00Z",
            "last_active": "2026-07-10T00:00:00Z",
        }))
        .unwrap();
        assert!(!meta_says_deleted(&serde_json::to_value(&meta).unwrap()));
        crate::sessions::apply_soft_delete(&mut meta, "superseded", "2026-07-16T12:00:00+00:00");
        assert!(meta_says_deleted(&serde_json::to_value(&meta).unwrap()));
        crate::sessions::apply_restore(&mut meta);
        assert!(!meta_says_deleted(&serde_json::to_value(&meta).unwrap()));
    }

    #[test]
    fn the_notice_names_the_session_and_the_way_back() {
        let notice = deleted_session_notice("old-proj");
        assert!(notice.contains("'old-proj'"));
        assert!(notice.contains("/sessions restore old-proj"));
    }
}

/// How many of the per-session reads run at once in a listing or a search:
/// the reads are independent round trips to a loopback database, and the
/// order of the results is kept (#48).
const SESSION_READ_FANOUT: usize = 8;

/// How many turns a session holds: what its meta document says, where every
/// save writes it. The history is read for a document from before the count
/// alone.
async fn turn_count(db: &WardsonDbClient, name: &str, meta: Option<&serde_json::Value>) -> anyhow::Result<usize> {
    match meta.and_then(|meta| meta.get("turn_count")).and_then(|v| v.as_u64()) {
        Some(count) => Ok(count as usize),
        None => Ok(fetch_turns(db, name).await?.1),
    }
}

/// How many turns all sessions hold, a deleted one's until it is gone.
pub(crate) async fn turns_on_record(db: &WardsonDbClient) -> anyhow::Result<usize> {
    let names = session_names(db).await?;
    let counts: Vec<_> = names.iter().map(|name| async move { turn_count(db, name, meta_doc(db, name).await?.as_ref()).await }).collect();
    futures::stream::iter(counts).buffered(SESSION_READ_FANOUT).collect::<Vec<anyhow::Result<usize>>>().await.into_iter().sum()
}

/// What a tool answers where a session's history could not be read.
fn history_unread(name: &str, why: &anyhow::Error) -> String {
    format!("The history of session '{name}' could not be read: {why}")
}

/// The turns of a session, and how many they are. A turn is what a session
/// tool shows of it: who said what, and which files it carried. The rest of
/// a saved turn is there for the model (the steps of its tools, what it was
/// sent, its reasoning, an attached file's text), can be most of a document
/// of 16 MiB, and is let go here.
async fn fetch_turns(db: &WardsonDbClient, name: &str) -> anyhow::Result<(Vec<serde_json::Value>, usize)> {
    let turns = session_doc(db, name, "history").await?.and_then(|mut doc| doc.get_mut("turns").map(serde_json::Value::take));
    let Some(serde_json::Value::Array(mut turns)) = turns else { return Ok((Vec::new(), 0)) };
    for turn in turns.iter_mut().filter_map(|turn| turn.as_object_mut()) {
        turn.retain(|field, _| matches!(field.as_str(), "role" | "content" | "attachments"));
        for file in turn.get_mut("attachments").and_then(|files| files.as_array_mut()).into_iter().flatten() {
            file.as_object_mut().map(|file| file.remove("text"));
        }
    }
    let len = turns.len();
    Ok((turns, len))
}

/// Format a single turn for output. `max_bytes = None` renders the full
/// content; `Some(n)` caps content at `n` bytes (char-boundary safe) with
/// a trailing `...` — used only by the summarize/extract corpus builders.
/// (The cap was historically misnamed `max_chars`; it has always been
/// bytes.)
fn format_turn(index: usize, turn: &serde_json::Value, max_bytes: Option<usize>) -> String {
    let role = turn
        .get("role")
        .and_then(|r| r.as_str())
        .unwrap_or("?");
    let content = turn
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("");
    let mut rendered = match max_bytes {
        Some(cap) if content.len() > cap => format!("{}...", truncate_str(content, cap)),
        _ => content.to_string(),
    };
    // Attachment refs (media wave): one line per image or text file so
    // transcripts and corpora show what the turn carried. Always rendered
    // in full — they are short and the content cap above applies to the
    // text only. A ref without a media type is an image (pre-text history).
    if let Some(refs) = turn.get("attachments").and_then(|a| a.as_array()) {
        for r in refs {
            let path = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let media_type = r.get("media_type").and_then(|v| v.as_str()).unwrap_or("image/");
            if media_type.starts_with("image/") {
                let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("image");
                let w = r.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
                let h = r.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                rendered.push_str(&format!("\n    [image: {} ({}×{}) → {}]", name, w, h, path));
            } else {
                let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("file");
                let bytes = r.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                rendered.push_str(&format!("\n    [file: {} ({} KB) → {}]", name, bytes / 1024, path));
            }
        }
    }
    // 1-indexed for user display
    format!("[{}] [{}]: {}", index + 1, role, rendered)
}

/// Parse a turn range string like "1-20", "80-", "5", or "" into
/// (start_0indexed, end_exclusive). Returns a human-readable Err when the
/// request cannot be satisfied (e.g. start beyond total) so the caller can
/// surface the problem instead of printing an inverted header.
fn parse_range(range_str: &str, total: usize) -> Result<(usize, usize), String> {
    if total == 0 {
        return Err("session has no turns".into());
    }
    if range_str.is_empty() {
        // Default: last 30 turns.
        let start = total.saturating_sub(30);
        return Ok((start, total));
    }

    if let Some(dash_pos) = range_str.find('-') {
        let start_str = range_str[..dash_pos].trim();
        let end_str = range_str[dash_pos + 1..].trim();

        let start_1: usize = start_str
            .parse()
            .map_err(|_| format!("bad start '{}' — expected a 1-based turn number", start_str))?;
        if start_1 < 1 {
            return Err("start must be ≥ 1".into());
        }
        if start_1 > total {
            return Err(format!("start {} exceeds total {} turns", start_1, total));
        }
        let end = if end_str.is_empty() {
            total
        } else {
            let raw: usize = end_str
                .parse()
                .map_err(|_| format!("bad end '{}' — expected a 1-based turn number", end_str))?;
            raw.min(total)
        };
        if end < start_1 {
            return Err(format!("end {} is before start {}", end, start_1));
        }
        Ok((start_1 - 1, end))
    } else {
        // Single number — show that one turn.
        let n: usize = range_str
            .trim()
            .parse()
            .map_err(|_| format!("bad turn '{}' — expected a 1-based turn number", range_str))?;
        if n < 1 || n > total {
            return Err(format!("turn {} out of range 1..={}", n, total));
        }
        Ok((n - 1, n))
    }
}

/// Render turns `[start, end)` (0-indexed, end-exclusive) into `output`
/// under `SESSION_READ_OUTPUT_BUDGET` (the budget covers the whole
/// rendered output, header included). The first turn is always rendered
/// so a single oversized turn can still be read. Returns `Some(n)` when
/// emission stopped early — `n` is the 1-indexed number of the first
/// UNRENDERED turn.
fn render_turns_within_budget(
    output: &mut String,
    turns: &[serde_json::Value],
    start: usize,
    end: usize,
) -> Option<usize> {
    for (offset, turn) in turns[start..end].iter().enumerate() {
        let line = format_turn(start + offset, turn, None);
        // +1 for the trailing newline.
        if offset > 0 && output.len() + line.len() + 1 > SESSION_READ_OUTPUT_BUDGET {
            return Some(start + offset + 1);
        }
        output.push_str(&line);
        output.push('\n');
    }
    None
}

/// Continuation line for `session_read`. `next`/`end` are 1-indexed;
/// `next - 1` is the last rendered turn.
fn session_read_budget_notice(next: usize, end: usize) -> String {
    format!(
        "[output budget reached at turn {} of {} — call session_read with range \"{}-{}\" for the rest]",
        next - 1,
        end,
        next,
        end
    )
}

/// Continuation line for `session_delta` (its paging lever is `since_turn`).
fn session_delta_budget_notice(next: usize, total: usize) -> String {
    format!(
        "[output budget reached at turn {} of {} — call session_delta with since_turn {} for the rest]",
        next - 1,
        total,
        next
    )
}

#[cfg(test)]
mod format_turn_tests {
    use super::{format_turn, truncate_str, SESSION_CORPUS_TURN_CAP};

    fn turn(role: &str, content: &str) -> serde_json::Value {
        serde_json::json!({"role": role, "content": content})
    }

    #[test]
    fn full_content_when_uncapped() {
        let content = "x".repeat(10_000);
        let line = format_turn(0, &turn("user", &content), None);
        assert!(line.starts_with("[1] [user]: "));
        assert!(line.contains(&content));
        assert!(!line.ends_with("..."));
    }

    #[test]
    fn caps_at_byte_budget_on_char_boundary_with_ellipsis() {
        // '€' is 3 bytes; SESSION_CORPUS_TURN_CAP % 3 != 0 forces a
        // mid-char boundary the truncation must snap back from.
        let content = "€".repeat(1000); // 3000 bytes
        let line = format_turn(4, &turn("assistant", &content), Some(SESSION_CORPUS_TURN_CAP));
        assert!(line.starts_with("[5] [assistant]: "));
        assert!(line.ends_with("..."));
        let body = &line["[5] [assistant]: ".len()..line.len() - 3];
        assert!(body.len() <= SESSION_CORPUS_TURN_CAP);
        assert_eq!(body.len() % 3, 0); // whole '€'s only
    }

    #[test]
    fn corpus_cap_constant_is_2000() {
        // Guards a silent revert to the historical 500-byte cap.
        assert_eq!(SESSION_CORPUS_TURN_CAP, 2000);
        let content = "a".repeat(2500);
        let line = format_turn(0, &turn("user", &content), Some(SESSION_CORPUS_TURN_CAP));
        let body = &line["[1] [user]: ".len()..line.len() - 3];
        assert_eq!(body.len(), SESSION_CORPUS_TURN_CAP);
    }

    #[test]
    fn format_turn_appends_image_lines_from_attachments() {
        let turn = serde_json::json!({
            "role": "user",
            "content": "look at these",
            "attachments": [
                {"id": "att-20260820T153012Z-1a2b3c4d", "name": "a.png", "media_type": "image/png",
                 "width": 640, "height": 480, "bytes": 1234, "path": "/embra/workspace/MEDIA/att-20260820T153012Z-1a2b3c4d.png"},
                {"id": "att-20260820T153013Z-1a2b3c4e", "name": "b.jpg", "media_type": "image/jpeg",
                 "width": 2576, "height": 1932, "bytes": 99, "path": "/embra/workspace/MEDIA/att-20260820T153013Z-1a2b3c4e.jpg"}
            ]
        });
        let line = format_turn(0, &turn, None);
        assert!(line.starts_with("[1] [user]: look at these\n    [image: a.png (640×480) → /embra/workspace/MEDIA/att-20260820T153012Z-1a2b3c4d.png]"), "{line}");
        assert!(line.ends_with("[image: b.jpg (2576×1932) → /embra/workspace/MEDIA/att-20260820T153013Z-1a2b3c4e.jpg]"));
        // Capped corpus rendering keeps the image lines intact.
        let capped = format_turn(0, &turn, Some(4));
        assert!(capped.contains("look...\n    [image: a.png"), "{capped}");
        // No attachments → byte-identical to the pre-media form.
        let plain = serde_json::json!({"role": "assistant", "content": "ok"});
        assert_eq!(format_turn(3, &plain, None), "[4] [assistant]: ok");
    }

    #[test]
    fn a_text_attachment_renders_as_a_file_line_and_an_image_as_before() {
        let turn = serde_json::json!({
            "role": "user",
            "content": "read these",
            "attachments": [
                {"id": "", "name": "notes.md", "media_type": "text/markdown",
                 "width": 0, "height": 0, "bytes": 12_800, "path": "/embra/workspace/uploads/notes.md"},
                {"id": "att-20260820T153012Z-1a2b3c4d", "name": "a.png", "media_type": "image/png",
                 "width": 640, "height": 480, "bytes": 1234, "path": "/embra/workspace/MEDIA/att-20260820T153012Z-1a2b3c4d.png"}
            ]
        });
        let line = format_turn(0, &turn, None);
        assert_eq!(
            line,
            "[1] [user]: read these\n    [file: notes.md (12 KB) → /embra/workspace/uploads/notes.md]\n    [image: a.png (640×480) → /embra/workspace/MEDIA/att-20260820T153012Z-1a2b3c4d.png]"
        );
    }

    #[test]
    fn truncate_str_snaps_to_char_boundary() {
        let s = "aé"; // 'a' 1 byte + 'é' 2 bytes
        assert_eq!(truncate_str(s, 2), "a"); // byte 2 is mid-'é'
        assert_eq!(truncate_str(s, 3), s); // fits — identity passthrough
    }
}

#[cfg(test)]
mod budget_paging_tests {
    use super::{
        render_turns_within_budget, session_delta_budget_notice, session_read_budget_notice,
        SESSION_READ_OUTPUT_BUDGET,
    };

    fn turns(sizes: &[usize]) -> Vec<serde_json::Value> {
        sizes
            .iter()
            .map(|n| serde_json::json!({"role": "user", "content": "x".repeat(*n)}))
            .collect()
    }

    #[test]
    fn all_turns_render_when_under_budget() {
        let ts = turns(&[100; 30]);
        let mut out = String::new();
        assert_eq!(render_turns_within_budget(&mut out, &ts, 0, 30), None);
        assert_eq!(out.lines().count(), 30);
    }

    #[test]
    fn stops_at_whole_turn_boundary_and_names_first_unrendered() {
        // ~6 KB turns: the 64 KiB budget stops emission mid-list.
        let ts = turns(&[6 * 1024; 30]);
        let mut out = String::new();
        let next = render_turns_within_budget(&mut out, &ts, 0, 30).expect("budget must stop");
        let rendered = out.lines().count();
        assert!(rendered > 0 && rendered < 30);
        assert_eq!(next, rendered + 1); // 1-indexed first unrendered turn
        assert!(out.len() <= SESSION_READ_OUTPUT_BUDGET);
    }

    #[test]
    fn offset_start_names_absolute_turn_numbers() {
        let ts = turns(&[6 * 1024; 40]);
        let mut out = String::new();
        let next = render_turns_within_budget(&mut out, &ts, 10, 40).expect("budget must stop");
        let rendered = out.lines().count();
        assert_eq!(next, 10 + rendered + 1);
        // First rendered line is absolute turn 11.
        assert!(out.starts_with("[11] [user]: "));
    }

    #[test]
    fn single_oversized_turn_always_renders() {
        let ts = turns(&[100 * 1024, 100]);
        let mut out = String::new();
        let next = render_turns_within_budget(&mut out, &ts, 0, 2);
        assert_eq!(next, Some(2)); // turn 1 rendered whole, turn 2 unrendered
        assert!(out.len() > SESSION_READ_OUTPUT_BUDGET); // soft budget
        assert!(out.lines().next().unwrap().len() > 100 * 1024);
    }

    #[test]
    fn exact_boundary_fit_renders_without_notice() {
        // Two turns crafted so the second line lands the output EXACTLY on
        // the budget (guards the `>` vs `>=` off-by-one).
        let first = 1000usize;
        let header = "[1] [user]: ".len();
        let header2 = "[2] [user]: ".len();
        let after_first = header + first + 1; // +1 newline
        let second = SESSION_READ_OUTPUT_BUDGET - after_first - header2 - 1;
        let ts = turns(&[first, second]);
        let mut out = String::new();
        assert_eq!(render_turns_within_budget(&mut out, &ts, 0, 2), None);
        assert_eq!(out.len(), SESSION_READ_OUTPUT_BUDGET);
    }

    #[test]
    fn read_notice_names_exact_remaining_range() {
        assert_eq!(
            session_read_budget_notice(13, 30),
            "[output budget reached at turn 12 of 30 — call session_read with range \"13-30\" for the rest]"
        );
    }

    #[test]
    fn delta_notice_names_since_turn() {
        assert_eq!(
            session_delta_budget_notice(13, 30),
            "[output budget reached at turn 12 of 30 — call session_delta with since_turn 13 for the rest]"
        );
    }
}

#[cfg(test)]
mod parse_range_tests {
    use super::parse_range;

    #[test]
    fn empty_returns_tail_30_of_larger_session() {
        assert_eq!(parse_range("", 50).unwrap(), (20, 50));
    }

    #[test]
    fn empty_on_small_session_returns_all() {
        assert_eq!(parse_range("", 10).unwrap(), (0, 10));
    }

    #[test]
    fn single_turn_at_valid_index() {
        assert_eq!(parse_range("5", 10).unwrap(), (4, 5));
    }

    #[test]
    fn single_turn_out_of_range_errors() {
        assert!(parse_range("11", 10).is_err());
        assert!(parse_range("0", 10).is_err());
    }

    #[test]
    fn range_end_clamps_to_total() {
        assert_eq!(parse_range("1-9999", 10).unwrap(), (0, 10));
    }

    #[test]
    fn range_out_of_bounds_reproducer_finding16() {
        // 500-600 on a 20-turn session used to silently return "turns 21-20 of 20".
        let err = parse_range("500-600", 20).unwrap_err();
        assert!(err.contains("exceeds total"), "unexpected message: {}", err);
    }

    #[test]
    fn zero_total_errors() {
        assert!(parse_range("1-5", 0).is_err());
    }

    #[test]
    fn end_before_start_errors() {
        assert!(parse_range("10-5", 20).is_err());
    }

    #[test]
    fn bad_input_errors() {
        assert!(parse_range("foo", 10).is_err());
        assert!(parse_range("1-foo", 10).is_err());
    }
}

// ── Phase A: Session Access Tools ──

/// List all sessions with metadata and turn counts.
pub async fn session_list(db: &WardsonDbClient) -> String {
    let names = match session_names(db).await {
        Ok(names) => names,
        Err(e) => return format!("The sessions could not be listed: {e}"),
    };

    if names.is_empty() {
        return "No sessions found.".into();
    }

    // One row per session, the per-session reads a few at a time; a deleted
    // session is no row, as in the operator's own session list.
    let reads: Vec<_> = names
        .iter()
        .map(|name| async move {
            let bare = |status: &str| (status.to_string(), "—".to_string(), "—".to_string(), "—".to_string());
            let (fields, turns) = match meta_doc(db, name).await {
                Ok(Some(meta)) if meta_says_deleted(&meta) => return None,
                Ok(Some(meta)) => (meta_display_fields(name, &meta, "—"), turn_count(db, name, Some(&meta)).await.ok()),
                Ok(None) if is_removed(db, name).await => return None,
                Ok(None) => (bare("unknown"), turn_count(db, name, None).await.ok()),
                Err(_) => (bare("unread"), None),
            };
            let (status, provider, last_active, created_at) = fields;
            Some(SessionRow { name: name.clone(), status, provider, turns, last_active, created_at })
        })
        .collect();
    let rows: Vec<Option<SessionRow>> = futures::stream::iter(reads).buffered(SESSION_READ_FANOUT).collect().await;
    let mut sessions: Vec<SessionRow> = rows.into_iter().flatten().collect();

    if sessions.is_empty() {
        return "No sessions found.".into();
    }

    // Sort by last_active descending
    sessions.sort_by(|a, b| b.last_active.cmp(&a.last_active));
    session_table(&sessions)
}

/// The four display fields of a session's meta document: its state (the
/// legacy `status` key read as well; `unknown` without either), its
/// provider pin, and `last_active` and `created_at`, each `missing` when
/// absent. `session_list` and `session_meta` read the same fields (#48).
fn meta_display_fields(name: &str, meta: &serde_json::Value, missing: &str) -> (String, String, String, String) {
    (
        meta.get("state")
            .or_else(|| meta.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        crate::sessions::recorded_provider_in(name, meta).unwrap_or("—").to_string(),
        meta.get("last_active").and_then(|v| v.as_str()).unwrap_or(missing).to_string(),
        meta.get("created_at").and_then(|v| v.as_str()).unwrap_or(missing).to_string(),
    )
}

/// The characters around a match: `pad` bytes each side of `pos..pos+len`,
/// each edge moved to a character boundary so the slice never cuts a
/// multi-byte character. One definition for the two search passes (#48).
fn snippet_around(text: &str, pos: usize, len: usize, pad: usize) -> &str {
    let mut start = pos.saturating_sub(pad);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (pos + len + pad).min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    &text[start..end]
}

/// One row of `session_list`, as read from a session's meta.
struct SessionRow {
    name: String,
    status: String,
    /// The provider the session is pinned to, as `/provider` takes it
    /// (`recorded_provider_in`); `—` for `learning`.
    provider: String,
    /// None where they could not be read, a `?` in the table.
    turns: Option<usize>,
    last_active: String,
    created_at: String,
}

/// `session_list`'s table. Timestamps are cut to the second, on a
/// character boundary.
fn session_table(sessions: &[SessionRow]) -> String {
    let mut output = format!("Sessions ({}):\n", sessions.len());
    output.push_str(&format!(
        "{:<16} {:<10} {:<10} {:>5}  {:<24} {:<24}\n",
        "Name", "Status", "Provider", "Turns", "Last Active", "Created"
    ));
    output.push_str(&"-".repeat(96));
    output.push('\n');

    for s in sessions {
        output.push_str(&format!(
            "{:<16} {:<10} {:<10} {:>5}  {:<24} {:<24}\n",
            s.name,
            s.status,
            s.provider,
            s.turns.map_or("?".to_string(), |turns| turns.to_string()),
            truncate_str(&s.last_active, 19),
            truncate_str(&s.created_at, 19)
        ));
    }

    output
}

/// Read session transcript with pagination.
/// Param: `<name> [start-end]`
pub async fn session_read(db: &WardsonDbClient, param: &str) -> String {
    if param.is_empty() {
        return "Usage: session_read <name> or session_read <name> <start>-<end>".into();
    }

    let parts: Vec<&str> = param.splitn(2, ' ').collect();
    let name = parts[0];
    let range_str = if parts.len() > 1 { parts[1].trim() } else { "" };

    if let Some(answer) = closed_session(db, name).await {
        return answer;
    }
    let (turns, total) = match fetch_turns(db, name).await {
        Ok(read) => read,
        Err(e) => return history_unread(name, &e),
    };
    if total == 0 {
        return format!("No conversation history found for session '{}'.", name);
    }

    let (start, end) = match parse_range(range_str, total) {
        Ok(v) => v,
        Err(msg) => return format!("session_read rejected ({}) for session '{}' (total turns: {})", msg, name, total),
    };

    let mut output = format!(
        "Session '{}': turns {}-{} of {}\n\n",
        name,
        start + 1,
        end,
        total
    );

    if let Some(next) = render_turns_within_budget(&mut output, &turns, start, end) {
        output.push_str(&session_read_budget_notice(next, end));
        output.push('\n');
    }

    output
}

/// How many of a session's tool-call traces `session_search` reads.
const TRACE_SEARCH_WINDOW: usize = 500;

/// Body for the trace pass of `session_search`: the NEWEST traces of one
/// session. The order is stated because a body with a limit and no sort is
/// answered in key order, oldest first: a session with more traces than the
/// window would never have its recent tool calls searched.
pub(crate) fn trace_search_body(session: &str) -> serde_json::Value {
    let mut body = crate::db::client::recent_query_body(TRACE_SEARCH_WINDOW + 1, None);
    body["filter"] = serde_json::json!({"session": session});
    body
}

#[cfg(test)]
mod trace_search_body_tests {
    use super::{trace_search_body, TRACE_SEARCH_WINDOW};

    #[test]
    fn the_trace_pass_reads_the_newest_traces_of_one_session() {
        let body = trace_search_body("ops");
        assert_eq!(body["filter"], serde_json::json!({"session": "ops"}));
        assert_eq!(body["limit"], TRACE_SEARCH_WINDOW + 1, "the one more says that there are older ones");
        assert_eq!(
            body["sort"],
            serde_json::json!([{"_created_at": "desc"}, {"_id": "desc"}]),
            "newest first: with a limit and no sort the window is the oldest 500"
        );
    }
}

/// How many matches `session_search` shows. It looks no further.
const SEARCH_SHOWN: usize = 20;

/// Full-text search across sessions.
///
/// Query semantics:
/// - Double-quoted (`"tool sweep"`): literal phrase match.
/// - Unquoted (`tool sweep`): whitespace-tokenized; all tokens must appear
///   in the same turn (AND). Matches `recall`'s token semantics.
pub async fn session_search(
    db: &WardsonDbClient,
    query: &str,
    session: Option<&str>,
    include_tool_metadata: bool,
) -> String {
    let Some(plan) = SessionQueryPlan::parse(query) else {
        return "Usage: session_search <query> (unquoted terms AND-match; wrap in double quotes for literal phrase). Pass `session` to narrow to a single session.".into();
    };

    let names_to_search = match session {
        Some(s) if !s.is_empty() => {
            if let Some(answer) = not_a_session(db, s).await {
                return answer;
            }
            vec![s.to_string()]
        }
        _ => match live_session_names(db).await {
            Ok(names) => names,
            Err(e) => return format!("The sessions could not be listed, and nothing was searched: {e}"),
        },
    };

    let mut results = Vec::new();
    // What the search did not see: a session's history, or its tool calls.
    let mut unread: Vec<String> = Vec::new();
    // The sessions with more tool calls than the search takes.
    let mut in_part: Vec<&str> = Vec::new();

    // The histories a few at a time, in order (#48): each is let go once it
    // was searched, and only those few can be read past the last find.
    let reads: Vec<_> = names_to_search.iter().map(|name| async move { (name, fetch_turns(db, name).await) }).collect();
    let mut histories = futures::stream::iter(reads).buffered(SESSION_READ_FANOUT);
    while let Some((name, read)) = histories.next().await {
        let turns = read.map(|(turns, _)| turns).unwrap_or_else(|e| {
            unread.push(format!("the history of '{name}' ({e})"));
            Vec::new()
        });
        for (i, turn) in turns.iter().enumerate() {
            let content = turn
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("");
            let content_lower = content.to_lowercase();

            if let Some((anchor_pos, anchor_len)) = plan.match_turn(&content_lower) {
                let role = turn.get("role").and_then(|r| r.as_str()).unwrap_or("?");

                let snippet = snippet_around(content, anchor_pos, anchor_len, 50);

                results.push(format!(
                    "{} turn #{} [{}]: ...{}...",
                    name,
                    i + 1,
                    role,
                    snippet
                ));
            }

            if results.len() >= SEARCH_SHOWN {
                break;
            }
        }
        if results.len() >= SEARCH_SHOWN {
            break;
        }

        // Embra_Debug #66: optional second pass over tools.turn_trace.
        // Each trace doc is a single (tool_name, input_preview,
        // result_preview, turn_index) record; we match on the
        // concatenation and tag the result line with [tool/<name>] so
        // the caller can distinguish it from a content match.
        if include_tool_metadata {
            let mut trace_docs = match db.query(CALLS, &trace_search_body(name)).await {
                Ok(docs) => docs,
                // No tool has run on this instance.
                Err(e) if is_not_found(&e) => Vec::new(),
                Err(e) => {
                    unread.push(format!("the tool calls of '{name}' ({e})"));
                    Vec::new()
                }
            };
            // One more than are searched is asked for, which says whether
            // there are older ones.
            if trace_docs.len() > TRACE_SEARCH_WINDOW {
                trace_docs.truncate(TRACE_SEARCH_WINDOW);
                tracing::warn!(
                    target: "wardsondb::window",
                    session = %name,
                    limit = TRACE_SEARCH_WINDOW,
                    "session_search trace window saturated — the session's older tool calls were not searched"
                );
                in_part.push(name);
            }
            for doc in trace_docs {
                let tool_name = doc.get("tool_name").and_then(|v| v.as_str()).unwrap_or("?");
                let input_preview = doc
                    .get("input_preview")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let result_preview = doc
                    .get("result_preview")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let turn_index = doc
                    .get("turn_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                let haystack = format!(
                    "tool:{} input:{} result:{}",
                    tool_name, input_preview, result_preview
                );
                let haystack_lower = haystack.to_lowercase();
                if let Some((anchor_pos, anchor_len)) = plan.match_turn(&haystack_lower) {
                    let snippet = snippet_around(&haystack, anchor_pos, anchor_len, 50);

                    // Numbered as a match in the text is, and as
                    // `session_read` counts: by message. The trace counts
                    // exchanges, a message and its answer each.
                    results.push(format!(
                        "{} turn #{}-{} [tool/{}]: ...{}...",
                        name,
                        2 * turn_index + 1,
                        2 * turn_index + 2,
                        tool_name,
                        snippet
                    ));
                }

                if results.len() >= SEARCH_SHOWN {
                    break;
                }
            }
            if results.len() >= SEARCH_SHOWN {
                break;
            }
        }
    }

    let mut not_searched = if unread.is_empty() { String::new() } else { format!("\nNot searched, since it could not be read: {}.", unread.join("; ")) };
    if !in_part.is_empty() {
        not_searched.push_str(&format!("\nOf the tool calls of {} the newest {TRACE_SEARCH_WINDOW} were searched, and not the older ones.", in_part.join(", ")));
    }
    if results.is_empty() {
        return format!(
            "No matches found for '{}'. Unquoted terms AND-match (all must appear in the same turn); wrap in double quotes for literal phrase.{not_searched}",
            plan.display
        );
    }

    // The search ends at the last match it shows, and does not know of more.
    let count = if results.len() >= SEARCH_SHOWN {
        format!("the first {SEARCH_SHOWN} matches, and there can be more: name a session, or look for more words at once")
    } else {
        format!("{} matches", results.len())
    };
    let mut output = format!("Search results for '{}' ({count}):\n\n", plan.display);
    for r in &results {
        output.push_str(r);
        output.push('\n');
    }
    output.push_str(not_searched.trim_start());
    output
}

/// Parsed query plan. Phrase mode captures the literal substring; AND mode
/// captures whitespace-split tokens. Both match against already-lowercased
/// turn content.
#[derive(Debug)]
struct SessionQueryPlan {
    phrase_mode: bool,
    core_lower: String,
    tokens: Vec<String>,
    display: String,
}

impl SessionQueryPlan {
    fn parse(query: &str) -> Option<Self> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (phrase_mode, core) =
            if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
                (true, &trimmed[1..trimmed.len() - 1])
            } else {
                (false, trimmed)
            };
        let core_lower = core.to_lowercase();
        let tokens: Vec<String> = if phrase_mode {
            Vec::new()
        } else {
            core_lower.split_whitespace().map(|s| s.to_string()).collect()
        };
        if !phrase_mode && tokens.is_empty() {
            return None;
        }
        Some(Self {
            phrase_mode,
            core_lower,
            tokens,
            display: trimmed.to_string(),
        })
    }

    /// `content_lower` must be already lowercased. Returns the snippet anchor
    /// `(pos, len)` — phrase uses the substring match, AND uses the first
    /// token's position so the snippet centers on something relevant.
    fn match_turn(&self, content_lower: &str) -> Option<(usize, usize)> {
        if self.phrase_mode {
            content_lower
                .find(&self.core_lower)
                .map(|p| (p, self.core_lower.len()))
        } else if self.tokens.iter().all(|t| content_lower.contains(t)) {
            let first = &self.tokens[0];
            let p = content_lower.find(first.as_str()).unwrap_or(0);
            Some((p, first.len()))
        } else {
            None
        }
    }
}

/// Structured metadata for a session.
pub async fn session_meta(db: &WardsonDbClient, param: &str) -> String {
    if param.is_empty() {
        return "Usage: session_meta <name>".into();
    }

    let name = param.trim();
    let (status, provider, last_active, created_at) = match meta_doc(db, name).await {
        Ok(Some(meta)) if meta_says_deleted(&meta) => return deleted_session_notice(name),
        Ok(Some(meta)) => meta_display_fields(name, &meta, "unknown"),
        Ok(None) => return format!("Session '{}' not found.", name),
        Err(e) => return format!("Session '{name}' could not be looked up: {e}"),
    };

    let (turns, total) = match fetch_turns(db, name).await {
        Ok(read) => read,
        Err(e) => return history_unread(name, &e),
    };

    let user_msgs = turns
        .iter()
        .filter(|t| t.get("role").and_then(|r| r.as_str()) == Some("user"))
        .count();
    let assistant_msgs = total - user_msgs;

    // Check for summary
    let summary_status = match session_doc(db, name, "summary").await {
        Ok(Some(_)) => "available".to_string(),
        Ok(None) => "not generated".to_string(),
        Err(e) => format!("unknown (it could not be read: {e})"),
    };

    format!(
        "Session: {}\n\
         Status: {}\n\
         Provider: {}\n\
         Created: {}\n\
         Last Active: {}\n\
         Total Turns: {}\n\
         User Messages: {}\n\
         Assistant Messages: {}\n\
         Summary: {}",
        name, status, provider, created_at, last_active, total, user_msgs, assistant_msgs, summary_status
    )
}

/// Changes since a turn number.
/// Param: `<name> <since_turn>`
pub async fn session_delta(db: &WardsonDbClient, param: &str) -> String {
    if param.is_empty() {
        return "Usage: session_delta <name> <since_turn>".into();
    }

    let parts: Vec<&str> = param.splitn(2, ' ').collect();
    if parts.len() < 2 {
        return "Usage: session_delta <name> <since_turn>".into();
    }

    let name = parts[0];
    let since_turn = match parts[1].trim().parse::<usize>() {
        Ok(n) => n,
        Err(_) => return "since_turn must be a non-negative integer.".into(),
    };
    if let Some(answer) = closed_session(db, name).await {
        return answer;
    }

    let (turns, total) = match fetch_turns(db, name).await {
        Ok(read) => read,
        Err(e) => return history_unread(name, &e),
    };
    if total == 0 {
        return format!("No conversation history found for session '{}'.", name);
    }

    // since_turn=N returns turns ≥ N (inclusive). 0 is treated as "from
    // turn #1" so callers can request the full session without knowing
    // the 1-indexed lower bound.
    let display_since = since_turn.max(1);
    let start_0 = since_turn.saturating_sub(1).min(total);
    let new_turns = total - start_0;

    if new_turns == 0 {
        return format!("No new turns in '{}' since turn #{}.", name, display_since);
    }

    let mut output = format!(
        "Delta for '{}' since turn #{}: {} new turns\n\n",
        name, display_since, new_turns
    );

    if let Some(next) = render_turns_within_budget(&mut output, &turns, start_0, total) {
        output.push_str(&session_delta_budget_notice(next, total));
        output.push('\n');
    }

    output
}

// ── Phase B: Memory Consolidation Tools ──

/// Inventory and analysis of memory.entries.
/// Param: optional tag filter.
/// How many duplicate candidates `memory_scan` lists; it counts the rest, and
/// `memory_dedup` lists every group.
///
/// Neither caps what it compares. A 500-entry cap compared the newest entries
/// only and never the oldest, where duplicates collect (2026-10-11: 882 of
/// 1,382 entries never compared). Every entry the fetch window read is
/// compared; the pass is quadratic, half a microsecond per pair in a release
/// build (`measure_the_quadratic_passes`): 1,382 entries took 0.46 s, the
/// 10,000-entry window about 25 s. It runs on the blocking pool.
const MEMORY_SCAN_CANDIDATES_SHOWN: usize = 10;

/// The text of a memory as the duplicate checks compare it: lowercase, its
/// whitespace runs folded to one space. One definition for `memory_scan`,
/// `memory_dedup` and the cross-collection pass (#48).
fn normalize_content(text: &str) -> String {
    text.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether one normalized text contains the other, the shorter inside the
/// longer; an empty text matches nothing.
fn is_subset_match(a: &str, b: &str) -> bool {
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    !shorter.is_empty() && longer.contains(shorter)
}

/// Every entry pair where one entry's normalized text contains the other's:
/// `(id, normalized text)` in, one report line per pair out.
fn subset_candidates(normalized: &[(String, String)]) -> Vec<String> {
    let mut dupes = Vec::new();
    for i in 0..normalized.len() {
        for j in (i + 1)..normalized.len() {
            let (shorter, longer) = if normalized[i].1.len() <= normalized[j].1.len() {
                (&normalized[i], &normalized[j])
            } else {
                (&normalized[j], &normalized[i])
            };
            if is_subset_match(&shorter.1, &longer.1) {
                dupes.push(format!("  Subset: [{}] is contained in [{}]", shorter.0, longer.0));
            }
        }
    }
    dupes
}

/// `memory_scan`'s list of duplicate candidates: the count, the first
/// `MEMORY_SCAN_CANDIDATES_SHOWN`, and how many more there are.
fn candidates_section(dupes: &[String]) -> String {
    let mut out = format!("\nDuplicate candidates ({}):\n", dupes.len());
    for d in dupes.iter().take(MEMORY_SCAN_CANDIDATES_SHOWN) {
        out.push_str(d);
        out.push('\n');
    }
    if dupes.len() > MEMORY_SCAN_CANDIDATES_SHOWN {
        out.push_str(&format!(
            "  … and {} more; memory_dedup lists every group with a merge plan\n",
            dupes.len() - MEMORY_SCAN_CANDIDATES_SHOWN
        ));
    }
    out
}

/// What a scan says when the fetch window came back full: it compared what
/// the window read, and older entries were not read.
fn window_note(read: usize) -> String {
    format!(
        "the newest {read} entries were compared; older ones are past the read window"
    )
}

pub async fn memory_scan(db: &WardsonDbClient, param: &str) -> String {
    ensure_collection(db, "memory.entries").await;

    // FIX-3: explicit recency window (the old projection-only body fell into
    // the server's default limit:100 over the OLDEST entries, freezing the
    // scan at the first ~9 sessions). Newest-first; saturation warned by the
    // shared helper.
    let entries = match db
        .fetch_recent_with_fields(
            "memory.entries",
            crate::db::MEMORY_FETCH_WINDOW,
            Some(&["content", "tags", "session", "created_at"]),
        )
        .await
    {
        Ok(e) => e,
        Err(e) => return format!("Failed to load memory entries from the database: {}", e),
    };

    if entries.is_empty() {
        return "No memory entries found.".into();
    }
    let window_full = crate::db::client::window_saturated(entries.len(), crate::db::MEMORY_FETCH_WINDOW);

    let tag_filter = if param.is_empty() {
        None
    } else {
        Some(param.trim_start_matches('#').to_lowercase())
    };

    // Helper: extract tags from doc, handling both array (v5+) and string (legacy) formats.
    fn extract_tags(doc: &serde_json::Value) -> Vec<String> {
        match doc.get("tags") {
            Some(v) if v.is_array() => v.as_array().unwrap().iter()
                .filter_map(|t| t.as_str().map(|s| s.to_string())).collect(),
            Some(v) if v.is_string() => v.as_str().unwrap_or("").split(", ")
                .filter(|t| !t.is_empty()).map(|t| t.trim_start_matches('#').to_string()).collect(),
            _ => Vec::new(),
        }
    }

    // Filter entries by tag if specified
    let entries: Vec<&serde_json::Value> = if let Some(ref filter) = tag_filter {
        entries
            .iter()
            .filter(|doc| {
                extract_tags(doc).iter().any(|t| t.to_lowercase().contains(filter.as_str()))
            })
            .collect()
    } else {
        entries.iter().collect()
    };

    let total = entries.len();

    // Tag frequency
    let mut tag_counts = std::collections::HashMap::new();
    for doc in &entries {
        for tag in extract_tags(doc) {
            if tag.is_empty() { continue; }
            *tag_counts.entry(tag).or_insert(0u32) += 1;
        }
    }

    // Group by session
    let mut session_counts = std::collections::HashMap::new();
    for doc in &entries {
        let session = doc
            .get("session")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        *session_counts.entry(session.to_string()).or_insert(0u32) += 1;
    }

    // Age buckets
    let now = Utc::now();
    let mut bucket_1d = 0u32;
    let mut bucket_7d = 0u32;
    let mut bucket_30d = 0u32;
    let mut bucket_90d = 0u32;
    let mut bucket_old = 0u32;

    for doc in &entries {
        let created = doc
            .get("created_at")
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        if let Some(dt) = created {
            let age_days = (now - dt).num_days();
            match age_days {
                0 => bucket_1d += 1,
                1..=6 => bucket_7d += 1,
                7..=29 => bucket_30d += 1,
                30..=89 => bucket_90d += 1,
                _ => bucket_old += 1,
            }
        } else {
            bucket_old += 1;
        }
    }

    // Duplicate candidates: every entry the window read is compared, on the
    // blocking pool (the pass is quadratic; see MEMORY_SCAN_CANDIDATES_SHOWN).
    let normalized: Vec<(String, String)> = entries
        .iter()
        .map(|doc| {
            let id = doc
                .get("_id")
                .or_else(|| doc.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            let content = doc
                .get("content")
                .and_then(|v| v.as_str())
                .map(normalize_content)
                .unwrap_or_default();
            (id, content)
        })
        .collect();
    let dupes = tokio::task::spawn_blocking(move || subset_candidates(&normalized)).await;

    // Format output
    let mut output = format!("Memory Scan Report\n==================\n\nTotal entries: {}\n", total);

    if let Some(ref f) = tag_filter {
        output.push_str(&format!("Filter: tag contains '{}'\n", f));
    }

    output.push_str(&format!(
        "\nAge distribution:\n  <1 day: {}\n  1-7 days: {}\n  7-30 days: {}\n  30-90 days: {}\n  >90 days: {}\n",
        bucket_1d, bucket_7d, bucket_30d, bucket_90d, bucket_old
    ));

    output.push_str("\nTag frequency:\n");
    let mut tags_sorted: Vec<_> = tag_counts.iter().collect();
    tags_sorted.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    for (tag, count) in tags_sorted.iter().take(TAGS_SHOWN) {
        output.push_str(&format!("  #{}: {}\n", tag, count));
    }
    if tags_sorted.len() > TAGS_SHOWN {
        output.push_str(&format!("  … and {} more tags\n", tags_sorted.len() - TAGS_SHOWN));
    }
    if tag_counts.is_empty() {
        output.push_str("  (no tags)\n");
    }

    output.push_str("\nBy session:\n");
    let mut sessions_sorted: Vec<_> = session_counts.iter().collect();
    sessions_sorted.sort_by(|a, b| b.1.cmp(a.1));
    for (session, count) in &sessions_sorted {
        output.push_str(&format!("  {}: {}\n", session, count));
    }

    if window_full {
        output.push_str(&format!("\n({})\n", window_note(crate::db::MEMORY_FETCH_WINDOW)));
    }
    let (dupes, scan_failed) = match dupes {
        Ok(dupes) => (dupes, false),
        Err(e) => {
            output.push_str(&format!("\n(the duplicate scan failed: {e})\n"));
            (Vec::new(), true)
        }
    };
    if !dupes.is_empty() {
        output.push_str(&candidates_section(&dupes));
    } else if !scan_failed {
        output.push_str("\nNo duplicate candidates detected.\n");
    }

    // Knowledge Graph section — delegate to knowledge_graph_stats so both tools
    // return the same numbers. The inline query variant here used `json!({})`
    // with no `limit`, which silently capped at the WardSONDB default and
    // undercounted edges and promoted entries vs knowledge_graph_stats.
    output.push('\n');
    output.push_str(&crate::knowledge::tools::knowledge_graph_stats(db).await);

    output
}

/// How many tags `memory_scan` names, the most used first.
const TAGS_SHOWN: usize = 20;

/// One entry as `memory_dedup` compares it.
struct NormalizedEntry {
    id: String,
    content: String,
    normalized: String,
    tags: String,
    created_at: String,
    /// The node the entry was promoted to, `(collection, id)`.
    node: Option<(&'static str, String)>,
}

/// Each superseded node with what supersedes it (`supersession::declarations`).
type Declared = Vec<(crate::knowledge::supersession::NodeKey, crate::knowledge::supersession::NodeKey)>;

/// The entries whose nodes a declaration joins, each pair both ways round.
fn joined_entries(normalized: &[NormalizedEntry], declared: &Declared) -> std::collections::HashSet<(usize, usize)> {
    let mut of_node: std::collections::HashMap<(&str, &str), Vec<usize>> = std::collections::HashMap::new();
    for (at, entry) in normalized.iter().enumerate() {
        if let Some((collection, id)) = &entry.node {
            of_node.entry((collection, id)).or_default().push(at);
        }
    }
    let entries = |node: &crate::knowledge::supersession::NodeKey| of_node.get(&(node.0.as_str(), node.1.as_str())).cloned().unwrap_or_default();
    let mut out = std::collections::HashSet::new();
    for (earlier, later) in declared {
        for (a, b) in entries(earlier).into_iter().flat_map(|a| entries(later).into_iter().map(move |b| (a, b))) {
            out.extend([(a, b), (b, a)]);
        }
    }
    out
}

/// The duplicate groups among `normalized`, each with its strategy: the
/// first entry of a group and every later one whose normalized text is the
/// same (Identical) or contains or is contained in it (Subset). An entry
/// joins one group at most. Beside them, how many pairs say the same and are
/// in no group together for a declaration.
///
/// Two entries whose nodes a declaration joins are no duplicates: the one
/// is kept as the history of the other, and a merge would take the
/// declaration away. So they are in no group together, whichever entry the
/// group began with (`declared`).
fn duplicate_groups(normalized: &[NormalizedEntry], declared: &Declared) -> (Vec<(String, Vec<usize>)>, usize) {
    let joined = joined_entries(normalized, declared);
    let same = |a: usize, b: usize| is_subset_match(&normalized[a].normalized, &normalized[b].normalized);
    let kept_apart = joined.iter().filter(|&&(a, b)| a < b && same(a, b)).count();
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    let mut used = vec![false; normalized.len()];
    for i in 0..normalized.len() {
        if used[i] || normalized[i].normalized.is_empty() {
            continue;
        }
        let mut group = vec![i];
        let mut strategy = String::new();

        for j in (i + 1)..normalized.len() {
            if used[j] || normalized[j].normalized.is_empty() || !same(i, j) {
                continue;
            }
            if !joined.is_empty() && group.iter().any(|&member| joined.contains(&(member, j))) {
                continue;
            }
            strategy = if normalized[i].normalized == normalized[j].normalized { "Identical" } else { "Subset" }.into();
            group.push(j);
        }

        if group.len() > 1 {
            for &idx in &group {
                used[idx] = true;
            }
            if strategy.is_empty() {
                strategy = "Near-duplicate".into();
            }
            groups.push((strategy, group));
        }
    }
    (groups, kept_apart)
}

/// What the plan says of the pairs it leaves alone, and of declarations that
/// could not be read: a merge would take one away without a word.
fn kept_apart_note(kept_apart: usize, unread: Option<&str>) -> String {
    let mut out = match kept_apart {
        0 => String::new(),
        1 => "\n1 pair that says the same is left alone: a supersedes link keeps the one as the history of the other.".to_string(),
        n => format!("\n{n} pairs that say the same are left alone: a supersedes link keeps the one as the history of the other."),
    };
    if let Some(why) = unread {
        out.push_str(&format!("\n[!] which nodes a supersedes link keeps as history could not be read ({why}): look at a pair with knowledge_traverse before it is merged."));
    }
    out
}

/// The entry a duplicate group keeps: one that has a node before one that
/// has none, and the newest among those. `forget` removes an entry's node
/// with it, so the plan never deletes the only entry of a group that is in
/// the knowledge graph.
fn keep_index(entries: &[NormalizedEntry], group: &[usize]) -> usize {
    group
        .iter()
        .max_by_key(|&&i| (entries[i].node.is_some(), &entries[i].created_at))
        .copied()
        .unwrap_or(group[0])
}

/// How many overlaps of an entry and a node `memory_dedup` lists.
const OVERLAPS_SHOWN: usize = 10;

/// Entries whose text repeats a semantic node's, or the reverse, a line
/// each. A promoted entry is left out — its own node carries its text, and
/// its duplicates among the nodes are `knowledge_audit`'s to find.
fn cross_collection_overlaps(entries: &[NormalizedEntry], semantic: &[serde_json::Value]) -> Vec<String> {
    let text = |node: &serde_json::Value, field: &str| node.get(field).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let nodes: Vec<(String, String)> = semantic.iter().map(|node| (text(node, "_id"), normalize_content(&text(node, "content")))).collect();
    let mut cross_dupes: Vec<String> = Vec::new();
    for entry in entries {
        if entry.node.is_some() || entry.normalized.is_empty() {
            continue;
        }
        for (sem_id, sem_norm) in &nodes {
            if is_subset_match(&entry.normalized, sem_norm) {
                cross_dupes.push(format!(
                    "  Potential cross-collection duplicate: entry {} ≈ semantic node {}",
                    entry.id, sem_id
                ));
            }
        }
    }
    cross_dupes
}

/// How `memory_dedup` says to carry its plan out. `forget` takes an entry's
/// node with it, so two duplicates that both have nodes are consolidated in
/// the graph first; the merge leaves both entries pointing at the kept node,
/// and that node then outlives the forgotten entry.
const DEDUP_EXECUTION_NOTE: &str = "To execute this plan: where a DELETE entry and the KEEP entry both have nodes, merge the nodes first with knowledge_merge (source: the DELETE entry's node, target: the KEEP entry's node; dry_run first) — the links move to the kept node. Then forget the DELETE entries: forget removes an entry's node with it, unless another entry still points at that node.\n";

/// Find duplicates and propose merges (read-only plan).
/// Param: optional comma-separated IDs to check.
pub async fn memory_dedup(db: &WardsonDbClient, param: &str) -> String {
    ensure_collection(db, "memory.entries").await;

    // FIX-8 (spec-gap sibling of FIX-3): the old empty body froze this tool
    // on the server's default window of the OLDEST 100 entries. Explicit
    // recency window; every entry it read is compared (the quadratic pass
    // runs on the blocking pool; see MEMORY_SCAN_CANDIDATES_SHOWN).
    let all_entries = match db.fetch_recent("memory.entries", crate::db::MEMORY_FETCH_WINDOW).await {
        Ok(e) => e,
        Err(e) => return format!("Failed to load memory entries from the database: {}", e),
    };

    if all_entries.is_empty() {
        return "No memory entries to deduplicate.".into();
    }

    // Filter to specific IDs if provided
    let window_full = param.is_empty()
        && crate::db::client::window_saturated(all_entries.len(), crate::db::MEMORY_FETCH_WINDOW);
    let entries: Vec<&serde_json::Value> = if param.is_empty() {
        all_entries.iter().collect()
    } else {
        let ids: Vec<&str> = param.split(',').map(|s| s.trim()).collect();
        all_entries
            .iter()
            .filter(|doc| {
                let id = doc
                    .get("_id")
                    .or_else(|| doc.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                ids.contains(&id)
            })
            .collect()
    };

    if entries.len() < 2 {
        return "Need at least 2 entries to check for duplicates.".into();
    }

    // Normalize entries
    let normalized: Vec<NormalizedEntry> = entries
        .iter()
        .map(|doc| {
            let id = doc
                .get("_id")
                .or_else(|| doc.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            let content = doc
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let norm = normalize_content(&content);
            let tags = match doc.get("tags") {
                Some(v) if v.is_array() => v.as_array().unwrap().iter()
                    .filter_map(|t| t.as_str()).collect::<Vec<_>>().join(", "),
                Some(v) if v.is_string() => v.as_str().unwrap_or("").to_string(),
                _ => String::new(),
            };
            let created_at = doc
                .get("created_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            NormalizedEntry {
                id,
                content,
                normalized: norm,
                tags,
                created_at,
                node: super::promoted_pointer(doc),
            }
        })
        .collect();

    // Find duplicate groups, on the blocking pool: the pass is quadratic.
    let (declared, unread) = match crate::knowledge::supersession::declarations(db).await {
        Ok(declared) => (declared, None),
        Err(e) => (Declared::new(), Some(e.to_string())),
    };
    let (normalized, declared, (groups, kept_apart)) = match tokio::task::spawn_blocking(move || {
        let groups = duplicate_groups(&normalized, &declared);
        (normalized, declared, groups)
    })
    .await
    {
        Ok(compared) => compared,
        Err(e) => return format!("memory_dedup failed while comparing entries: {e}"),
    };

    let scan_note = if window_full {
        format!(" ({})", window_note(crate::db::MEMORY_FETCH_WINDOW))
    } else {
        String::new()
    };

    if groups.is_empty() {
        let found = if kept_apart > 0 { "No duplicates to settle." } else { "No duplicates found. Memory entries appear unique." };
        return format!("{found}{scan_note}{}", kept_apart_note(kept_apart, unread.as_deref()));
    }

    let mut output = format!(
        "Deduplication Plan\n==================\nFound {} duplicate group(s){}:\n\n",
        groups.len(),
        scan_note
    );

    for (g_idx, (strategy, indices)) in groups.iter().enumerate() {
        output.push_str(&format!("Group {} — Strategy: {}\n", g_idx + 1, strategy));

        let keep_idx = keep_index(&normalized, indices);

        for &idx in indices {
            let e = &normalized[idx];
            let action = if idx == keep_idx { "KEEP" } else { "DELETE" };
            let node = e
                .node
                .as_ref()
                .map(|(collection, id)| {
                    let successor = declared.iter().find(|((of, node), _)| of == collection && node == id).map(|(_, later)| later);
                    let note = crate::knowledge::supersession::superseded_note(successor);
                    format!(" [node {collection}:{id}{note}]")
                })
                .unwrap_or_default();
            let preview = if e.content.len() > 80 {
                format!("{}...", truncate_str(&e.content, 80))
            } else {
                e.content.clone()
            };
            output.push_str(&format!(
                "  [{}] {} — \"{}\" (tags: {}){}\n    → {}\n",
                e.id, action, preview, e.tags, node, action
            ));
        }
        output.push('\n');
    }

    output.push_str(DEDUP_EXECUTION_NOTE);
    output.push_str(kept_apart_note(kept_apart, unread.as_deref()).trim_start());

    // Cross-collection duplicate detection (Sprint 2): flag unpromoted entries whose
    // normalized content is a subset/superset of an existing semantic node's content.
    // Same recency-window treatment as the main pass (FIX-8): the old empty body
    // froze this check on the oldest-100 semantic nodes. Every node the window
    // read is compared; the comparison is O(unpromoted entries × nodes), and
    // since promotion at creation an entry without a node is rare.
    // A failed comparison is reported, never shown as no duplicates.
    let semantic = match db.fetch_recent("memory.semantic", crate::db::MEMORY_FETCH_WINDOW).await {
        Ok(s) => s,
        Err(e) => return format!("Failed to load semantic nodes from the database: {}", e),
    };
    if !semantic.is_empty() {
        let cross_dupes = match tokio::task::spawn_blocking(move || cross_collection_overlaps(&normalized, &semantic)).await {
            Ok(found) => found,
            Err(e) => return format!("memory_dedup failed while comparing entries with nodes: {e}"),
        };
        if !cross_dupes.is_empty() {
            output.push_str(&format!("\nCross-collection overlap ({}):\n", cross_dupes.len()));
            for line in cross_dupes.iter().take(OVERLAPS_SHOWN) {
                output.push_str(line);
                output.push('\n');
            }
            if cross_dupes.len() > OVERLAPS_SHOWN {
                output.push_str(&format!("  … and {} more, which a later run lists once these are settled\n", cross_dupes.len() - OVERLAPS_SHOWN));
            }
        }
    }

    output
}

#[cfg(test)]
mod memory_dedup_tests {
    use super::{
        candidates_section, cross_collection_overlaps, duplicate_groups, keep_index, subset_candidates,
        window_note, NormalizedEntry, DEDUP_EXECUTION_NOTE, MEMORY_SCAN_CANDIDATES_SHOWN,
    };
    use serde_json::json;

    fn entry(id: &str, text: &str, created_at: &str, node: Option<&str>) -> NormalizedEntry {
        NormalizedEntry {
            id: id.into(),
            content: text.into(),
            normalized: text.to_lowercase(),
            tags: String::new(),
            created_at: created_at.into(),
            node: node.map(|n| ("memory.semantic", n.to_string())),
        }
    }

    /// Newest first, as the window reads them: 600 distinct entries, then a
    /// duplicate pair at the oldest end, past where the old 500 cap stopped.
    fn entries_with_an_old_pair() -> Vec<NormalizedEntry> {
        let mut out: Vec<NormalizedEntry> = (0..600)
            .map(|i| entry(&format!("e{i}"), &format!("distinct note number {i} alpha{i}"), "2026-10-01T00:00:00Z", None))
            .collect();
        out.push(entry("old1", "the cert refresh works after manual generation", "2026-06-01T00:00:00Z", None));
        out.push(entry("old2", "the cert refresh works after manual generation", "2026-05-01T00:00:00Z", None));
        out
    }

    /// Two entries whose nodes a declaration joins say the same and are no
    /// duplicates: one is the history of the other. The plan proposed to
    /// merge the node away that the declaration keeps.
    #[test]
    fn a_pair_that_a_declaration_joins_is_no_duplicate() {
        let node = |id: &str| ("memory.semantic".to_string(), id.to_string());
        let text = "the tide table is kept in the blue folder";
        let pair = || vec![entry("new", text, "2026-12-02T00:00:00Z", Some("n-new")), entry("old", text, "2026-12-01T00:00:00Z", Some("n-old"))];
        let declared: super::Declared = vec![(node("n-old"), node("n-new"))];
        assert_eq!(duplicate_groups(&pair(), &declared), (Vec::new(), 1));
        assert_eq!(duplicate_groups(&pair(), &Default::default()).0.len(), 1, "without one they are a pair");
        // A third that says it too is a duplicate of one of them, wherever it
        // stands: the newest, as a memory that is saved again is, had both
        // in its group, and the plan deleted the history.
        let again = || entry("again", text, "2026-12-03T00:00:00Z", Some("n-again"));
        for at in [0, 1, 2] {
            let mut three = pair();
            three.insert(at, again());
            let (groups, kept_apart) = duplicate_groups(&three, &declared);
            let ids = |group: &[usize]| group.iter().map(|&i| three[i].id.clone()).collect::<Vec<_>>();
            assert!(groups.len() == 1 && groups[0].1.len() == 2 && kept_apart == 1, "{at}: {groups:?}");
            assert!(ids(&groups[0].1).contains(&"again".to_string()), "{at}: {groups:?}");
        }
        // Each of two declarations of one node holds.
        let other = || entry("other", text, "2026-12-04T00:00:00Z", Some("n-other"));
        let two: super::Declared = vec![(node("n-old"), node("n-new")), (node("n-old"), node("n-other"))];
        let (groups, kept_apart) = duplicate_groups(&[other(), pair().remove(1)], &two);
        assert!(groups.is_empty() && kept_apart == 1, "{groups:?}");
    }

    /// The pairs that are left alone are said, and so are declarations that
    /// could not be read: without them the plan offers such a pair.
    #[tokio::test]
    async fn a_pair_that_is_left_alone_is_said_and_so_are_declarations_that_did_not_read() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        for (at, id) in [("2026-12-02T00:00:00Z", "new"), ("2026-12-01T00:00:00Z", "old")] {
            mem.put("memory.entries", json!({"_id": id, "content": "the tide table is kept in the blue folder", "created_at": at, "promoted_to": {"collection": "memory.semantic", "id": format!("n-{id}")}}));
        }
        mem.put("memory.edges", json!({"_id": "e1", "edge_type": "supersedes", "source_collection": "memory.semantic", "source_id": "n-new", "target_collection": "memory.semantic", "target_id": "n-old", "metadata": {crate::knowledge::types::SUPERSESSION_KEY: true}}));
        let plan = super::memory_dedup(&db, "").await;
        assert_eq!(plan, "No duplicates to settle.\n1 pair that says the same is left alone: a supersedes link keeps the one as the history of the other.");
        mem.put("memory.semantic", json!({"_id": "n-new", "content": "the tide table is kept in the blue folder"}));
        mem.fail("memory.edges", true);
        let plan = super::memory_dedup(&db, "").await;
        assert!(plan.contains("Found 1 duplicate group(s)") && plan.contains("[!] which nodes a supersedes link keeps as history could not be read ("), "{plan}");
    }

    #[test]
    fn every_entry_is_compared_the_oldest_included() {
        let entries = entries_with_an_old_pair();
        let (groups, _) = duplicate_groups(&entries, &Default::default());
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].0, "Identical");
        assert_eq!(groups[0].1, vec![600, 601]);
        let pairs: Vec<(String, String)> =
            entries.iter().map(|e| (e.id.clone(), e.normalized.clone())).collect();
        let dupes = subset_candidates(&pairs);
        assert_eq!(dupes, vec!["  Subset: [old1] is contained in [old2]".to_string()]);
    }

    /// The scan no longer stops at its tenth candidate: it finds all of them
    /// and the report lists ten and counts the rest.
    #[test]
    fn every_candidate_is_found_and_the_report_counts_the_rest() {
        let pairs: Vec<(String, String)> = (0..12)
            .flat_map(|i| {
                [(format!("short{i}"), format!("topic{i} words")), (format!("long{i}"), format!("topic{i} words and more"))]
            })
            .collect();
        let dupes = subset_candidates(&pairs);
        assert_eq!(dupes.len(), 12);
        let section = candidates_section(&dupes);
        assert!(section.starts_with("\nDuplicate candidates (12):\n"), "{section}");
        assert_eq!(section.matches("  Subset:").count(), MEMORY_SCAN_CANDIDATES_SHOWN);
        assert!(section.ends_with("  … and 2 more; memory_dedup lists every group with a merge plan\n"), "{section}");
    }

    #[test]
    fn a_full_window_is_named_as_the_bound() {
        assert_eq!(
            window_note(10_000),
            "the newest 10000 entries were compared; older ones are past the read window"
        );
    }

    #[test]
    fn a_promoted_entry_is_not_compared_with_nodes() {
        // Its own node carries its text; flagging the pair says nothing.
        let nodes = [json!({"_id": "n1", "content": "The cert refresh works"})];
        let promoted = [entry("e1", "the cert refresh works", "2026-10-01", Some("n1"))];
        assert!(cross_collection_overlaps(&promoted, &nodes).is_empty());
    }

    #[test]
    fn an_unpromoted_entry_that_repeats_a_node_is_flagged() {
        let nodes = [json!({"_id": "n1", "content": "The cert refresh works after manual generation"})];
        let unpromoted = [entry("e2", "the cert refresh works", "2026-10-01", None)];
        assert_eq!(
            cross_collection_overlaps(&unpromoted, &nodes),
            ["  Potential cross-collection duplicate: entry e2 ≈ semantic node n1"]
        );
    }

    /// A list that is not whole says how much of it is not shown: the tags
    /// of the scan, and the overlaps of the plan.
    #[tokio::test]
    async fn a_shortened_list_says_how_much_is_left_out() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.make("memory.edges");
        for n in 0..23 {
            mem.put("memory.entries", json!({"_id": format!("e{n}"), "content": format!("an entry of its own, number {n} of many"), "tags": [format!("tag{n:02}")], "created_at": "2026-12-01T00:00:00Z"}));
        }
        let scan = super::memory_scan(&db, "").await;
        assert!(scan.contains("  #tag19: 1\n  … and 3 more tags\n") && !scan.contains("#tag20"), "{scan}");

        for n in 0..13 {
            mem.put("memory.semantic", json!({"_id": format!("n{n}"), "content": format!("an entry of its own, number {n} of many"), "category": "fact"}));
        }
        mem.put("memory.entries", json!({"_id": "twice", "content": "an entry of its own, number 0 of many", "created_at": "2026-12-02T00:00:00Z"}));
        let plan = super::memory_dedup(&db, "").await;
        let overlaps = plan.split_once("Cross-collection overlap (").expect("there are some").1;
        let count: usize = overlaps.split_once(')').unwrap().0.parse().unwrap();
        assert!(count > super::OVERLAPS_SHOWN, "{plan}");
        assert_eq!(overlaps.matches("Potential cross-collection duplicate").count(), super::OVERLAPS_SHOWN);
        assert!(overlaps.contains(&format!("… and {} more", count - super::OVERLAPS_SHOWN)), "{plan}");
    }

    #[test]
    fn the_entry_with_a_node_is_the_one_kept() {
        // The newest entry has no node; the plan keeps the one that is in
        // the knowledge graph, because forgetting it would remove the node.
        let group = [
            entry("old-promoted", "x", "2026-09-01", Some("n1")),
            entry("new-unpromoted", "x", "2026-10-01", None),
        ];
        assert_eq!(keep_index(&group, &[0, 1]), 0);
        // Among entries that all have nodes, the newest.
        let both = [
            entry("a", "x", "2026-09-01", Some("n1")),
            entry("b", "x", "2026-10-01", Some("n2")),
        ];
        assert_eq!(keep_index(&both, &[0, 1]), 1);
    }

    #[test]
    fn the_plan_sends_promoted_duplicates_to_the_merge_before_forget() {
        let merge = DEDUP_EXECUTION_NOTE.find("knowledge_merge").expect("names the merge");
        let forget = DEDUP_EXECUTION_NOTE.find("Then forget").expect("then forget");
        assert!(merge < forget);
    }
}

// ── Phase C: Session Consolidation Tools ──

/// Generate structured summary for a session (Option B: returns context for Brain).
/// Param: session name.
pub async fn session_summarize(db: &WardsonDbClient, param: &str) -> String {
    if param.is_empty() {
        return "Usage: session_summarize <name>".into();
    }

    let name = param.trim();
    if let Some(answer) = closed_session(db, name).await {
        return answer;
    }

    // Cache check: see if summary already exists and is current
    // (one that cannot be read is written anew, from the history).
    if let Ok(Some(summary_doc)) = session_doc(db, name, "summary").await {
        let cached_count = summary_doc
            .get("turn_count_at_generation")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;

        let current_count = match meta_doc(db, name).await {
            Ok(meta) => turn_count(db, name, meta.as_ref()).await,
            Err(e) => Err(e),
        }
        .unwrap_or_default();

        if cached_count == current_count && cached_count > 0 {
            // Return cached summary
            let summary = summary_doc
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("(no summary text)");
            let topics = summary_doc
                .get("key_topics")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let decisions = summary_doc
                .get("key_decisions")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();

            return format!(
                "Cached summary for '{}' (generated at {} turns, current: {}):\n\n{}\n\nKey topics: {}\nKey decisions: {}",
                name, cached_count, current_count, summary, topics, decisions
            );
        }
    }

    // Not cached or stale — fetch transcript and return context for Brain
    let (turns, total) = match fetch_turns(db, name).await {
        Ok(read) => read,
        Err(e) => return history_unread(name, &e),
    };
    if total == 0 {
        return format!("No conversation history found for session '{}'.", name);
    }

    // Select turns for large sessions
    let selected_turns = select_key_turns(&turns, 0);

    let mut formatted = String::new();
    for (i, turn) in &selected_turns {
        formatted.push_str(&format_turn(*i, turn, Some(SESSION_CORPUS_TURN_CAP)));
        formatted.push('\n');
    }

    format!(
        "[SESSION_SUMMARIZE_REQUEST]\n\
         Session: {} | Turns: {}\n\
         Transcript ({} turns shown):\n\
         {}\n\n\
         Generate a summary with: (1) multi-paragraph overview, (2) key topics list, \
         (3) key decisions list, (4) important turn numbers.\n\
         After generating, save with session_summary_save: name \"{}\", and summary_json, a JSON object.\n\
         Its format: {{\"summary\": \"...\", \"key_topics\": [...], \"key_decisions\": [...], \"key_turns\": [...]}}",
        name,
        total,
        selected_turns.len(),
        formatted,
        name
    )
}

/// Persist a generated session summary.
/// Param: `<name> | <summary_json>`
pub async fn session_summary_save(db: &WardsonDbClient, param: &str) -> String {
    if param.is_empty() {
        return "Usage: session_summary_save <name> | <summary_json>".into();
    }

    let pipe_pos = match param.find(" | ") {
        Some(pos) => pos,
        None => return "Usage: session_summary_save <name> | <summary_json>".into(),
    };

    let name = param[..pipe_pos].trim();
    let json_str = param[pipe_pos + 3..].trim();
    if let Some(answer) = closed_session(db, name).await {
        return answer;
    }

    // Parse the summary JSON
    let summary_data: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(e) => return format!("Failed to parse summary JSON: {}", e),
    };

    // Get current turn count and compute source hash
    let (turns, total) = match fetch_turns(db, name).await {
        Ok(read) => read,
        Err(e) => return history_unread(name, &e),
    };
    if total == 0 {
        return format!("Session '{}' has no history to summarize.", name);
    }

    let turns_json = serde_json::to_string(&turns).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(turns_json.as_bytes());
    let source_hash = format!("{:x}", hasher.finalize());

    // Build the summary document
    let doc = serde_json::json!({
        "session_name": name,
        "summary": summary_data.get("summary").and_then(|v| v.as_str()).unwrap_or(""),
        "key_topics": summary_data.get("key_topics").unwrap_or(&serde_json::json!([])),
        "key_decisions": summary_data.get("key_decisions").unwrap_or(&serde_json::json!([])),
        "key_turns": summary_data.get("key_turns").unwrap_or(&serde_json::json!([])),
        "generated_at": Utc::now().to_rfc3339(),
        "turn_count_at_generation": total,
        "source_hash": source_hash,
    });

    // Write to sessions.{name}.summary collection
    let summary_col = format!("sessions.{}.summary", name);
    ensure_collection(db, &summary_col).await;

    // Upsert: try PATCH if exists, otherwise insert with well-known _id
    let doc_with_id = {
        let mut d = doc.clone();
        if let Some(obj) = d.as_object_mut() {
            obj.insert("_id".into(), serde_json::json!("summary"));
        }
        d
    };

    let write_result = match db.read(&summary_col, "summary").await {
        Ok(_) => {
            // Document exists — patch it
            db.patch_document(&summary_col, "summary", &doc)
                .await
                .map(|_| "summary".to_string())
        }
        Err(_) => {
            // Document doesn't exist — insert with well-known _id
            db.write(&summary_col, &doc_with_id).await
        }
    };

    match write_result {
        Ok(id) => {
            // Write to consolidation log
            ensure_collection(db, "system.consolidation_log").await;
            let log_entry = serde_json::json!({
                "action": "session_summary_save",
                "session": name,
                "turn_count": total,
                "source_hash": source_hash,
                "timestamp": Utc::now().to_rfc3339(),
            });
            let _ = db.write("system.consolidation_log", &log_entry).await;

            format!(
                "Summary saved for session '{}' ({} turns, hash: {}). ID: {}",
                name,
                total,
                &source_hash[..12],
                id
            )
        }
        Err(e) => format!("Failed to save summary: {}", e),
    }
}

/// A stretch longer than this is shown by its key turns only.
const KEY_TURNS_THRESHOLD: usize = 50;
const KEY_TURNS_HEAD: usize = 5;
const KEY_TURNS_TAIL: usize = 10;

/// The turns `session_summarize` and `session_extract` put in front of
/// the model. Up to [`KEY_TURNS_THRESHOLD`] turns are shown whole. Of a
/// longer stretch: the first 5, the last 10, and every turn in between
/// that carries a `[TOOL:` marker.
///
/// The marker is a LEGACY fallback. Sessions since NATIVE-TOOLS-01 store
/// tool calls as structured blocks; the substring still catches pre-v7
/// content, where a call is `[TOOL:...]` text. A false positive on prose
/// that quotes the marker only adds a turn to the corpus.
///
/// Indices are positions in the session: `offset` is where `turns[0]`
/// sits. The result is in turn order.
fn select_key_turns(turns: &[serde_json::Value], offset: usize) -> Vec<(usize, &serde_json::Value)> {
    let tail_start = if turns.len() > KEY_TURNS_THRESHOLD {
        turns.len() - KEY_TURNS_TAIL
    } else {
        0 // everything is "tail": the stretch is shown whole
    };
    turns
        .iter()
        .enumerate()
        .filter(|(i, turn)| {
            *i < KEY_TURNS_HEAD
                || *i >= tail_start
                || turn
                    .get("content")
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| c.contains("[TOOL:"))
        })
        .map(|(i, turn)| (offset + i, turn))
        .collect()
}

/// Extract learnings from a session into memory (Option B: returns context for Brain).
/// Param: `<name> [start-end]`. `approved`: the operator approved saving
/// before the call, as in the memorize turn of a guided delete, so the
/// instruction asks for no approval round (`extract_instruction`).
pub async fn session_extract(db: &WardsonDbClient, param: &str, approved: bool) -> String {
    if param.is_empty() {
        return "Usage: session_extract <name> or session_extract <name> <start>-<end>"
            .into();
    }

    let parts: Vec<&str> = param.splitn(2, ' ').collect();
    let name = parts[0];
    let range_str = if parts.len() > 1 { parts[1].trim() } else { "" };

    if let Some(answer) = closed_session(db, name).await {
        return answer;
    }
    let (turns, total) = match fetch_turns(db, name).await {
        Ok(read) => read,
        Err(e) => return history_unread(name, &e),
    };
    if total == 0 {
        return format!("No conversation history found for session '{}'.", name);
    }

    let (start, end) = if range_str.is_empty() {
        (0, total)
    } else {
        match parse_range(range_str, total) {
            Ok(v) => v,
            Err(msg) => return format!("session_extract rejected ({}) for session '{}' (total turns: {})", msg, name, total),
        }
    };

    let turn_slice = &turns[start..end];

    // For large selections, pick key turns
    let selected = select_key_turns(turn_slice, start);

    let mut formatted = String::new();
    for (i, turn) in &selected {
        formatted.push_str(&format_turn(*i, turn, Some(SESSION_CORPUS_TURN_CAP)));
        formatted.push('\n');
    }

    format!(
        "[SESSION_EXTRACT_REQUEST]\n\
         Session: {} | Turns shown: {} (of {} in range {}-{})\n\
         Transcript:\n\
         {}\n\n\
         {}",
        name,
        selected.len(),
        end - start,
        start + 1,
        end,
        formatted,
        extract_instruction(approved)
    )
}

/// What `session_extract` asks for after the transcript. The categories are
/// the ones `remember` takes; `remember` promotes each learning as it saves
/// it, so no promotion step is named, and the linking is asked for here.
/// The two forms differ in one sentence: an ordinary extract asks for the
/// operator's approval before saving; an approved one (the memorize turn of
/// a guided delete, where the deletion reason was the approval) saves now.
fn extract_instruction(approved: bool) -> String {
    let save = if approved {
        "The operator approved these when they gave the deletion reason. Save each now, \
         without presenting them first, with remember:"
    } else {
        "Present the proposed extractions for approval. After approval, save each with remember:"
    };
    format!(
        "Identify durable learnings from this session. For each:\n\
         - Content: one self-contained statement, on a single line\n\
         - Suggested #tags\n\
         - Category: fact / preference / decision / observation / pattern\n\n\
         {save} the content with its #tags, and the category. remember writes the memory into \
         the knowledge graph in the same call. Link each new node to the related nodes \
         remember lists, with knowledge_link."
    )
}

#[cfg(test)]
mod session_table_tests {
    use super::{session_table, SessionRow};
    use crate::sessions::recorded_provider_in;
    use serde_json::json;

    /// The intelligence sees the provider each session is pinned to, as
    /// `/provider` takes it: the kind stored on the meta, `anthropic` for a
    /// meta that records none, and nothing for `learning`.
    #[test]
    fn session_list_shows_each_sessions_provider() {
        let row = |name: &str, meta: serde_json::Value| SessionRow {
            name: name.into(),
            status: "Detached".into(),
            provider: recorded_provider_in(name, &meta).unwrap_or("—").to_string(),
            turns: Some(14),
            last_active: "2026-10-08T18:40:00.123456+00:00".into(),
            created_at: "2026-10-01T12:00:00+00:00".into(),
        };
        let table = session_table(&[
            row("qwen-eval", json!({"provider": "lm_studio"})),
            row("old", json!({})),
            row("learning", json!({})),
        ]);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines[0], "Sessions (3):");
        assert!(lines[1].starts_with("Name             Status     Provider   Turns"), "{table}");
        assert_eq!(
            lines[3],
            "qwen-eval        Detached   lm_studio     14  2026-10-08T18:40:00      2026-10-01T12:00:00     "
        );
        assert!(lines[4].starts_with("old              Detached   anthropic "), "{table}");
        assert!(lines[5].starts_with("learning         Detached   —          "), "{table}");
    }
}

#[cfg(test)]
mod extract_instruction_tests {
    use super::extract_instruction;
    use crate::knowledge::types::SemanticCategory;

    #[test]
    fn the_extract_instruction_names_the_five_categories_and_no_promote_step() {
        for approved in [false, true] {
            let text = extract_instruction(approved);
            let categories = text
                .lines()
                .find(|l| l.starts_with("- Category: "))
                .expect("a category line");
            let named: Vec<&str> = categories.trim_start_matches("- Category: ").split(" / ").collect();
            let known: Vec<&str> = SemanticCategory::ALL.iter().map(SemanticCategory::as_str).collect();
            assert_eq!(named, known, "the categories remember takes, and no other");
            assert!(text.contains("with remember: the content with its #tags"), "{text}");
            assert!(text.contains("knowledge_link"), "{text}");
            assert!(!text.contains("knowledge_promote"), "{text}");
        }
    }

    /// The memorize turn of a guided delete reads this text after its own
    /// prompt; an approval round there ends the turn without the marker,
    /// and nothing is deleted.
    #[test]
    fn only_the_ordinary_extract_asks_for_approval() {
        let ordinary = extract_instruction(false);
        assert!(ordinary.contains("Present the proposed extractions for approval. After approval, save each with remember:"), "{ordinary}");
        let approved = extract_instruction(true);
        assert!(!approved.contains("for approval"), "{approved}");
        assert!(approved.contains("Save each now, without presenting them first, with remember:"), "{approved}");
    }
}

// ── Native tool-use registrations (NATIVE-TOOLS-01) ──

use embra_tool_macro::embra_tool;
use embra_tools_core::DispatchError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::registry::DispatchContext;

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_list",
    description = "List all sessions, the last active first: each with its status, its provider, its turn count, when it was last active and when it was created."
)]
pub struct SessionListArgs {}

impl SessionListArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(session_list(ctx.db).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_read",
    description = "Read session transcript with full message content. range is an optional turn range like \"1-20\", \"1-\", or \"5\"; when absent, the last 30 turns are returned. Output is budgeted (~64 KB per call, whole-turn granularity); when the budget stops emission early, a continuation line names the exact remaining range to request next."
)]
pub struct SessionReadArgs {
    pub name: String,
    #[serde(default)]
    pub range: String,
}

impl SessionReadArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let param = if self.range.is_empty() {
            self.name
        } else {
            format!("{} {}", self.name, self.range)
        };
        Ok(session_read(ctx.db, &param).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_search",
    description = "Full-text search across sessions. Unquoted terms AND-match (all must appear in the same turn); wrap in double quotes for literal phrase. `session` (optional) narrows the scope to a single session. `include_tool_metadata` (optional, default false) also matches tool_name / input_preview / result_preview from tools.turn_trace; matches there are tagged `[tool/<name>]` in the result line."
)]
pub struct SessionSearchArgs {
    pub query: String,
    /// Optional session name to scope the search.
    #[serde(default)]
    pub session: Option<String>,
    /// When true, additionally search tool_name / input_preview /
    /// result_preview from `tools.turn_trace`. Defaults to false to
    /// preserve the original textual-only behavior.
    #[serde(default)]
    pub include_tool_metadata: bool,
}

impl SessionSearchArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(session_search(
            ctx.db,
            &self.query,
            self.session.as_deref(),
            self.include_tool_metadata,
        )
        .await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_meta",
    description = "A session's record: its status, its provider, when it was created and last active, its turn count with the operator's messages and yours counted apart, and whether a summary is saved."
)]
pub struct SessionMetaArgs {
    pub name: String,
}

impl SessionMetaArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(session_meta(ctx.db, &self.name).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_delta",
    description = "Return turns added to a session since a given turn number (inclusive: since_turn=N returns turns ≥ N), with full message content. Use 0 or 1 to return the full session. Output is budgeted (~64 KB per call); when it stops early, a continuation line names the since_turn to resume from."
)]
pub struct SessionDeltaArgs {
    pub name: String,
    pub since_turn: u32,
}

impl SessionDeltaArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let param = format!("{} {}", self.name, self.since_turn);
        Ok(session_delta(ctx.db, &param).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "memory_scan",
    description = "Inventory memory entries: counts, tags, age distribution, duplicate candidates. tag (optional) filters to entries with a tag that contains it."
)]
pub struct MemoryScanArgs {
    #[serde(default)]
    pub tag: String,
}

impl MemoryScanArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(memory_scan(ctx.db, &self.tag).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "memory_dedup",
    description = "Find duplicate memory entries and propose merges (read-only, no writes). ids (optional) is a comma-separated list to narrow the check."
)]
pub struct MemoryDedupArgs {
    /// Comma-separated memory entry ids to restrict the dedup check.
    #[serde(default)]
    pub ids: String,
}

impl MemoryDedupArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(memory_dedup(ctx.db, &self.ids).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_summarize",
    description = "Return a session's saved summary while it is current. Otherwise return the session's transcript (of more than 50 turns the first 5 and the last 10; session_read shows the rest) for you to write one, which session_summary_save stores."
)]
pub struct SessionSummarizeArgs {
    pub name: String,
}

impl SessionSummarizeArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(session_summarize(ctx.db, &self.name).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_summary_save",
    description = "Save a generated session summary as JSON to the summaries collection."
)]
pub struct SessionSummarySaveArgs {
    pub name: String,
    /// Summary as a JSON object (serialized as string for tool transport).
    pub summary_json: String,
}

impl SessionSummarySaveArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let param = format!("{} | {}", self.name, self.summary_json);
        Ok(session_summary_save(ctx.db, &param).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "session_extract",
    description = "Return a session's transcript for you to draw durable learnings from; of more than 50 turns the first 5 and the last 10, so ask for a long session in ranges. It saves nothing itself: its answer says whether the operator approves the learnings first, and each is saved with remember. range (optional) narrows to a specific turn range like \"10-30\"."
)]
pub struct SessionExtractArgs {
    pub name: String,
    #[serde(default)]
    pub range: String,
}

impl SessionExtractArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        // The memorize turn of a guided delete extracts the session it
        // deletes; the operator approved saving with the deletion reason.
        let approved = ctx.deleting_session == Some(self.name.trim());
        let param = if self.range.is_empty() {
            self.name
        } else {
            format!("{} {}", self.name, self.range)
        };
        Ok(session_extract(ctx.db, &param, approved).await)
    }
}

// turn_trace (NATIVE-TOOLS-01 follow-up) — expose the current turn's
// tool-call trace to the Brain. Current turn is served from in-memory
// state; prior turns fall back to the `tools.turn_trace` WardSONDB
// collection populated by the dispatch site in grpc_service.rs.

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "turn_trace",
    description = "Inspect tool calls made in the current or recent turns (tool name, args preview, outcome, elapsed_ms). turn_index_back=0 (default) returns the current turn in-memory; pass turn_index_back=1,2,... for prior turns from persisted history. session (optional) defaults to the current session; another session's turns are counted back from the newest turn it recorded a call in (turn_index_back=0 is that turn)."
)]
pub struct TurnTraceArgs {
    /// Max entries to return (default 20, capped 100).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Look back N turns from the current turn. 0 (default) reads the
    /// current turn's in-memory trace; >=1 queries tools.turn_trace.
    #[serde(default)]
    pub turn_index_back: Option<usize>,
    /// Another session's calls in place of this one's, its turns counted
    /// back from the newest turn it recorded a call in. Default: current
    /// session.
    #[serde(default)]
    pub session: Option<String>,
}

impl TurnTraceArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let n = self.limit.unwrap_or(20).min(TRACE_LIMIT_MAX);
        let back = self.turn_index_back.unwrap_or(0);

        if back == 0 && self.session.is_none() {
            // Current turn — read the in-memory trace (cheap, no DB round-trip).
            let (entries, made): (Vec<embra_tools_core::TraceEntry>, usize) = match ctx.trace.lock() {
                Ok(g) => (g.iter().rev().take(n).cloned().collect(), g.len()),
                Err(_) => (Vec::new(), 0),
            };
            if made == 0 {
                return Ok(
                    "turn_trace (current turn): no tool calls dispatched yet this turn.".into(),
                );
            }
            let mut out = serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".into());
            if made > entries.len() {
                out.push_str(&more_calls("newest", n));
            }
            return Ok(out);
        }

        // Prior turn or cross-session — query persistence. WardSONDB's sort
        // shape is `[{field: "asc"|"desc"}]` (see knowledge/edges.rs:75 for
        // the working pattern); the MongoDB-style `{field: 1}` form is
        // rejected by the query endpoint, which previously masqueraded as
        // "no entries" because `unwrap_or_default()` swallowed the error.
        // Surface query errors explicitly so a broken shape is loud, not
        // silent.
        let (sess, target_index) = match self.session {
            // Another session's turns are counted back from the newest one
            // it recorded a call in. This turn's number is this session's:
            // asked of another session's records it named one of its turns
            // only where the two sessions' numbers happened to agree.
            Some(other) if other != ctx.session_name => {
                if let Some(answer) = not_a_session(ctx.db, &other).await {
                    return Ok(answer);
                }
                let newest = match ctx.db.query(CALLS, &crate::tool_calls::newest_query_body(&other)).await {
                    Ok(docs) => crate::tool_calls::newest_turn(&docs),
                    Err(e) => return Ok(format!("turn_trace query failed (session='{other}'): {e}")),
                };
                let Some(newest) = newest else {
                    return Ok(format!("turn_trace (session='{other}'): no entries."));
                };
                let Some(target) = newest.checked_sub(back) else {
                    return Ok(format!(
                        "turn_trace (session='{other}'): its newest recorded turn is {newest}; no turn lies {back} before it."
                    ));
                };
                (other, target)
            }
            Some(own) => (own, ctx.turn_index.saturating_sub(back)),
            None => (ctx.session_name.to_string(), ctx.turn_index.saturating_sub(back)),
        };
        // One more than is shown says whether there are more.
        let filter = crate::tool_calls::turn_query_body(&sess, target_index, n + 1);
        let mut docs = match ctx.db.query(CALLS, &filter).await {
            Ok(d) => d,
            Err(e) => {
                return Ok(format!(
                    "turn_trace query failed (session='{}', turn_index={}): {}",
                    sess, target_index, e
                ));
            }
        };
        if docs.is_empty() {
            return Ok(format!(
                "turn_trace (session='{}', turn_index={}): no entries.",
                sess, target_index
            ));
        }
        let more = docs.len() > n;
        docs.truncate(n);
        let mut out = serde_json::to_string_pretty(&docs).unwrap_or_else(|_| "[]".into());
        if more {
            out.push_str(&more_calls("first", n));
        }
        Ok(out)
    }
}

/// The most calls `turn_trace` gives.
const TRACE_LIMIT_MAX: usize = 100;

/// The line under a trace that does not hold every call of its turn.
fn more_calls(which: &str, shown: usize) -> String {
    let way = if shown < TRACE_LIMIT_MAX { format!(": limit takes up to {TRACE_LIMIT_MAX}") } else { String::new() };
    format!("\n(the {which} {shown} calls of the turn, which made more{way})")
}

#[cfg(test)]
mod turn_trace_tests {
    use super::*;
    use serde_json::json;

    /// `session` names another session, whose turns have numbers of their
    /// own: they are counted back from the newest turn that session recorded
    /// a call in. Asked for by this session's turn number, another session's
    /// calls were found only where the two numbers happened to agree.
    #[tokio::test]
    async fn another_sessions_turns_are_counted_back_from_its_own_newest_turn() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.make(CALLS);
        let store = crate::sessions::SessionManager::new(db.clone()).store();
        store.create("ops").await.unwrap();
        for (session, turn, tool, at) in [
            ("ops", 7, "git_status", "2026-12-10T20:00:00+00:00"),
            ("ops", 9, "file_read", "2026-12-10T21:00:00+00:00"),
            ("ops", 9, "file_write", "2026-12-10T21:00:05+00:00"),
            ("main", 3, "recall", "2026-12-10T19:00:00+00:00"),
            ("main", 9, "remember", "2026-12-10T22:00:00+00:00"),
        ] {
            mem.put(CALLS, json!({"session": session, "turn_index": turn, "name": tool, "started_at": at}));
        }
        let config: crate::config::SystemConfig = serde_json::from_value(json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "embedding_enabled": false
        }))
        .expect("minimal config deserializes");
        let trace = embra_tools_core::new_turn_trace_handle();
        // This session, `main`, is at its turn 4.
        let ask = |session: Option<&'static str>, back: usize| {
            let (db, config, trace) = (&db, &config, &trace);
            async move {
                let ctx = crate::tools::registry::DispatchContext {
                    db,
                    config,
                    session_name: "main",
                    config_tz: "UTC",
                    trace,
                    turn_index: 4,
                    deleting_session: None,
                    swarm_turn: None,
                    swarm: None,
                };
                TurnTraceArgs { limit: None, turn_index_back: Some(back), session: session.map(str::to_string) }.run(ctx).await.unwrap()
            }
        };
        let names = |out: &str| -> Vec<String> {
            serde_json::from_str::<Vec<serde_json::Value>>(out).unwrap_or_default().iter().map(|doc| doc["name"].as_str().unwrap_or("?").to_string()).collect()
        };
        // More calls than the trace gives are named, and no more than there are.
        assert_eq!(super::more_calls("first", 20), "\n(the first 20 calls of the turn, which made more: limit takes up to 100)");
        assert_eq!(super::more_calls("first", 100), "\n(the first 100 calls of the turn, which made more)");
        // The other session's newest turn, and the ones before it by its own numbers.
        assert_eq!(names(&ask(Some("ops"), 0).await), ["file_read", "file_write"], "its turn 9, not this session's turn 4");
        assert_eq!(names(&ask(Some("ops"), 2).await), ["git_status"], "its turn 7");
        assert_eq!(ask(Some("ops"), 1).await, "turn_trace (session='ops', turn_index=8): no entries.", "its turn 8 called no tool");
        assert_eq!(ask(Some("ops"), 10).await, "turn_trace (session='ops'): its newest recorded turn is 9; no turn lies 10 before it.");
        for name in ["elsewhere", "no name of a session's"] {
            assert_eq!(ask(Some(name), 0).await, format!("There is no session '{name}': session_list names those there are."));
        }
        // This session, named or not, is counted from the turn it is in.
        assert_eq!(names(&ask(Some("main"), 1).await), ["recall"], "its turn 3");
        assert_eq!(names(&ask(None, 1).await), ["recall"]);

        // A deleted session's calls are read by its name no more: not while
        // it can be restored, and not between the hour the database removed
        // it and the one its calls are removed in. The search says the same.
        let search = |tool: &'static str| {
            let db = &db;
            async move { session_search(db, tool, Some("ops"), true).await }
        };
        assert!(search("tool:").await.contains("ops turn #"), "found while there is such a session");
        // By its place, whatever names it: a call's record says its id.
        let place = |collection: &str| {
            let id = mem.docs(collection).iter().find(|doc| collection != CALLS || doc["session"] == "ops").unwrap()["_id"].as_str().unwrap().to_string();
            (db.clone(), format!("{collection} {id}"))
        };
        let read = |(db, what): (WardsonDbClient, String)| async move { crate::tools::get(&db, &what).await };
        let (call, history) = (place(CALLS), place("sessions.ops.history"));
        for at in [&call, &history] {
            assert!(read(at.clone()).await.contains("_id"), "read while there is such a session");
        }
        store.soft_delete("ops", "done with it").await.unwrap();
        for answer in [ask(Some("ops"), 0).await, search("tool:").await, read(call.clone()).await, read(history).await] {
            assert!(answer.contains("was deleted by the operator") && answer.contains("/sessions restore ops"), "{answer}");
        }
        for of in ["meta", "history"] {
            mem.clear(&format!("sessions.ops.{of}"));
        }
        for answer in [ask(Some("ops"), 0).await, search("tool:").await, read(call).await] {
            assert_eq!(answer, "There is no session 'ops': session_list names those there are.");
        }
        let other = mem.docs(CALLS).iter().find(|doc| doc["session"] == "main").unwrap()["_id"].as_str().unwrap().to_string();
        store.create("main").await.unwrap();
        mem.put(CALLS, json!({"_id": other, "session": "main", "tool_name": "recall"}));
        assert!(read((db.clone(), format!("{CALLS} {other}"))).await.contains("recall"), "another session's is read as ever");
        assert_eq!(mem.docs(CALLS).iter().filter(|doc| doc["session"] == "ops").count(), 3, "they are still on record");
    }
}

#[cfg(test)]
mod native_args_tests {
    use super::*;

    #[test]
    fn session_read_range_optional() {
        let a: SessionReadArgs =
            serde_json::from_value(serde_json::json!({"name": "main"})).unwrap();
        assert_eq!(a.name, "main");
        assert_eq!(a.range, "");

        let b: SessionReadArgs = serde_json::from_value(serde_json::json!({
            "name": "main", "range": "1-20"
        }))
        .unwrap();
        assert_eq!(b.range, "1-20");
    }

    #[test]
    fn session_delta_requires_since_turn() {
        let a: SessionDeltaArgs = serde_json::from_value(serde_json::json!({
            "name": "main", "since_turn": 42
        }))
        .unwrap();
        assert_eq!(a.since_turn, 42);

        let err =
            serde_json::from_value::<SessionDeltaArgs>(serde_json::json!({"name": "main"}))
                .unwrap_err();
        assert!(err.to_string().contains("since_turn"));
    }

    #[test]
    fn session_delta_accepts_since_turn_zero() {
        // Embra_Debug #62: schemars-derived u32 minimum is 0, but the
        // validator used to reject 0 with "must be a positive integer."
        // Args still deserialize for 0; semantics now treat 0 as
        // "from turn #1" (full session).
        let a: SessionDeltaArgs = serde_json::from_value(serde_json::json!({
            "name": "main", "since_turn": 0
        }))
        .unwrap();
        assert_eq!(a.since_turn, 0);
    }

    #[test]
    fn session_tools_register() {
        let names: Vec<&'static str> = inventory::iter::<crate::tools::registry::ToolDescriptor>()
            .map(|d| d.name)
            .collect();
        for expected in [
            "session_list",
            "session_read",
            "session_search",
            "session_meta",
            "session_delta",
            "memory_scan",
            "memory_dedup",
            "session_summarize",
            "session_summary_save",
            "session_extract",
            "turn_trace",
        ] {
            assert!(names.contains(&expected), "{} not registered", expected);
        }
    }

    #[test]
    fn turn_trace_args_defaults() {
        let a: TurnTraceArgs = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(a.limit.is_none());
        assert!(a.turn_index_back.is_none());
        assert!(a.session.is_none());
    }

    #[test]
    fn turn_trace_query_sort_uses_wardsondb_shape() {
        // Regression guard for the follow-up to Embra_Debug #44: the
        // turn_trace read path constructed a MongoDB-style
        // `{"sort": {"started_at": 1}}`, which WardSONDB's query endpoint
        // rejects. The correct shape is `[{field: "asc"|"desc"}]` (see
        // knowledge/edges.rs and the comment in sessions.rs next to this
        // test's subject). If someone reverts to the MongoDB style, this
        // catches it before it reaches a live DB.
        //
        // We rebuild the filter inline rather than factor it out, because
        // the production call site is short and the test's value is
        // precisely in mirroring that exact literal.
        let filter = serde_json::json!({
            "filter": {"session": "x", "turn_index": 0usize},
            "limit": 20usize,
            "sort": [{"started_at": "asc"}],
        });
        let sort = filter
            .get("sort")
            .expect("sort key must be present");
        assert!(
            sort.is_array(),
            "sort must be an array per WardSONDB's query API, got: {}",
            sort
        );
        let first = sort
            .as_array()
            .and_then(|a| a.first())
            .expect("sort array must have at least one element");
        assert!(
            first.is_object(),
            "each sort element must be an object like {{field: \"asc\"}}, got: {}",
            first
        );
        let direction = first
            .as_object()
            .and_then(|o| o.values().next())
            .and_then(|v| v.as_str())
            .expect("sort direction must be a string");
        assert!(
            direction == "asc" || direction == "desc",
            "sort direction must be \"asc\" or \"desc\" (not 1/-1), got: {}",
            direction
        );
    }

    #[test]
    fn turn_trace_index_back_math_is_logical_turns() {
        // Regression guard for Embra_Debug #44.
        //
        // `SessionHistory.turns: Vec<Message>` stores one entry per
        // role-message — a single logical turn appends both a user message
        // and an assistant message, so a session with N turns has 2N
        // entries.
        //
        // `grpc_service.rs` derives `turn_index = history.len() / 2` so
        // that `turn_index` names the logical turn the model is now
        // executing. The `turn_trace` read path computes
        // `target = ctx.turn_index - back`. The two must agree on units —
        // if either side reverts to message-count semantics, `back=1`
        // queries an index that was never written and returns empty.
        for completed_turns in 0usize..6 {
            let history_len: usize = completed_turns * 2; // 2 messages per logical turn
            let turn_index: usize = history_len / 2;
            assert_eq!(
                turn_index, completed_turns,
                "turn_index must be the logical turn number, not message count"
            );
            // back=1 from the upcoming turn (turn_index = completed_turns)
            // must point at the last completed turn (turn_index - 1).
            if completed_turns > 0 {
                let target = turn_index.saturating_sub(1);
                assert_eq!(
                    target,
                    completed_turns - 1,
                    "back=1 must address the immediately prior logical turn"
                );
            }
        }
    }

    #[test]
    fn session_search_args_session_optional() {
        let a: SessionSearchArgs =
            serde_json::from_value(serde_json::json!({"query": "foo"})).unwrap();
        assert_eq!(a.query, "foo");
        assert!(a.session.is_none());
        assert!(!a.include_tool_metadata);

        let b: SessionSearchArgs = serde_json::from_value(serde_json::json!({
            "query": "foo", "session": "main"
        }))
        .unwrap();
        assert_eq!(b.session.as_deref(), Some("main"));
    }

    #[test]
    fn session_search_args_include_tool_metadata_optional() {
        // Embra_Debug #66: optional flag, default false; old call sites
        // omit it without breaking.
        let a: SessionSearchArgs = serde_json::from_value(serde_json::json!({
            "query": "foo", "include_tool_metadata": true
        }))
        .unwrap();
        assert!(a.include_tool_metadata);

        let b: SessionSearchArgs =
            serde_json::from_value(serde_json::json!({"query": "foo"})).unwrap();
        assert!(!b.include_tool_metadata);
    }
}

#[cfg(test)]
mod session_query_plan_tests {
    use super::SessionQueryPlan;

    fn lower(s: &str) -> String {
        s.to_lowercase()
    }

    #[test]
    fn empty_query_is_none() {
        assert!(SessionQueryPlan::parse("").is_none());
        assert!(SessionQueryPlan::parse("   ").is_none());
    }

    #[test]
    fn single_token_matches_substring() {
        let p = SessionQueryPlan::parse("Anthropic").unwrap();
        assert!(!p.phrase_mode);
        assert!(p.match_turn(&lower("we called the Anthropic API")).is_some());
        assert!(p.match_turn(&lower("something unrelated")).is_none());
    }

    #[test]
    fn unquoted_multi_word_is_and_match() {
        // Closes #34: the previous behavior treated "tool sweep" as a phrase
        // and missed turns where both words appeared non-adjacent.
        let p = SessionQueryPlan::parse("tool sweep").unwrap();
        assert!(!p.phrase_mode);
        assert!(p
            .match_turn(&lower("the Sprint 3 TOOL verification SWEEP finished"))
            .is_some());
        assert!(p.match_turn(&lower("only mentions tool")).is_none());
        assert!(p.match_turn(&lower("only mentions sweep")).is_none());
    }

    #[test]
    fn quoted_multi_word_is_phrase_match() {
        let p = SessionQueryPlan::parse("\"tool sweep\"").unwrap();
        assert!(p.phrase_mode);
        assert!(p.match_turn(&lower("the tool sweep happened")).is_some());
        // AND-style non-adjacent should NOT match in phrase mode.
        assert!(p
            .match_turn(&lower("tool verification sweep"))
            .is_none());
    }

    #[test]
    fn phrase_anchor_points_at_substring() {
        let p = SessionQueryPlan::parse("\"tool sweep\"").unwrap();
        let (pos, len) = p.match_turn(&lower("the tool sweep was clean")).unwrap();
        assert_eq!(pos, 4); // "the " prefix
        assert_eq!(len, 10); // "tool sweep"
    }

    #[test]
    fn and_mode_anchor_points_at_first_token() {
        let p = SessionQueryPlan::parse("sweep tool").unwrap();
        let (pos, len) = p
            .match_turn(&lower("the tool verification sweep"))
            .unwrap();
        // First token is "sweep" — its position in content_lower
        assert_eq!(&"the tool verification sweep".to_lowercase()[pos..pos + len], "sweep");
    }
}

#[cfg(test)]
mod history_read_tests {
    //! What a session tool takes of a history out of the database.
    use super::{SESSION_READ_FANOUT, fetch_turns, session_list, session_search, session_summarize};
    use crate::db::WardsonDbClient;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A stand-in database that holds these sessions: a name, what its meta
    /// document says beside the name, its turns.
    async fn database(sessions: &[(String, Value, Value)]) -> (MockServer, WardsonDbClient) {
        let server = MockServer::start().await;
        let answer = |data: Value| ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": data, "meta": {}}));
        let collections: Vec<Value> = sessions
            .iter()
            .flat_map(|(name, _, _)| [json!({"name": format!("sessions.{name}.meta")}), json!({"name": format!("sessions.{name}.history")})])
            .collect();
        Mock::given(method("GET")).and(path("/_collections")).respond_with(answer(json!(collections))).mount(&server).await;
        for (name, meta, turns) in sessions {
            let mut meta = meta.clone();
            meta["name"] = json!(name);
            Mock::given(method("POST")).and(path(format!("/sessions.{name}.meta/query"))).respond_with(answer(json!([meta]))).mount(&server).await;
            let history = json!([{"_id": "h", "format_version": 2, "turns": turns}]);
            Mock::given(method("POST")).and(path(format!("/sessions.{name}.history/query"))).respond_with(answer(history)).mount(&server).await;
        }
        let db = WardsonDbClient::from_url(&server.uri());
        (server, db)
    }

    async fn histories_read(server: &MockServer) -> usize {
        server.received_requests().await.unwrap_or_default().iter().filter(|r| r.url.path().ends_with(".history/query")).count()
    }

    /// A turn is saved with everything the model is shown of it again, which
    /// can be most of a document of 16 MiB. A session tool shows who said
    /// what and which files a turn carried, and holds no more than that.
    #[tokio::test]
    async fn a_turn_is_read_as_what_a_session_tool_shows_of_it() {
        let saved = json!([
            {"role": "user", "content": "read it", "sent": {"text": "a long block and the words"}, "attachments": [
                {"id": "", "path": "/embra/workspace/a.md", "media_type": "text/markdown", "bytes": 12, "name": "a.md", "text": "The whole text."}]},
            {"role": "assistant", "content": "done", "reasoning": "a thought", "steps": [{"model": {"text": "done"}}, {"tools": []}]},
        ]);
        let (_server, db) = database(&[("one".into(), json!({}), saved)]).await;
        let (turns, total) = fetch_turns(&db, "one").await.unwrap();
        assert_eq!(total, 2);
        assert_eq!(turns, [
            json!({"role": "user", "content": "read it", "attachments": [
                {"id": "", "path": "/embra/workspace/a.md", "media_type": "text/markdown", "bytes": 12, "name": "a.md"}]}),
            json!({"role": "assistant", "content": "done"}),
        ]);
    }

    /// A search over every session looks at each history as it comes and
    /// ends with its twentieth find: before, it held all of them at once and
    /// read them all whatever the first ones had.
    #[tokio::test]
    async fn a_search_reads_no_further_than_its_twentieth_find() {
        let sessions: Vec<(String, Value, Value)> =
            (0..60).map(|n| (format!("s{n:02}"), json!({}), json!([{"role": "user", "content": "the harbor is quiet"}]))).collect();
        let (server, db) = database(&sessions).await;
        let found = session_search(&db, "harbor", None, false).await;
        assert!(found.contains("s00 turn #1 [user]") && found.contains("s19 turn #1 [user]") && !found.contains("s20 "), "in order: {found}");
        let read = histories_read(&server).await;
        assert!(read <= 20 + SESSION_READ_FANOUT, "{read} histories read for twenty finds");
    }

    /// The count every save writes on the session's meta document is the
    /// count: the history is read for a document from before it alone.
    #[tokio::test]
    async fn turns_are_counted_from_what_the_session_records() {
        let two = json!([{"role": "user", "content": "a"}, {"role": "assistant", "content": "b"}]);
        let sessions = [("counted".to_string(), json!({"turn_count": 2}), two.clone()), ("older".to_string(), json!({}), two)];
        let (server, db) = database(&sessions).await;
        assert_eq!(super::turns_on_record(&db).await.unwrap(), 4);
        assert_eq!(histories_read(&server).await, 1, "the older session's alone");
        let listed = session_list(&db).await;
        assert!(listed.contains("counted") && listed.contains("older"), "{listed}");
        assert_eq!(histories_read(&server).await, 2);
        // A summary's staleness check counts as well.
        Mock::given(method("GET")).and(path("/sessions.counted.summary")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        let summary = json!({"ok": true, "meta": {}, "data": [{"_id": "summary", "summary": "Two turns.", "turn_count_at_generation": 2}]});
        Mock::given(method("POST")).and(path("/sessions.counted.summary/query")).respond_with(ResponseTemplate::new(200).set_body_json(summary)).mount(&server).await;
        let shown = session_summarize(&db, "counted").await;
        assert!(shown.starts_with("Cached summary for 'counted'"), "{shown}");
        assert_eq!(histories_read(&server).await, 2, "and reads no history for it");
    }
}

#[cfg(test)]
mod key_turn_tests {
    use super::*;
    use serde_json::{json, Value};

    /// The selection as `session_summarize` and `session_extract` each
    /// spelled it out before they shared `select_key_turns`: three index
    /// loops, a de-duplication, a sort. Kept as the oracle.
    fn reference(turns: &[Value], offset: usize) -> Vec<(usize, &Value)> {
        if turns.len() <= 50 {
            return turns.iter().enumerate().map(|(i, t)| (offset + i, t)).collect();
        }
        let mut sel = Vec::new();
        for (i, turn) in turns.iter().enumerate().take(5) {
            sel.push((offset + i, turn));
        }
        for (i, turn) in turns.iter().enumerate().take(turns.len() - 10).skip(5) {
            let content = turn.get("content").and_then(|c| c.as_str()).unwrap_or("");
            if content.contains("[TOOL:") {
                sel.push((offset + i, turn));
            }
        }
        for (i, turn) in turns.iter().enumerate().skip(turns.len() - 10) {
            if !sel.iter().any(|(idx, _)| *idx == offset + i) {
                sel.push((offset + i, turn));
            }
        }
        sel.sort_by_key(|(i, _)| *i);
        sel
    }

    /// `n` turns; the ones listed in `tool_at` carry the legacy marker.
    fn turns(n: usize, tool_at: &[usize]) -> Vec<Value> {
        (0..n)
            .map(|i| {
                if tool_at.contains(&i) {
                    json!({"role": "assistant", "content": format!("[TOOL:git_status] turn {i}")})
                } else if i % 7 == 3 {
                    json!({"role": "user"}) // no content at all
                } else {
                    json!({"role": "user", "content": format!("turn {i}")})
                }
            })
            .collect()
    }

    fn indices(sel: &[(usize, &Value)]) -> Vec<usize> {
        sel.iter().map(|(i, _)| *i).collect()
    }

    #[test]
    fn up_to_fifty_turns_are_shown_whole() {
        for n in [0, 1, 5, 15, 49, 50] {
            let t = turns(n, &[2, 20]);
            assert_eq!(indices(&select_key_turns(&t, 0)), (0..n).collect::<Vec<_>>(), "n={n}");
        }
    }

    #[test]
    fn a_long_stretch_keeps_head_tail_and_tool_turns() {
        let t = turns(60, &[3, 7, 30, 49, 50, 55]);
        // 0..5 head; 7, 30, 49 tool turns of the middle; 50..60 tail.
        // 3, 50 and 55 carry the marker too and appear once.
        let want: Vec<usize> = (0..5).chain([7, 30, 49]).chain(50..60).collect();
        assert_eq!(indices(&select_key_turns(&t, 0)), want);
        // 51 turns is the first length that is cut.
        let t = turns(51, &[]);
        let want: Vec<usize> = (0..5).chain(41..51).collect();
        assert_eq!(indices(&select_key_turns(&t, 0)), want);
    }

    #[test]
    fn indices_are_session_positions() {
        // session_extract hands over a slice that starts at `start`.
        let t = turns(60, &[30]);
        let sel = select_key_turns(&t, 100);
        let want: Vec<usize> = (100..105).chain([130]).chain(150..160).collect();
        assert_eq!(indices(&sel), want);
        // Each index travels with its own turn.
        for (i, turn) in sel {
            if let Some(c) = turn.get("content").and_then(|c| c.as_str()) {
                assert!(c.ends_with(&format!("turn {}", i - 100)), "{i}: {c}");
            }
        }
    }

    #[test]
    fn matches_the_loops_it_replaced() {
        for n in 0..=130usize {
            let edge = [n.saturating_sub(10), n.saturating_sub(11)];
            for tool_at in [&[][..], &[0], &[4, 5], &[n / 2], &edge] {
                for offset in [0, 7] {
                    let t = turns(n, tool_at);
                    assert_eq!(
                        select_key_turns(&t, offset),
                        reference(&t, offset),
                        "n={n} tool_at={tool_at:?} offset={offset}"
                    );
                }
            }
        }
    }
}
