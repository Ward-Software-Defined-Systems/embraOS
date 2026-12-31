//! The reminder tools: `countdown` and `reminder_list`, and `check_reminders`,
//! which the proactive loop runs.

use std::collections::HashSet;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use embra_tool_macro::embra_tool;
use embra_tools_core::DispatchError;
use schemars::JsonSchema;

use super::{ensure_collection, parse_duration};
use crate::db::WardsonDbClient;
use crate::tools::registry::DispatchContext;

async fn countdown(db: &WardsonDbClient, duration: &str, message: &str, act: bool) -> String {
    if duration.trim().is_empty() {
        return "Usage: countdown <duration> <message>\nExample: countdown 5m Check the build".into();
    }
    let Some((seconds, message)) = duration_and_message(duration, message) else {
        return format!("Could not parse duration '{}'. Use formats like: 5m, 30s, 1h, '20 minutes'", duration.trim());
    };
    let message = if message.trim().is_empty() { default_countdown_message() } else { message };
    let message = message.as_str();

    let now = Utc::now();
    let trigger_at = now + chrono::Duration::seconds(seconds as i64);

    ensure_collection(db, "reminders").await;

    let doc = reminder_doc(message, trigger_at, now, act);

    match db.write("reminders", &doc).await {
        Ok(id) => format!(
            "Reminder set. Will fire at {} (in {}s).{}\nID: {}",
            trigger_at.format("%H:%M:%S UTC"),
            seconds,
            if act { " You will be given a turn to act on it when it fires." } else { "" },
            id
        ),
        Err(e) => format!("Failed to set reminder: {}", e),
    }
}

/// A countdown's duration in seconds, and its message. The duration is
/// read whole first: "20 minutes" is one duration, and cut at its space it
/// was 20 seconds with "minutes" at the head of the message. A duration
/// that carries the message too ("5m Check the build", "20 minutes Check
/// the build") is read by its leading words that are one, two before one,
/// and the rest goes before the message. A bare number followed by words
/// is not taken for seconds. `None`: no duration reads.
fn duration_and_message(duration: &str, message: &str) -> Option<(u64, String)> {
    let duration = duration.trim();
    let whole = parse_duration(duration);
    if whole > 0 {
        return Some((whole, message.to_string()));
    }
    let words: Vec<&str> = duration.split_whitespace().collect();
    for take in [2, 1] {
        if words.len() <= take {
            continue;
        }
        let head = words[..take].join(" ");
        if take == 1 && head.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let seconds = parse_duration(&head);
        if seconds > 0 {
            let rest = words[take..].join(" ");
            let message = if message.trim().is_empty() || message == default_countdown_message() { rest } else { format!("{rest} {message}") };
            return Some((seconds, message));
        }
    }
    None
}

/// A reminder as it is stored. `act` asks for a model turn when it fires
/// (`proactive::ActTrigger`); a record without the field does not.
fn reminder_doc(
    message: &str,
    trigger_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
    act: bool,
) -> serde_json::Value {
    serde_json::json!({
        "message": message,
        "trigger_at": trigger_at.to_rfc3339(),
        "created_at": now.to_rfc3339(),
        "fired": false,
        "act": act,
    })
}

/// Which reminders `reminder_list` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ReminderFilter {
    #[default]
    Pending,
    Fired,
    All,
}

impl ReminderFilter {
    fn label(self) -> &'static str {
        match self {
            ReminderFilter::Pending => "pending",
            ReminderFilter::Fired => "fired",
            ReminderFilter::All => "all",
        }
    }
}

/// `reminder_list`'s default and most.
pub(crate) const REMINDER_LIST_DEFAULT: usize = 20;

pub(crate) const REMINDER_LIST_MAX: usize = 100;

/// The limit a call asked for, within bounds.
pub(crate) fn reminder_list_limit(limit: Option<u32>) -> usize {
    (limit.map(|n| n as usize).unwrap_or(REMINDER_LIST_DEFAULT)).clamp(1, REMINDER_LIST_MAX)
}

