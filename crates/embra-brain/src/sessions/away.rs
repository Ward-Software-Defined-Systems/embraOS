//! What happened in embraOS while the operator was away from a session: the
//! digest a resume briefing carries. The brain builds it from what is stored
//! — memory entries created, sessions created and deleted, cron jobs that
//! ran, reminders that fired — so the briefing needs no tool call. It rides
//! the briefing turn's user message: the history the consoles read keeps
//! `[Session resumed]`, and the model reads the turn as it was sent
//! (`brain::Message::sent`).

use chrono::{DateTime, Utc};

use crate::db::WardsonDbClient;
use crate::tools::sessions::truncate_str;

use super::{SessionMeta, SessionState};

/// Most new memory entries one digest reads. A full window makes the count a
/// lower bound.
const MEMORY_LIMIT: usize = 200;

/// Items listed per section; the rest are counted.
const SHOWN_PER_SECTION: usize = 5;

/// Byte cap on one listed memory entry or reminder.
const ITEM_PREVIEW_MAX: usize = 160;

/// The digest, before it is rendered.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct AwayDigest {
    /// New memory entries, newest first, as previews.
    pub memories: Vec<String>,
    /// Whether the memory query came back full, so there may be more.
    pub memories_at_limit: bool,
    pub sessions_created: Vec<String>,
    pub sessions_deleted: Vec<String>,
    /// Cron jobs whose last run falls in the absence, latest first, each
    /// with its latest recorded result when one was recorded.
    pub crons_ran: Vec<CronRan>,
    /// Reminders that fired: message and when they were due.
    pub reminders_fired: Vec<(String, DateTime<Utc>)>,
    /// A newer embraOS release first seen in the absence, as the brain's
    /// update check words it (`update_check::seen_since`).
    pub os_update: Option<String>,
    /// What could not be read: a briefing that left it out would say that
    /// nothing of it happened.
    pub unread: Vec<&'static str>,
}

impl AwayDigest {
    fn is_empty(&self) -> bool {
        self.memories.is_empty()
            && self.sessions_created.is_empty()
            && self.sessions_deleted.is_empty()
            && self.crons_ran.is_empty()
            && self.reminders_fired.is_empty()
            && self.os_update.is_none()
            && self.unread.is_empty()
    }
}

/// A cron job that ran in the absence.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CronRan {
    pub command: String,
    pub schedule: String,
    pub last_run: DateTime<Utc>,
    /// A preview of the latest recorded run's result (`cron_runs`).
    pub result: Option<String>,
}

pub(super) fn time_field(doc: &serde_json::Value, field: &str) -> Option<DateTime<Utc>> {
    let text = doc.get(field)?.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

pub(super) fn str_field<'a>(doc: &'a serde_json::Value, field: &str) -> &'a str {
    doc.get(field).and_then(|v| v.as_str()).unwrap_or("")
}

pub(super) fn preview(text: &str) -> String {
    let text = text.trim();
    if text.len() > ITEM_PREVIEW_MAX {
        format!("{}…", truncate_str(text, ITEM_PREVIEW_MAX))
    } else {
        text.to_string()
    }
}

/// The query for memory entries created after `since`: the server filters,
/// so the window fills only when that many entries are new. `since` is in the
/// form the entries store (`to_rfc3339`), and the server compares strings.
fn memories_since_body(since: &str) -> serde_json::Value {
    serde_json::json!({
        "filter": {"created_at": {"$gt": since}},
        "sort": [{"_created_at": "desc"}, {"_id": "desc"}],
        "limit": MEMORY_LIMIT,
        "fields": ["content", "created_at"],
    })
}

/// Memory entries created after `since`, newest first. The server already
/// filtered; this checks again on parsed times, so an entry stored in
/// another format is judged by its time and not its spelling.
fn memories_since(newest_first: &[serde_json::Value], since: DateTime<Utc>) -> Vec<String> {
    newest_first
        .iter()
        .filter(|doc| time_field(doc, "created_at").is_some_and(|t| t > since))
        .map(|doc| preview(str_field(doc, "content")))
        .collect()
}

/// Sessions created after `since` that still exist, and sessions deleted
/// after `since`, by name. The session being resumed is left out.
fn session_changes(
    metas: &[SessionMeta],
    since: DateTime<Utc>,
    current: &str,
) -> (Vec<String>, Vec<String>) {
    let mut created = Vec::new();
    let mut deleted = Vec::new();
    for meta in metas.iter().filter(|m| m.name != current) {
        if meta.state == SessionState::Deleted {
            let when = meta
                .deleted_at
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok());
            if when.is_some_and(|t| t.with_timezone(&Utc) > since) {
                deleted.push(meta.name.clone());
            }
        } else if meta.created_at > since {
            created.push(meta.name.clone());
        }
    }
    created.sort();
    deleted.sort();
    (created, deleted)
}

/// The latest recorded result per job, from runs sorted newest first.
fn latest_results(runs: &[serde_json::Value]) -> std::collections::HashMap<String, String> {
    let mut latest = std::collections::HashMap::new();
    for run in runs {
        let job = str_field(run, "job_id");
        if !job.is_empty() && !latest.contains_key(job) {
            latest.insert(job.to_string(), preview(str_field(run, "result")));
        }
    }
    latest
}

/// Cron jobs whose last run falls after `since`, latest first, with the
/// latest recorded result of each when `results` has one.
fn crons_ran_since(
    docs: &[serde_json::Value],
    since: DateTime<Utc>,
    results: &std::collections::HashMap<String, String>,
) -> Vec<CronRan> {
    let mut ran: Vec<_> = docs
        .iter()
        .filter_map(|doc| {
            let last = time_field(doc, "last_run")?;
            let command = match str_field(doc, "command") {
                "" => str_field(doc, "command_name"),
                command => command,
            };
            let id = doc.get("_id").or(doc.get("id")).and_then(|v| v.as_str()).unwrap_or("");
            (last > since).then(|| CronRan {
                command: command.to_string(),
                schedule: str_field(doc, "schedule").to_string(),
                last_run: last,
                result: results.get(id).cloned(),
            })
        })
        .collect();
    ran.sort_by_key(|r| std::cmp::Reverse(r.last_run));
    ran
}