/// The query behind a filter: pending reminders soonest first (a record
/// without `fired` is pending, hence the `$or`, as in
/// `due_reminders_query_body`), fired ones newest first. `All` reads the
/// whole collection instead (`fetch_collection`); there is no query.
pub(crate) fn reminder_list_query_body(filter: ReminderFilter, limit: usize) -> Option<serde_json::Value> {
    match filter {
        ReminderFilter::Pending => Some(serde_json::json!({
            "filter": {"$or": [{"fired": false}, {"fired": {"$exists": false}}]},
            "sort": [{"trigger_at": "asc"}, {"_id": "asc"}],
            "limit": limit,
        })),
        ReminderFilter::Fired => Some(serde_json::json!({
            "filter": {"fired": true},
            "sort": [{"trigger_at": "desc"}, {"_id": "desc"}],
            "limit": limit,
        })),
        ReminderFilter::All => None,
    }
}

/// A stored time in the operator's zone, or the text as stored.
fn reminder_local_time(rfc3339: &str, tz: &str) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(rfc3339) else {
        return rfc3339.to_string();
    };
    let zone: chrono_tz::Tz = tz.parse().unwrap_or(chrono_tz::UTC);
    t.with_timezone(&zone).format("%Y-%m-%d %H:%M %Z").to_string()
}

/// `reminder_list`'s text: the short id, the message, when it is or was
/// due, and for a fired one when it fired.
pub(crate) fn render_reminder_list(
    docs: &[serde_json::Value],
    filter: ReminderFilter,
    limit: usize,
    tz: &str,
) -> String {
    if docs.is_empty() {
        return match filter {
            ReminderFilter::Pending => "No pending reminders. Set one with countdown.".to_string(),
            ReminderFilter::Fired => "No fired reminders in the last seven days.".to_string(),
            ReminderFilter::All => "No reminders.".to_string(),
        };
    }
    let more = if docs.len() >= limit {
        format!(" (the first {limit}; raise limit for more)")
    } else {
        String::new()
    };
    let mut out = format!("=== Reminders ({}: {}{}) ===\n", filter.label(), docs.len(), more);
    for doc in docs {
        let id = doc
            .get("_id")
            .or(doc.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let short: String = id.chars().take(8).collect();
        let message = doc.get("message").and_then(|v| v.as_str()).unwrap_or("Reminder");
        let due = doc.get("trigger_at").and_then(|v| v.as_str()).unwrap_or("?");
        let fired = doc.get("fired").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut line = format!("  {}  {}  due {}", short, message, reminder_local_time(due, tz));
        if fired {
            match doc.get("fired_at").and_then(|v| v.as_str()) {
                Some(at) => line.push_str(&format!("  fired {}", reminder_local_time(at, tz))),
                None => line.push_str("  fired"),
            }
        }
        line.push('\n');
        out.push_str(&line);
    }
    out
}

async fn reminder_list(db: &WardsonDbClient, filter: ReminderFilter, limit: usize, tz: &str) -> String {
    ensure_collection(db, "reminders").await;
    let docs = match reminder_list_query_body(filter, limit) {
        Some(body) => match db.query("reminders", &body).await {
            Ok(d) => d,
            Err(e) => return format!("Failed to load reminders from the database: {}", e),
        },
        None => {
            let mut all = match db.fetch_collection("reminders").await {
                Ok(d) => d,
                Err(e) => return format!("Failed to load reminders from the database: {}", e),
            };
            all.sort_by(|a, b| {
                let ta = a.get("trigger_at").and_then(|v| v.as_str()).unwrap_or("");
                let tb = b.get("trigger_at").and_then(|v| v.as_str()).unwrap_or("");
                tb.cmp(ta)
            });
            all.truncate(limit);
            all
        }
    };
    render_reminder_list(&docs, filter, limit, tz)
}

/// What a reminder's lifetime is counted from, and for how long: it is
/// removed `REMINDER_RETENTION_DAYS` after it was DUE. Counted from
/// `created_at`, as migration v4 set it up, a reminder for more than seven
/// days ahead was removed before it could fire. The policy is asserted on
/// every boot (`migrations::ensure_ttl_policies`).
pub(crate) const REMINDER_TTL_FIELD: &str = "trigger_at";

pub(crate) const REMINDER_RETENTION_DAYS: u64 = 7;

/// Most due reminders one check looks at, earliest trigger first.
const REMINDER_WINDOW: usize = 500;

/// The reminders to hand over at `now`, earliest trigger first, under an
/// explicit window: those that are due and have not fired, and those that
/// fired and are still owed to the operator ([`OWED`]), whatever the clock
/// says now: it can have been set back since. A record without
/// `fired` counts as not fired (BUG-003), and WardSONDB matches a missing
/// field with `$exists` only, hence the `$or`. An `$or` is a collection scan; this collection is
/// small and reaped after seven days (migration v4), and nothing here is a
/// hot path. `trigger_at` compares as a string on the server, exactly as
/// `due_reminders` compares it here.
pub(crate) fn due_reminders_query_body(now: &str, limit: usize) -> serde_json::Value {
    let due = serde_json::json!({"$lte": now});
    serde_json::json!({
        "filter": {
            "$or": [{"trigger_at": due, "fired": false}, {"trigger_at": due, "fired": {"$exists": false}}, {OWED: true}],
        },
        "sort": [{"trigger_at": "asc"}, {"_id": "asc"}],
        "limit": limit,
    })
}

/// The field of a reminder that fired and that no console has been shown
/// yet, or whose turn (`act`) has not begun. A notice waits in memory for a
/// console and a trigger for its turn, so a brain that starts again goes by
/// this field to hand both over again. A record without it is settled.
const OWED: &str = "owed";

/// Whether the reminder has fired. A record without the field has not
/// (BUG-003).
fn has_fired(doc: &serde_json::Value) -> bool {
    doc.get("fired").and_then(|v| v.as_bool()).unwrap_or(false)
}

fn id_of(doc: &serde_json::Value) -> Option<&str> {
    doc.get("_id").or(doc.get("id")).and_then(|v| v.as_str())
}

/// Of `docs`, the reminders to hand over at `now` — earliest trigger first,
/// at most `max`: the due ones that have not fired, and the owed ones that
/// this process has not handed over yet. Timestamps compare as the RFC 3339
/// strings they are stored as.
fn due_reminders<'a>(
    docs: &'a [serde_json::Value],
    now: &str,
    max: usize,
    handed_over: &HashSet<String>,
) -> Vec<&'a serde_json::Value> {
    let mut due: Vec<(&str, &serde_json::Value)> = docs
        .iter()
        .filter(|doc| {
            !has_fired(doc) || (doc[OWED] == true && id_of(doc).is_some_and(|id| !handed_over.contains(id)))
        })
        .filter_map(|doc| {
            let trigger = doc.get("trigger_at").and_then(|v| v.as_str())?;
            (!trigger.is_empty() && (trigger <= now || has_fired(doc))).then_some((trigger, doc))
        })
        .collect();
    due.sort_by_key(|(trigger, _)| *trigger);
    due.into_iter().take(max).map(|(_, doc)| doc).collect()
}