/// Reminders that fired and were due after `since` and by `now`, earliest
/// first. A reminder records that it fired, not when; it fires at its first
/// check after it is due.
fn reminders_fired_since(
    docs: &[serde_json::Value],
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<(String, DateTime<Utc>)> {
    let mut fired: Vec<_> = docs
        .iter()
        .filter(|doc| doc.get("fired").and_then(|v| v.as_bool()).unwrap_or(false))
        .filter_map(|doc| {
            let due = time_field(doc, "trigger_at")?;
            (due > since && due <= now).then(|| (preview(str_field(doc, "message")), due))
        })
        .collect();
    fired.sort_by_key(|f| f.1);
    fired
}

/// Read what happened after `since`, with the sessions as they were read
/// (`metas`). A read that fails is named in its section's place, and the
/// briefing goes ahead.
pub(crate) async fn gather(
    db: &WardsonDbClient,
    metas: anyhow::Result<Vec<SessionMeta>>,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    current: &str,
) -> AwayDigest {
    // Four independent reads of one pooled client, at once (#39): the wait
    // is the slowest of them, not their sum.
    let since_text = since.to_rfc3339();
    let memories_body = memories_since_body(&since_text);
    let runs_body = super::events::cron_runs_since_body(&since_text);
    let (entries, crons, runs, reminders) = tokio::join!(
        db.query("memory.entries", &memories_body),
        db.fetch_collection("crons"),
        db.query(crate::tools::cron::CRON_RUNS, &runs_body),
        db.fetch_collection("reminders"),
    );
    let mut unread = Vec::new();
    let entries = read(entries, "the new memory entries (recall)", &mut unread);
    let metas = read(metas, "the sessions created and deleted (session_list)", &mut unread);
    let crons = read(crons, "the cron jobs that ran (cron_list)", &mut unread);
    let runs = read(runs, "the cron runs (cron_list with runs)", &mut unread);
    let reminders = read(reminders, "the reminders that fired (reminder_list)", &mut unread);
    let (sessions_created, sessions_deleted) = session_changes(&metas, since, current);
    let memories_at_limit = crate::db::client::window_saturated(entries.len(), MEMORY_LIMIT);
    if memories_at_limit {
        // Not silent: the digest says "at least", and the log says why.
        tracing::info!(
            target: "sessions",
            limit = MEMORY_LIMIT,
            "resume digest: new-memory window full — the count is a lower bound"
        );
    }
    AwayDigest {
        memories: memories_since(&entries, since),
        memories_at_limit,
        sessions_created,
        sessions_deleted,
        crons_ran: crons_ran_since(&crons, since, &latest_results(&runs)),
        reminders_fired: reminders_fired_since(&reminders, since, now),
        os_update: crate::update_check::seen_since(since),
        unread,
    }
}

/// What a read of a digest found. A collection nothing was written into yet
/// holds nothing; any other failure is kept in `unread` under `what`.
pub(super) fn read<T>(found: anyhow::Result<Vec<T>>, what: &'static str, unread: &mut Vec<&'static str>) -> Vec<T> {
    match found {
        Ok(docs) => docs,
        Err(e) if crate::db::error::is_not_found(&e) => Vec::new(),
        Err(e) => {
            tracing::warn!(target: "sessions", "{what} could not be read for a turn: {e}");
            unread.push(what);
            Vec::new()
        }
    }
}

/// The line of a digest that names what could not be read; empty for nothing.
pub(super) fn not_read(unread: &[&'static str]) -> String {
    if unread.is_empty() { String::new() } else { format!("Not read, since the database did not answer: {}.\n", unread.join(", ")) }
}

/// The digest as the briefing turn carries it, times in the operator's
/// timezone; `None` when nothing happened.
pub(crate) fn render(digest: &AwayDigest, since: DateTime<Utc>, tz: &str) -> Option<String> {
    if digest.is_empty() {
        return None;
    }
    let zone: chrono_tz::Tz = tz.parse().unwrap_or(chrono_tz::UTC);
    let at = |t: DateTime<Utc>| t.with_timezone(&zone).format("%Y-%m-%d %H:%M %Z").to_string();

    let mut out = format!("<while_away since=\"{}\">\n", at(since));
    let mut section = |title: String, items: Vec<String>, total: usize| {
        out.push_str(&title);
        out.push('\n');
        for item in items.iter().take(SHOWN_PER_SECTION) {
            out.push_str(&format!("- {item}\n"));
        }
        if total > SHOWN_PER_SECTION {
            out.push_str(&format!("- and {} more\n", total - SHOWN_PER_SECTION));
        }
    };
    if !digest.memories.is_empty() {
        let count = if digest.memories_at_limit {
            format!("at least {}", digest.memories.len())
        } else {
            digest.memories.len().to_string()
        };
        section(
            format!("New memory entries ({count}, newest first):"),
            digest.memories.clone(),
            digest.memories.len(),
        );
    }
    if !digest.sessions_created.is_empty() {
        section(
            "Sessions created:".to_string(),
            digest.sessions_created.clone(),
            digest.sessions_created.len(),
        );
    }
    if !digest.sessions_deleted.is_empty() {
        section(
            "Sessions deleted:".to_string(),
            digest.sessions_deleted.clone(),
            digest.sessions_deleted.len(),
        );
    }
    if !digest.crons_ran.is_empty() {
        let items = digest
            .crons_ran
            .iter()
            .map(|r| {
                let result = r.result.as_deref().map(|p| format!(": {p}")).unwrap_or_default();
                format!("{} ({}), last run {}{}", r.command, r.schedule, at(r.last_run), result)
            })
            .collect();
        section("Cron jobs that ran:".to_string(), items, digest.crons_ran.len());
    }
    if !digest.reminders_fired.is_empty() {
        let items = digest
            .reminders_fired
            .iter()
            .map(|(message, due)| format!("{message} (due {})", at(*due)))
            .collect();
        section("Reminders that fired:".to_string(), items, digest.reminders_fired.len());
    }
    if let Some(line) = &digest.os_update {
        section("A newer embraOS release:".to_string(), vec![line.clone()], 1);
    }
    out.push_str(&not_read(&digest.unread));
    out.push_str("</while_away>");
    Some(out)
}

// ── Idle / Away Sleep Consolidation for `embra-qnmd` (`QNM-BRIDGE-SPEC.md` §5) ──

/// Default minimum session idle window before background QNM sleep consolidation fires (5 min).
pub(crate) const IDLE_CONSOLIDATION_MIN_SECS: i64 = 5 * 60;
/// Maximum awake GPU utilization percentage permitted for background QNM consolidation.
pub(crate) const CONSOLIDATION_MAX_GPU_BUSY_PCT: f64 = 50.0;
/// Minimum free VRAM share required on every awake GPU that reports VRAM totals.
pub(crate) const CONSOLIDATION_MIN_FREE_VRAM_RATIO: f64 = 0.15;
/// Maximum Linux thermal-zone reading in millidegrees Celsius (`80.0 °C`).
pub(crate) const CONSOLIDATION_MAX_THERMAL_MILLIC: i64 = 80_000;
/// Standard Linux sysfs thermal class directory.
pub(crate) const SYSFS_THERMAL: &str = "/sys/class/thermal";

/// Pure hardware headroom check over `embra_boot::gpu_meter::Reading` samples and optional Linux
/// thermal-zone millidegrees:
/// - Suspended (`asleep == true`) GPUs are untouched and pass.
/// - Any awake GPU at `busy_pct >= 50%` or `< 15%` free VRAM blocks consolidation.
/// - Any thermal zone at `>= 80 °C` (`80_000` m°C) blocks consolidation.
pub(crate) fn consolidation_headroom_ok(
    gpus: &[embra_boot::gpu_meter::Reading],
    max_thermal_millic: Option<i64>,
) -> bool {
    if max_thermal_millic.is_some_and(|temp| temp >= CONSOLIDATION_MAX_THERMAL_MILLIC) {
        return false;
    }
    for gpu in gpus {
        if gpu.asleep {
            continue;
        }
        if gpu
            .busy_pct
            .is_some_and(|busy| busy >= CONSOLIDATION_MAX_GPU_BUSY_PCT)
        {
            return false;
        }
        if let (Some(used), Some(total)) = (gpu.vram_used_bytes, gpu.vram_total_bytes)
            && total > 0
        {
            let free_ratio = (total.saturating_sub(used) as f64) / (total as f64);
            if free_ratio < CONSOLIDATION_MIN_FREE_VRAM_RATIO {
                return false;
            }
        }
    }
    true
}

/// Reads the highest reported temperature (in millidegrees Celsius) across
/// `/sys/class/thermal/thermal_zone*/temp`, ignoring unreadable or negative sentinel entries.
pub(crate) fn read_max_thermal_millic(sysfs_thermal: &std::path::Path) -> Option<i64> {
    let entries = std::fs::read_dir(sysfs_thermal).ok()?;
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("thermal_zone")
        })
        .filter_map(|e| {
            std::fs::read_to_string(e.path().join("temp"))
                .ok()?
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|&t| t > 0)
        })
        .max()
}