/// A reminder that fired: its id, by which it is settled ([`settle`]), the
/// line the console shows, the message, and whether the reminder asked for a
/// turn (`act`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FiredReminder {
    pub id: String,
    pub text: String,
    pub message: String,
    pub act: bool,
}

/// Fire the reminders that are due, at most `max` of them, and return them,
/// with those that an earlier start of the brain fired and showed nobody.
/// Called by the proactive engine, which passes the number of
/// notifications it can hand over right now. What does not fit stays in the
/// store for a later check. `handed_over` holds what this process has handed
/// over and is not settled yet: each is said once by it.
pub async fn check_reminders(db: &WardsonDbClient, max: usize, handed_over: &mut HashSet<String>) -> Vec<FiredReminder> {
    if max == 0 {
        return Vec::new();
    }
    let now = Utc::now().to_rfc3339();
    // A tick whose read failed delivers nothing and says so; the loop goes on.
    let reminders = match db.query("reminders", &due_reminders_query_body(&now, REMINDER_WINDOW)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(target: "proactive", "due reminders not read this tick: {e}");
            return Vec::new();
        }
    };
    if crate::db::client::window_saturated(reminders.len(), REMINDER_WINDOW) {
        tracing::warn!(
            target: "wardsondb::window",
            collection = "reminders",
            limit = REMINDER_WINDOW,
            "due-reminder window saturated — the latest triggers wait for earlier ones to fire"
        );
    } else {
        // Every owed one is among them: what is not has been settled, or
        // its time on record was over.
        handed_over.retain(|id| reminders.iter().any(|doc| id_of(doc) == Some(id)));
    }

    let mut fired = Vec::new();

    for doc in due_reminders(&reminders, &now, max, handed_over) {
        let message = doc
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Reminder");

        // Marked as fired, and when, BEFORE it is delivered: a mark that
        // cannot be written leaves the reminder in the store for the next
        // tick, where a delivered-then-unmarked one would fire on every
        // tick (#60). Nothing is dropped: it waits.
        let Some(id) = id_of(doc) else {
            tracing::warn!(target: "proactive", "a due reminder has no id and is not delivered");
            continue;
        };
        if has_fired(doc) {
            tracing::info!(target: "proactive", reminder = id, "fired before this start of the brain, which found it not settled: handed over again");
        } else if let Err(e) = db.update("reminders", id, &mark_fired(doc, &now)).await {
            tracing::warn!(target: "proactive", reminder = id, "not marked as fired: {e}; it waits for the next tick");
            continue;
        }

        handed_over.insert(id.to_string());
        fired.push(FiredReminder {
            id: id.to_string(),
            text: format!("Reminder: {}", message),
            message: message.to_string(),
            act: doc.get("act").and_then(|v| v.as_bool()).unwrap_or(false),
        });
    }

    fired
}

/// The reminder as it is stored once it fired: `fired` and the time it
/// fired (`fired_at`), which the events block of the next turn and
/// `reminder_list` read, and that it is owed. A record from before
/// `fired_at` existed still reads as fired, without a time.
fn mark_fired(doc: &serde_json::Value, now: &str) -> serde_json::Value {
    let mut updated = doc.clone();
    updated["fired"] = serde_json::json!(true);
    updated["fired_at"] = serde_json::json!(now);
    updated[OWED] = serde_json::json!(true);
    updated
}

/// The operator has been shown the reminder, and the turn it asked for has
/// begun or is not run: no later start of the brain hands it over again. It
/// is written beside whatever the caller does, which waits for no database;
/// one that cannot be written is said once more after the next start.
pub(crate) fn settle(db: &WardsonDbClient, id: String) {
    let db = db.clone();
    tokio::spawn(async move {
        if let Err(e) = db.patch_document("reminders", &id, &serde_json::json!({OWED: false})).await
            && !crate::db::error::is_not_found(&e)
        {
            tracing::warn!(target: "proactive", reminder = %id, "not recorded as shown: {e}; the brain says it once more after its next start");
        }
    });
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "countdown",
    description = "Set a reminder to fire after a duration. duration examples: \"5m\", \"30s\", \"1h\", \"20 minutes\". message defaults to \"Reminder\" if omitted. When it fires the operator is notified and your next turn carries it; with act=true you are also given a turn of your own when it fires, in the active session, to act on the message with your tools."
)]
pub struct CountdownArgs {
    /// Duration: "5m", "30s", "1h", "20 minutes".
    pub duration: String,
    /// Reminder message shown when the countdown fires.
    #[serde(default = "default_countdown_message")]
    pub message: String,
    /// Start a model turn in the active session when this fires, so you
    /// can act on it. Default false: the reminder is shown and listed only.
    #[serde(default)]
    pub act: Option<bool>,
}

fn default_countdown_message() -> String {
    "Reminder".into()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "reminder_list",
    description = "List the reminders set with countdown: pending ones soonest first (the default), fired ones newest first with when they fired, or all. Each line gives the reminder's short id, its message and when it is or was due. A fired reminder is kept seven days past its due time."
)]
pub struct ReminderListArgs {
    /// Which reminders: pending (default), fired, or all.
    #[serde(default)]
    pub filter: ReminderFilter,
    /// How many to show (default 20, at most 100).
    #[serde(default)]
    pub limit: Option<u32>,
}

impl ReminderListArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(reminder_list(ctx.db, self.filter, reminder_list_limit(self.limit), ctx.config_tz).await)
    }
}

impl CountdownArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(countdown(ctx.db, &self.duration, &self.message, self.act.unwrap_or(false)).await)
    }
}

#[cfg(test)]
mod native_args_tests {
    use super::*;

    #[test]
    fn countdown_requires_duration_message_defaults() {
        let a: CountdownArgs =
            serde_json::from_value(serde_json::json!({"duration": "5m"})).unwrap();
        assert_eq!(a.duration, "5m");
        assert_eq!(a.message, "Reminder");

        let b: CountdownArgs = serde_json::from_value(serde_json::json!({
            "duration": "30s", "message": "check build"
        }))
        .unwrap();
        assert_eq!(b.message, "check build");

        // Missing required field
        let err = serde_json::from_value::<CountdownArgs>(serde_json::json!({})).unwrap_err();
        assert!(err.to_string().contains("duration"));
    }
}