/// Invokes `embra-qnmd`'s `TriggerConsolidation` during away/idle windows when:
/// 1. `embra-qnmd` client is configured,
/// 2. the soul is sealed and no turn or swarm epoch work is running,
/// 3. every live session has been idle for at least `min_idle_secs`, and
/// 4. sleep-safe `gpu_meter` + thermal headroom pass (`consolidation_headroom_ok`).
pub(crate) async fn maybe_consolidate_qnm_on_idle(
    db: &WardsonDbClient,
    sampler: &mut embra_boot::gpu_meter::Sampler,
    sysfs_thermal: &std::path::Path,
    now: DateTime<Utc>,
    min_idle_secs: i64,
) -> Option<embra_common::proto::qnm::v1::ConsolidationResponse> {
    let qnm_client = crate::qnm::current()?;
    if !crate::learning::is_soul_sealed(db).await.unwrap_or(false) {
        return None;
    }
    if let Some(hub) = crate::swarm::hub::hub()
        && (hub.in_turn() || matches!(hub.standing(), crate::swarm::Standing::Running(_)))
    {
        return None;
    }

    // A list that did not read is no idle machine: nothing is learned at this look.
    let store = super::SessionManager::new(db.clone()).store();
    let Ok(metas) = store.list().await else {
        return None;
    };
    let any_recently_active = metas
        .iter()
        .filter(|m| m.state != SessionState::Deleted)
        .any(|m| now.signed_duration_since(m.last_active).num_seconds() < min_idle_secs);
    if any_recently_active {
        return None;
    }

    let gpus = sampler.sample(std::time::Instant::now());
    let max_temp = read_max_thermal_millic(sysfs_thermal);
    if !consolidation_headroom_ok(&gpus, max_temp) {
        tracing::debug!(
            target: "qnm::consolidation",
            max_temp = ?max_temp,
            gpu_count = gpus.len(),
            "skipping idle QNM consolidation: thermal or GPU/VRAM headroom tight"
        );
        return None;
    }

    let resp = qnm_client.trigger_consolidation(16, 1500).await?;
    if resp.promoted_new_generation {
        tracing::info!(
            target: "qnm::consolidation",
            generation = resp.active_model_generation,
            steps_run = resp.steps_run,
            val_loss = resp.validation_jepa_loss,
            val_psi_residual = resp.validation_max_psi_residual,
            "idle QNM consolidation promoted new active generation"
        );
    } else {
        tracing::debug!(
            target: "qnm::consolidation",
            promoted = resp.promoted_new_generation,
            generation = resp.active_model_generation,
            steps_run = resp.steps_run,
            val_loss = resp.validation_jepa_loss,
            val_psi_residual = resp.validation_max_psi_residual,
            "idle QNM consolidation pass finished"
        );
    }
    Some(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn meta(name: &str, created: &str, state: &str, deleted_at: Option<&str>) -> SessionMeta {
        serde_json::from_value(json!({
            "id": name, "name": name, "state": state,
            "created_at": created, "last_active": created,
            "deleted_at": deleted_at,
        }))
        .unwrap()
    }

    const SINCE: &str = "2026-09-29T12:00:00Z";
    const NOW: &str = "2026-09-29T15:00:00Z";

    #[test]
    fn the_memory_query_asks_for_entries_after_the_cutoff_under_a_limit() {
        let body = memories_since_body("2026-09-29T12:00:00+00:00");
        assert_eq!(body["filter"], json!({"created_at": {"$gt": "2026-09-29T12:00:00+00:00"}}));
        assert_eq!(body["limit"], json!(MEMORY_LIMIT));
        assert!(body["sort"].is_array());
    }

    #[test]
    fn memories_are_judged_by_their_time_not_their_spelling() {
        let docs = [
            json!({"content": "after, stored with +00:00", "created_at": "2026-09-29T13:00:00+00:00"}),
            json!({"content": "after, stored with Z", "created_at": "2026-09-29T14:00:00Z"}),
            json!({"content": "before", "created_at": "2026-09-29T11:59:59+00:00"}),
            json!({"content": "no time"}),
        ];
        assert_eq!(
            memories_since(&docs, t(SINCE)),
            ["after, stored with +00:00", "after, stored with Z"]
        );
    }

    #[test]
    fn a_long_entry_is_cut_on_a_character_boundary() {
        let long = "é".repeat(200);
        let docs = [json!({"content": long, "created_at": NOW})];
        let shown = &memories_since(&docs, t(SINCE))[0];
        assert!(shown.ends_with('…'));
        assert!(shown.len() <= ITEM_PREVIEW_MAX + '…'.len_utf8());
    }

    #[test]
    fn sessions_created_and_deleted_in_the_absence_are_named_and_the_current_one_is_not() {
        let metas = [
            meta("new-one", "2026-09-29T13:00:00Z", "Detached", None),
            meta("old-one", "2026-09-01T00:00:00Z", "Detached", None),
            meta("gone-now", "2026-09-01T00:00:00Z", "Deleted", Some("2026-09-29T14:00:00+00:00")),
            meta("gone-before", "2026-09-01T00:00:00Z", "Deleted", Some("2026-09-28T00:00:00+00:00")),
            meta("current", "2026-09-29T13:30:00Z", "Active", None),
        ];
        let (created, deleted) = session_changes(&metas, t(SINCE), "current");
        assert_eq!(created, ["new-one"]);
        assert_eq!(deleted, ["gone-now"]);
    }

    #[test]
    fn crons_are_listed_by_their_last_run_latest_first() {
        let docs = [
            json!({"command": "system_status", "schedule": "every 1h", "last_run": "2026-09-29T13:00:00+00:00"}),
            json!({"command": "time", "schedule": "every 5m", "last_run": "2026-09-29T14:55:00+00:00"}),
            json!({"command": "old", "schedule": "daily 09:00", "last_run": "2026-09-29T09:00:00+00:00"}),
            json!({"command": "never", "schedule": "every 1h", "last_run": null}),
        ];
        let ran = crons_ran_since(&docs, t(SINCE), &std::collections::HashMap::new());
        let commands: Vec<_> = ran.iter().map(|r| r.command.as_str()).collect();
        assert_eq!(commands, ["time", "system_status"]);
        assert!(ran.iter().all(|r| r.result.is_none()));
    }

    #[test]
    fn a_cron_result_rides_the_away_digest_when_one_was_recorded() {
        let docs = [
            json!({"_id": "job-a", "command": "time", "schedule": "every 5m", "last_run": "2026-09-29T14:55:00+00:00"}),
            json!({"_id": "job-b", "command": "system_status", "schedule": "every 1h", "last_run": "2026-09-29T13:00:00+00:00"}),
        ];
        let runs = [
            json!({"job_id": "job-a", "started_at": "2026-09-29T14:55:00+00:00", "result": "14:55 UTC"}),
            json!({"job_id": "job-a", "started_at": "2026-09-29T14:50:00+00:00", "result": "14:50 UTC"}),
        ];
        let ran = crons_ran_since(&docs, t(SINCE), &latest_results(&runs));
        assert_eq!(ran[0].result.as_deref(), Some("14:55 UTC"));
        assert_eq!(ran[1].result, None);
        let digest = AwayDigest { crons_ran: ran, ..Default::default() };
        let block = render(&digest, t(SINCE), "UTC").unwrap();
        assert!(block.contains("- time (every 5m), last run 2026-09-29 14:55 UTC: 14:55 UTC\n"), "{block}");
        assert!(block.contains("- system_status (every 1h), last run 2026-09-29 13:00 UTC\n"), "{block}");
    }

    #[test]
    fn only_reminders_that_fired_and_fell_due_in_the_absence_are_listed() {
        let docs = [
            json!({"message": "fired", "trigger_at": "2026-09-29T13:00:00+00:00", "fired": true}),
            json!({"message": "due, not fired yet", "trigger_at": "2026-09-29T14:00:00+00:00", "fired": false}),
            json!({"message": "fired before", "trigger_at": "2026-09-29T10:00:00+00:00", "fired": true}),
            json!({"message": "still ahead", "trigger_at": "2026-09-29T18:00:00+00:00", "fired": false}),
        ];
        let fired = reminders_fired_since(&docs, t(SINCE), t(NOW));
        assert_eq!(fired, [("fired".to_string(), t("2026-09-29T13:00:00Z"))]);
    }

    #[test]
    fn nothing_happened_means_no_block() {
        assert_eq!(render(&AwayDigest::default(), t(SINCE), "UTC"), None);
    }

    /// A briefing that left out what it could not read would tell the
    /// operator that nothing of it happened. A collection nothing was
    /// written into yet is no failure.
    #[tokio::test]
    async fn what_a_briefing_could_not_read_is_named_in_it() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let digest = async |metas| gather(&db, metas, t(SINCE), t("2026-09-29T18:00:00Z"), "main").await;
        assert!(digest(Ok(Vec::new())).await.is_empty());
        mem.put("reminders", json!({"message": "call back", "fired": true, "trigger_at": "2026-09-29T13:00:00Z"}));
        mem.fail("crons", true);
        let block = render(&digest(Err(anyhow::anyhow!("no answer"))).await, t(SINCE), "UTC").expect("something to say");
        assert!(block.contains("- call back"), "{block}");
        assert!(block.ends_with("Not read, since the database did not answer: the sessions created and deleted (session_list), the cron jobs that ran (cron_list).\n</while_away>"), "{block}");
    }

    #[test]
    fn the_block_lists_each_section_in_the_operators_timezone_and_counts_the_rest() {
        let digest = AwayDigest {
            unread: Vec::new(),
            memories: (1..=7).map(|i| format!("entry {i}")).collect(),
            memories_at_limit: false,
            sessions_created: vec!["new-one".into()],
            sessions_deleted: vec!["gone-now".into()],
            crons_ran: vec![CronRan { command: "time".into(), schedule: "every 5m".into(), last_run: t("2026-09-29T14:55:00Z"), result: None }],
            reminders_fired: vec![("call back".into(), t("2026-09-29T13:00:00Z"))],
            os_update: Some("embraOS 0.25.0-phase2 is published; this machine runs 0.24.0-phase2. Only the operator applies it (/update apply).".into()),
        };
        let block = render(&digest, t(SINCE), "America/Los_Angeles").unwrap();
        assert!(block.starts_with("<while_away since=\"2026-09-29 05:00 PDT\">"), "{block}");
        assert!(block.contains("New memory entries (7, newest first):\n- entry 1\n"), "{block}");
        assert!(block.contains("- entry 5\n- and 2 more\n"), "{block}");
        assert!(!block.contains("entry 6"), "{block}");
        assert!(block.contains("Sessions created:\n- new-one\n"), "{block}");
        assert!(block.contains("Sessions deleted:\n- gone-now\n"), "{block}");
        assert!(block.contains("- time (every 5m), last run 2026-09-29 07:55 PDT\n"), "{block}");
        assert!(block.contains("- call back (due 2026-09-29 06:00 PDT)\n"), "{block}");
        assert!(block.contains("A newer embraOS release:\n- embraOS 0.25.0-phase2 is published; this machine runs 0.24.0-phase2. Only the operator applies it (/update apply).\n</while_away>"), "{block}");
        assert!(block.ends_with("</while_away>"), "{block}");
    }

    #[test]
    fn a_full_memory_window_is_reported_as_a_lower_bound() {
        let digest = AwayDigest {
            memories: vec!["x".into(); 3],
            memories_at_limit: true,
            ..Default::default()
        };
        let block = render(&digest, t(SINCE), "UTC").unwrap();
        assert!(block.contains("New memory entries (at least 3, newest first):"), "{block}");
    }

    #[test]
    fn consolidation_headroom_gates_on_gpu_busy_vram_and_thermal_without_waking_asleep_gpus() {
        use embra_boot::gpu_meter::Reading;

        let gpu = |asleep: bool, busy: Option<f64>, used_mib: u64, total_mib: u64| Reading {
            id: "0000:01:00.0".into(),
            driver: "amdgpu".into(),
            name: Some("Test GPU".into()),
            busy_pct: busy,
            asleep,
            vram_used_bytes: Some(used_mib << 20),
            vram_total_bytes: Some(total_mib << 20),
            gtt_used_bytes: None,
            gtt_total_bytes: None,
        };

        // Cool host + idle GPU with ample VRAM -> allowed
        assert!(consolidation_headroom_ok(
            &[gpu(false, Some(12.0), 2048, 16384)],
            Some(58_000)
        ));
        // Suspended GPU is asleep -> allowed
        assert!(consolidation_headroom_ok(
            &[gpu(true, Some(99.0), 16000, 16384)],
            Some(60_000)
        ));
        // Hot thermal zone (>= 80 °C) -> blocked
        assert!(!consolidation_headroom_ok(
            &[gpu(false, Some(5.0), 1024, 16384)],
            Some(80_000)
        ));
        // Awake GPU >= 50% busy -> blocked
        assert!(!consolidation_headroom_ok(
            &[gpu(false, Some(52.0), 1024, 16384)],
            Some(55_000)
        ));
        // Awake GPU < 15% free VRAM -> blocked
        assert!(!consolidation_headroom_ok(
            &[gpu(false, Some(10.0), 14500, 16384)],
            Some(55_000)
        ));
    }
}