#[cfg(test)]
mod reminder_tests {
    #[test]
    fn act_defaults_to_false_and_round_trips_on_a_reminder() {
        let now = chrono::Utc::now();
        let plain = super::reminder_doc("m", now, now, false);
        assert_eq!(plain["act"], false);
        assert_eq!(plain["fired"], false);
        let acting = super::reminder_doc("m", now, now, true);
        assert_eq!(acting["act"], true);
        // The tool's flag defaults to absent, read as false.
        let args: super::CountdownArgs = serde_json::from_value(serde_json::json!({"duration": "5m"})).unwrap();
        assert_eq!(args.act, None);
        let args: super::CountdownArgs =
            serde_json::from_value(serde_json::json!({"duration": "5m", "message": "x", "act": true})).unwrap();
        assert_eq!(args.act, Some(true));
    }

    #[test]
    fn the_pending_filter_matches_records_without_the_fired_field() {
        let body = super::reminder_list_query_body(super::ReminderFilter::Pending, 7).unwrap();
        assert_eq!(
            body["filter"],
            serde_json::json!({"$or": [{"fired": false}, {"fired": {"$exists": false}}]})
        );
        assert_eq!(body["sort"], serde_json::json!([{"trigger_at": "asc"}, {"_id": "asc"}]));
        assert_eq!(body["limit"], serde_json::json!(7));
        let fired = super::reminder_list_query_body(super::ReminderFilter::Fired, 7).unwrap();
        assert_eq!(fired["filter"], serde_json::json!({"fired": true}));
        assert_eq!(fired["sort"], serde_json::json!([{"trigger_at": "desc"}, {"_id": "desc"}]));
        assert!(super::reminder_list_query_body(super::ReminderFilter::All, 7).is_none());
    }

    #[test]
    fn reminder_list_caps_its_limit() {
        assert_eq!(super::reminder_list_limit(None), 20);
        assert_eq!(super::reminder_list_limit(Some(0)), 1);
        assert_eq!(super::reminder_list_limit(Some(5)), 5);
        assert_eq!(super::reminder_list_limit(Some(1000)), 100);
    }

    #[test]
    fn reminder_list_renders_id_message_due_and_fired() {
        let docs = vec![
            serde_json::json!({"_id": "0199abcd-aaaa-7000-8000-000000000001", "message": "check the build",
                               "trigger_at": "2026-10-08T12:00:00+00:00", "fired": true,
                               "fired_at": "2026-10-08T12:00:07+00:00"}),
            serde_json::json!({"_id": "0199abce-bbbb-7000-8000-000000000002", "message": "stand up",
                               "trigger_at": "2026-10-08T13:00:00+00:00"}),
        ];
        let out = super::render_reminder_list(&docs, super::ReminderFilter::All, 20, "America/Los_Angeles");
        assert_eq!(
            out,
            "=== Reminders (all: 2) ===\n  0199abcd  check the build  due 2026-10-08 05:00 PDT  fired 2026-10-08 05:00 PDT\n  0199abce  stand up  due 2026-10-08 06:00 PDT\n"
        );
        let full = super::render_reminder_list(&docs, super::ReminderFilter::Pending, 2, "UTC");
        assert!(full.starts_with("=== Reminders (pending: 2 (the first 2; raise limit for more)) ===\n"), "{full}");
        assert_eq!(
            super::render_reminder_list(&[], super::ReminderFilter::Pending, 20, "UTC"),
            "No pending reminders. Set one with countdown."
        );
    }

    #[test]
    fn a_fired_reminder_is_stamped_with_when_it_fired() {
        let doc = serde_json::json!({
            "_id": "r1", "message": "check the build",
            "trigger_at": "2026-10-08T12:00:00+00:00", "created_at": "2026-10-08T11:55:00+00:00",
            "fired": false,
        });
        let fired = mark_fired(&doc, "2026-10-08T12:00:07+00:00");
        assert_eq!(fired["fired"], true);
        assert_eq!(fired["fired_at"], "2026-10-08T12:00:07+00:00");
        assert_eq!(fired["message"], "check the build");
        assert_eq!(fired["trigger_at"], "2026-10-08T12:00:00+00:00");
    }
    use super::*;
    use serde_json::json;

    const NOW: &str = "2026-09-27T12:00:00+00:00";

    fn reminder(id: &str, trigger_at: &str, fired: Option<bool>) -> serde_json::Value {
        let mut doc = json!({"_id": id, "message": id, "trigger_at": trigger_at});
        if let Some(f) = fired {
            doc["fired"] = json!(f);
        }
        doc
    }

    fn ids(due: &[&serde_json::Value]) -> Vec<String> {
        due.iter().map(|d| d["_id"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn a_reminder_outlives_its_own_wait() {
        // What the database compares is the stored string, as a string.
        let now = chrono::DateTime::parse_from_rfc3339(NOW).unwrap().with_timezone(&Utc);
        let hours = |h: i64| now + chrono::Duration::hours(h);
        let doc = reminder_doc("the quarterly review", hours(200), now, false);
        let kept_from = doc[REMINDER_TTL_FIELD].as_str().expect("the lifetime field is written");
        assert_eq!(kept_from, hours(200).to_rfc3339());
        assert_eq!(doc["fired"], json!(false));

        // The worker removes what is older than now - retention. On the day
        // the reminder is due it has been stored for 200 hours: more than
        // the retention, and it must still be there.
        let retention = chrono::Duration::days(REMINDER_RETENTION_DAYS as i64);
        assert!(hours(200) - now > retention, "the case: a wait longer than the retention");
        let cutoff_when_due = (hours(200) - retention).to_rfc3339();
        assert!(kept_from >= cutoff_when_due.as_str(), "kept until it is due");
        assert!(
            doc["created_at"].as_str().unwrap() < cutoff_when_due.as_str(),
            "counted from created_at it would be gone by then"
        );
        // And it goes once the retention has passed AFTER it was due.
        let cutoff_later = (hours(200) + chrono::Duration::hours(1)).to_rfc3339();
        assert!(kept_from < cutoff_later.as_str());
    }

    #[test]
    fn due_query_is_windowed_sorted_and_matches_records_without_the_field() {
        let body = due_reminders_query_body(NOW, 500);
        assert_eq!(body["limit"], json!(500));
        // One key per array element: a multi-key object sorts alphabetically.
        assert_eq!(body["sort"], json!([{"trigger_at": "asc"}, {"_id": "asc"}]));
        assert_eq!(
            body["filter"],
            json!({"$or": [{"trigger_at": {"$lte": NOW}, "fired": false}, {"trigger_at": {"$lte": NOW}, "fired": {"$exists": false}}, {"owed": true}]})
        );
    }

    #[test]
    fn only_due_unfired_reminders_fire() {
        let docs = vec![
            reminder("due", "2026-09-27T11:59:00+00:00", Some(false)),
            reminder("exactly-now", NOW, Some(false)),
            reminder("later", "2026-09-27T12:00:01+00:00", Some(false)),
            reminder("already-fired", "2026-09-27T11:00:00+00:00", Some(true)),
            // Written before the field existed: counts as not fired.
            reminder("legacy", "2026-09-27T10:00:00+00:00", None),
            reminder("no-trigger", "", Some(false)),
            json!({"_id": "no-trigger-field", "message": "x", "fired": false}),
        ];
        assert_eq!(ids(&due_reminders(&docs, NOW, 16, &HashSet::new())), ["legacy", "due", "exactly-now"]);
    }

    /// One that fired and was shown to nobody is handed over again, by a
    /// process that has not handed it over itself, also where the clock was
    /// set back to before its time.
    #[test]
    fn a_fired_reminder_that_is_owed_is_handed_over_once_by_each_start() {
        let fired = mark_fired(&reminder("owed", "2026-09-27T09:00:00+00:00", Some(false)), "2026-09-27T09:00:07+00:00");
        let mut shown = mark_fired(&reminder("shown", "2026-09-27T08:00:00+00:00", Some(false)), "2026-09-27T08:00:07+00:00");
        shown[OWED] = json!(false);
        let docs = vec![reminder("due", "2026-09-27T11:59:00+00:00", Some(false)), fired, shown];
        assert_eq!(ids(&due_reminders(&docs, NOW, 16, &HashSet::new())), ["owed", "due"]);
        assert_eq!(ids(&due_reminders(&docs, NOW, 16, &HashSet::from(["owed".to_string()]))), ["due"]);
        assert_eq!(ids(&due_reminders(&docs, "2026-09-27T07:00:00+00:00", 16, &HashSet::new())), ["owed"]);
    }

    #[test]
    fn the_earliest_fire_first_and_the_rest_wait() {
        // Stored newest first; three are due and there is room for two.
        let docs = vec![
            reminder("c", "2026-09-27T11:30:00+00:00", Some(false)),
            reminder("a", "2026-09-27T09:00:00+00:00", Some(false)),
            reminder("b", "2026-09-27T10:00:00+00:00", Some(false)),
        ];
        let none = HashSet::new();
        assert_eq!(ids(&due_reminders(&docs, NOW, 2, &none)), ["a", "b"]);
        assert_eq!(ids(&due_reminders(&docs, NOW, 3, &none)), ["a", "b", "c"]);
        assert!(due_reminders(&docs, NOW, 0, &none).is_empty());
    }
}

#[cfg(test)]
mod mark_first_tests {
    use super::check_reminders;
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn fired_with(mark: ResponseTemplate) -> Vec<String> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/reminders/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "meta": {},
                "data": [{"_id": "r1", "message": "stretch", "trigger_at": "2020-01-01T00:00:00+00:00", "fired": false}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT")).and(path("/reminders/docs/r1")).respond_with(mark).mount(&server).await;
        check_reminders(&WardsonDbClient::from_url(&server.uri()), 5, &mut Default::default())
            .await
            .into_iter()
            .map(|f| f.message)
            .collect()
    }

    /// A reminder is delivered only once its mark is written; a mark that
    /// fails leaves it in the store, undelivered, for the next tick (#60).
    #[tokio::test]
    async fn a_reminder_is_delivered_only_once_it_is_marked_as_fired() {
        assert_eq!(fired_with(ResponseTemplate::new(500)).await, Vec::<String>::new());
        assert_eq!(
            fired_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true}))).await,
            vec!["stretch".to_string()]
        );
    }
}

#[cfg(test)]
mod duration_tests {
    use super::*;

    /// A unit's word reads as its letter does. "minutes" ends in `s`, and
    /// with the letters tried first every plural read as nothing.
    #[test]
    fn a_duration_reads_with_a_units_word_as_with_its_letter() {
        for (text, seconds) in [
            ("5m", 300),
            ("30s", 30),
            ("1h", 3600),
            ("200h", 720_000),
            ("20 minutes", 1200),
            ("1 minute", 60),
            ("45 seconds", 45),
            ("1 second", 1),
            ("2 hours", 7200),
            ("1 hour", 3600),
            ("90", 90),
            (" 5M ", 300),
            ("20 Minutes", 1200),
        ] {
            assert_eq!(parse_duration(text), seconds, "{text:?}");
        }
        for text in ["", "minutes", "m", "five minutes", "5 m", "20 minutes and a bit", "-5m", "1.5h"] {
            assert_eq!(parse_duration(text), 0, "{text:?}");
        }
    }

    /// The duration is read whole: cut at its first space, "20 minutes" set
    /// a reminder of 20 seconds whose message began "minutes".
    #[test]
    fn a_countdowns_duration_is_read_whole_and_by_its_leading_words_where_it_carries_the_message() {
        let read = |duration: &str, message: &str| duration_and_message(duration, message);
        assert_eq!(read("20 minutes", "Check the build"), Some((1200, "Check the build".to_string())));
        assert_eq!(read("5m", "Check the build"), Some((300, "Check the build".to_string())));
        assert_eq!(read("90", "Reminder"), Some((90, "Reminder".to_string())), "a bare number alone is seconds");
        // The message in the duration's field, as a model sometimes writes it.
        assert_eq!(read("5m Check the build", "Reminder"), Some((300, "Check the build".to_string())));
        assert_eq!(read("20 minutes Check the build", ""), Some((1200, "Check the build".to_string())));
        assert_eq!(read("5m Check", "the build"), Some((300, "Check the build".to_string())));
        // No duration reads: nothing is set, where 20 seconds were.
        assert_eq!(read("20 and a bit", "x"), None);
        assert_eq!(read("soon", "x"), None);
        assert_eq!(read("", "x"), None);
    }
}
