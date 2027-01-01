use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;

use crate::db::WardsonDbClient;
use super::parse_duration;
use super::sessions::truncate_str;

/// Where every run is recorded: `{job_id, command, started_at, elapsed_ms,
/// is_error, result, truncated}`, one document per fire. The report the
/// console shows is built from the same text, so what the operator read
/// and what the intelligence reads back later (`cron_list runs=N`, the
/// events block of its next turn) agree.
pub(crate) const CRON_RUNS: &str = "cron_runs";
/// Most of a run's result kept, in bytes, cut on a character boundary.
pub(crate) const CRON_RESULT_MAX: usize = 4096;
/// A run is removed this many days after it started; asserted on every
/// boot (`migrations::ensure_ttl_policies`).
pub(crate) const CRON_RUN_RETENTION_DAYS: u64 = 30;
pub(crate) const CRON_RUN_TTL_FIELD: &str = "started_at";
/// Most runs `cron_list` shows per job.
pub(crate) const CRON_LIST_RUNS_MAX: usize = 20;
/// Bytes of a run's result shown on its line, cut on a character boundary.
const RUN_PREVIEW_MAX: usize = 160;

/// Compute the next UTC fire time for `daily HH:MM` expressed in the operator's
/// timezone. Scans forward up to 7 local days to skip any DST spring-forward
/// gap (e.g. 02:30 local on US DST-transition days); returns None only if
/// nothing in the next week is representable, which would be pathological.
fn daily_next(
    now_utc: DateTime<Utc>,
    tz: Tz,
    hour: u32,
    minute: u32,
) -> Option<DateTime<Utc>> {
    if hour >= 24 || minute >= 60 {
        return None;
    }
    let target_time = chrono::NaiveTime::from_hms_opt(hour, minute, 0)?;
    let now_local = now_utc.with_timezone(&tz);
    let mut candidate = now_local.date_naive();
    for _ in 0..7 {
        if let Some(t) = tz
            .from_local_datetime(&candidate.and_time(target_time))
            .earliest()
        {
            let t_utc = t.with_timezone(&Utc);
            if t_utc > now_utc {
                return Some(t_utc);
            }
        }
        candidate += chrono::Duration::days(1);
    }
    None
}

/// Parse a schedule string into seconds between runs.
/// Formats: "every 5m", "every 1h", "every 30s", "hourly", "daily HH:MM"
/// Returns (interval_secs, next_run_rfc3339) or None if unparseable, or if
/// the next run would lie past the last time that can be stored
/// (`from_now`).
///
/// `config_tz` is consulted only for `daily HH:MM` — interval schedules are
/// timezone-agnostic. The value is resolved through `resolve_timezone` so both
/// IANA names ("America/Los_Angeles") and abbreviations ("PST") are accepted.
fn parse_schedule(schedule: &str, config_tz: &str) -> Option<(u64, String)> {
    let s = schedule.trim().to_lowercase();

    if s == "hourly" {
        let next = Utc::now() + chrono::Duration::seconds(3600);
        return Some((3600, next.to_rfc3339()));
    }

    if let Some(time_str) = s.strip_prefix("daily ") {
        let time_str = time_str.trim();
        let parts: Vec<&str> = time_str.split(':').collect();
        if parts.len() == 2
            && let (Ok(hour), Ok(minute)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>())
        {
            let resolved = super::resolve_timezone(config_tz);
            let tz: Tz = resolved.parse().unwrap_or(chrono_tz::UTC);
            let next_utc = daily_next(Utc::now(), tz, hour, minute)?;
            return Some((86400, next_utc.to_rfc3339()));
        }
        return None;
    }

    if let Some(duration_str) = s.strip_prefix("every ") {
        let secs = parse_duration(duration_str.trim());
        if secs > 0
            && let Some(next) = super::from_now(secs)
        {
            return Some((secs, next.to_rfc3339()));
        }
    }

    None
}

/// What one job dispatches, read from its stored document in either shape.
#[derive(Debug, PartialEq)]
pub(crate) struct CronPlan {
    /// The command as it was written, for the report and the list.
    pub display: String,
    pub name: String,
    pub args: serde_json::Value,
    /// Why the job runs without its arguments, when it does.
    pub note: Option<String>,
}

/// A cron command: a tool name, optionally followed by a JSON object of
/// arguments. Checked when the job is scheduled — the tool exists, the
/// arguments are an object, the required ones are there — so a job that
/// could never run is refused with the reason, not failed at every fire.
pub(crate) fn parse_cron_command(command: &str) -> Result<(String, serde_json::Value), String> {
    let command = command.trim();
    let (name, rest) = match command.split_once(char::is_whitespace) {
        Some((n, r)) => (n, r.trim()),
        None => (command, ""),
    };
    if name.is_empty() {
        return Err("the command is empty; cron runs a tool by name".to_string());
    }
    let Some(tool) = super::registry::all_descriptors().find(|d| d.name == name) else {
        return Err(format!("'{name}' is not a tool; cron runs a registered tool by name"));
    };
    let args = if rest.is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_str::<serde_json::Value>(rest) {
            Ok(v) if v.is_object() => v,
            _ => {
                return Err(format!(
                    "the arguments after the tool name must be a JSON object, \
                     e.g. system_logs {{\"service\":\"embra-brain\"}}; got: {rest}"
                ))
            }
        }
    };
    let schema = (tool.input_schema)();
    let missing: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|r| {
            r.iter()
                .filter_map(|k| k.as_str())
                .filter(|k| args.get(k).is_none())
                .collect()
        })
        .unwrap_or_default();
    if !missing.is_empty() {
        return Err(format!(
            "tool '{name}' needs {}; give it as a JSON object after the name",
            missing.join(", ")
        ));
    }
    Ok((name.to_string(), args))
}

/// The plan for a stored job. A job scheduled since the arguments became a
/// JSON object carries `command_name` and `command_args`. One scheduled
/// before carries `command` alone, or `command_args` with the raw text
/// under `_legacy_raw` (migration v7 kept it). Raw text that is a JSON
/// object is used; any other raw text is not passed, and the note says so.
pub(crate) fn cron_dispatch_plan(doc: &serde_json::Value) -> Option<CronPlan> {
    let command = doc.get("command").and_then(|v| v.as_str()).unwrap_or("").trim();
    let (name, raw): (String, Option<String>) =
        match doc.get("command_name").and_then(|v| v.as_str()) {
            Some(n) if !n.is_empty() => {
                let raw = doc
                    .get("command_args")
                    .and_then(|a| a.get("_legacy_raw"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (n.to_string(), raw)
            }
            _ => match command.split_once(char::is_whitespace) {
                Some((n, r)) => (n.to_string(), Some(r.trim().to_string()).filter(|r| !r.is_empty())),
                None => (command.to_string(), None),
            },
        };
    if name.is_empty() {
        return None;
    }
    let structured = doc
        .get("command_args")
        .filter(|a| a.is_object() && a.get("_legacy_raw").is_none())
        .cloned();
    let (args, note) = match (structured, raw) {
        (Some(args), _) => (args, None),
        (None, Some(raw)) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(v) if v.is_object() => (v, None),
            _ => (
                serde_json::json!({}),
                Some(format!(
                    "its arguments \"{raw}\" are not a JSON object and were not passed; \
                     re-create the job with cron_add as `{name} {{\"key\": value}}`"
                )),
            ),
        },
        (None, None) => (serde_json::json!({}), None),
    };
    let display = if command.is_empty() { format!("{name} {args}") } else { command.to_string() };
    Some(CronPlan { display, name, args, note })
}

/// When a job that has run runs next: what its schedule says from now on,
/// in the time zone that is set now. A daily job counted a day from the end
/// of its last run, and one run that came late, or summer time, moved its
/// hour for good. A job whose schedule does not read keeps its interval, and
/// one whose interval leads past every time that can be stored is never due.
fn next_run_of(job: &serde_json::Value, config_tz: &str) -> String {
    let schedule = job.get("schedule").and_then(|v| v.as_str()).unwrap_or("");
    let interval_secs = job.get("interval_secs").and_then(|v| v.as_u64()).unwrap_or(300);
    match parse_schedule(schedule, config_tz) {
        Some((_, next)) => next,
        None => super::from_now(interval_secs).map_or_else(|| "9999-12-31T23:59:59+00:00".to_string(), |next| next.to_rfc3339()),
    }
}

/// The time a job is to run next where the one on its record is later than
/// its schedule gives from now on. A clock that was ahead counted it (an
/// hour that the machine's own clock gave at its start, set right by a time
/// server since), and the job would have been silent until the real time
/// came to it. A minute is no such thing: the clock is set by less than that
/// all the time. Nor is a daily job's time where it ran within the hour: a
/// clock that is set back by seconds behind nine o'clock has nine o'clock
/// before it again. An interval has no hour that comes again.
///
/// Asked where a time server set the clock alone ([`clock_is_set`]). Where
/// none did, it can be this clock that is behind, and the job would run a
/// second time once it is set.
fn due_sooner(job: &serde_json::Value, config_tz: &str) -> Option<String> {
    let time = |text: &str| DateTime::parse_from_rfc3339(text).ok();
    let gives = next_run_of(job, config_tz);
    let on_record = time(job.get("next_run")?.as_str()?)?;
    let has_an_hour = job.get("schedule").and_then(|v| v.as_str()).is_some_and(|schedule| schedule.trim().to_lowercase().starts_with("daily "));
    let ran_just_now = job.get("last_run").and_then(|v| v.as_str()).and_then(time).is_some_and(|ran| (Utc::now() - ran.with_timezone(&Utc)).abs() < chrono::Duration::hours(1));
    (!(has_an_hour && ran_just_now) && on_record > time(&gives)? + chrono::Duration::minutes(1)).then_some(gives)
}

/// Whether a time server set the clock since the boot, by embrad's record.
fn clock_is_set() -> bool {
    embra_boot::ClockStatus::read().is_some_and(|clock| clock.synchronized())
}

/// One run as it is recorded. `is_error` is a dispatch error (an unknown
/// tool, bad arguments, a timeout); a tool that reports a problem in its
/// own text is a run that worked, by house style, and reads as one here.
pub(crate) fn cron_run_doc(
    job_id: &str,
    display: &str,
    started_at: DateTime<Utc>,
    elapsed_ms: u64,
    is_error: bool,
    result: &str,
) -> serde_json::Value {
    let kept = truncate_str(result, CRON_RESULT_MAX);
    serde_json::json!({
        "job_id": job_id,
        "command": display,
        "started_at": started_at.to_rfc3339(),
        "elapsed_ms": elapsed_ms,
        "is_error": is_error,
        "result": kept,
        "truncated": kept.len() < result.len(),
    })
}

/// A job as it is stored. `act` asks for a model turn with the result at
/// each fire (`proactive::ActTrigger`); a record without the field does
/// not.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cron_job_doc(
    schedule: &str,
    interval_secs: u64,
    command: &str,
    command_name: &str,
    command_args: serde_json::Value,
    next_run: &str,
    act: bool,
) -> serde_json::Value {
    serde_json::json!({
        "schedule": schedule,
        "interval_secs": interval_secs,
        "command": command,
        "command_name": command_name,
        "command_args": command_args,
        "enabled": true,
        "last_run": null,
        "next_run": next_run,
        "created_at": Utc::now().to_rfc3339(),
        "act": act,
    })
}

/// Add a cron job.
/// Param format: `<schedule> | <command>`
pub async fn cron_add(db: &WardsonDbClient, param: &str, config_tz: &str, act: bool) -> String {
    if param.is_empty() {
        return "Usage: cron_add <schedule> | <command>\n\
                Schedules: every 5m, every 1h, every 30s, hourly, daily 09:00\n\
                'daily HH:MM' is resolved in the configured timezone; avoid 02:00–03:00 on DST days.\n\
                Example: cron_add every 5m | system_status"
            .into();
    }

    let parts: Vec<&str> = param.splitn(2, " | ").collect();
    if parts.len() < 2 {
        return "Usage: cron_add <schedule> | <command>".into();
    }

    let schedule_str = parts[0].trim();
    let command = parts[1].trim();

    let (interval_secs, next_run) = match parse_schedule(schedule_str, config_tz) {
        Some(v) => v,
        None => return format!("Could not parse schedule: '{}'. Use formats like: every 5m, every 1h, hourly, daily 09:00", schedule_str),
    };

    let (command_name, command_args) = match parse_cron_command(command) {
        Ok(parsed) => parsed,
        Err(why) => return format!("Cron job not created: {why}"),
    };


    let doc = cron_job_doc(schedule_str, interval_secs, command, &command_name, command_args, &next_run, act);

    match db.write("crons", &doc).await {
        Ok(id) => format!(
            "Cron job created (ID: {})\n  Schedule: {}\n  Command: {}\n  Next run: {}{}",
            id,
            schedule_str,
            command,
            next_run,
            if act { "\n  Each run hands you its result in a turn of your own." } else { "" }
        ),
        Err(e) => format!("Failed to create cron job: {}", e),
    }
}

/// The query for a job's last `limit` recorded runs, newest first
/// (`idx_cron_runs_started_at` serves the sort).
pub(crate) fn runs_query_body(job_id: &str, limit: usize) -> serde_json::Value {
    serde_json::json!({
        "filter": {"job_id": job_id},
        "sort": [{"started_at": "desc"}, {"_id": "desc"}],
        "limit": limit,
    })
}

/// A stored time in the operator's zone, or the text as stored when it
/// does not parse.
fn local_time(rfc3339: &str, tz: &str) -> String {
    let Ok(t) = DateTime::parse_from_rfc3339(rfc3339) else {
        return rfc3339.to_string();
    };
    let zone: Tz = tz.parse().unwrap_or(chrono_tz::UTC);
    t.with_timezone(&zone).format("%Y-%m-%d %H:%M:%S %Z").to_string()
}

/// A run's result on one line.
fn run_preview(result: &str) -> String {
    let one_line: String = result.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.len() > RUN_PREVIEW_MAX {
        format!("{}…", truncate_str(&one_line, RUN_PREVIEW_MAX))
    } else {
        one_line
    }
}

/// `cron_list`'s text: the jobs as before, and under each job its recorded
/// runs when `runs_by_job` has them (newest first, as queried).
pub(crate) fn render_cron_list(
    crons: &[serde_json::Value],
    runs_by_job: &std::collections::HashMap<String, Result<Vec<serde_json::Value>, String>>,
    tz: &str,
) -> String {
    let mut output = format!("=== embraCRON Jobs ({}) ===\n", crons.len());
    for doc in crons {
        let id = doc_id(doc).unwrap_or("?");
        let schedule = doc.get("schedule").and_then(|v| v.as_str()).unwrap_or("?");
        let command = doc.get("command").and_then(|v| v.as_str()).unwrap_or("?");
        let enabled = doc.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let next_run = doc.get("next_run").and_then(|v| v.as_str()).unwrap_or("?");
        let last_run = doc
            .get("last_run")
            .and_then(|v| v.as_str())
            .unwrap_or("never");
        let status = if enabled { "ON" } else { "OFF" };
        let act = if doc.get("act").and_then(|v| v.as_bool()).unwrap_or(false) { " (act: each run starts a turn with its result)" } else { "" };

        output.push_str(&format!(
            "  [{}] [{}] {} → {}{}\n    Next: {} | Last: {}\n",
            id, status, schedule, command, act, next_run, last_run
        ));
        if let Some(Err(why)) = runs_by_job.get(id) {
            output.push_str(&format!("    runs: could not be read ({why})\n"));
        }
        if let Some(Ok(runs)) = runs_by_job.get(id) {
            if runs.is_empty() {
                output.push_str("    runs: none recorded\n");
            }
            for run in runs {
                let started = run.get("started_at").and_then(|v| v.as_str()).unwrap_or("?");
                let elapsed = run.get("elapsed_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                let is_error = run.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                let result = run.get("result").and_then(|v| v.as_str()).unwrap_or("");
                let marker = if is_error { "ERR" } else { "ok" };
                output.push_str(&format!(
                    "    run {} {} {}ms: {}\n",
                    local_time(started, tz),
                    marker,
                    elapsed,
                    run_preview(result)
                ));
            }
        }
    }
    output
}

/// List all cron jobs; with `runs` above zero, each job's last `runs`
/// recorded runs under it.
pub async fn cron_list(db: &WardsonDbClient, runs: usize, config_tz: &str) -> String {

    let crons = match db.fetch_collection("crons").await {
        Ok(c) => c,
        Err(e) => return format!("Failed to read cron jobs from the database: {}", e),
    };

    if crons.is_empty() {
        return "No cron jobs configured. Add one with cron_add (schedule, command)."
            .into();
    }

    let mut runs_by_job = std::collections::HashMap::new();
    if runs > 0 {
        for doc in &crons {
            if let Some(id) = doc_id(doc) {
                let found = match db.query(CRON_RUNS, &runs_query_body(id, runs)).await {
                    Err(e) if crate::db::error::is_not_found(&e) => Ok(Vec::new()),
                    found => found.map_err(|e| e.to_string()),
                };
                runs_by_job.insert(id.to_string(), found);
            }
        }
    }
    render_cron_list(&crons, &runs_by_job, config_tz)
}

/// The id of a stored job, as WardSONDB returns it.
fn doc_id(doc: &serde_json::Value) -> Option<&str> {
    doc.get("_id").or(doc.get("id")).and_then(|v| v.as_str())
}

/// Shortest prefix of an id that `cron_remove` resolves, in characters.
///
/// A job's id is the UUIDv7 WardSONDB minted for its document,
/// `tttttttt-tttt-7rrr-vrrr-rrrrrrrrrrrr`, whose first twelve hex digits
/// are a 48-bit millisecond timestamp. Eight characters are the top 32
/// bits of that timestamp, one value per 65.5 s: jobs created more than a
/// minute apart always differ within them, and jobs created in the same
/// minute collide and are named as ambiguous. Shorter prefixes collapse by
/// construction (seven characters cover 17.5 minutes, six almost five
/// hours). Eight is also the first block of the id as `cron_list` prints
/// it. Guards in `id_prefix_tests`.
pub(crate) const MIN_ID_PREFIX: usize = 8;

/// What an id, or a prefix of one, resolves to among the stored jobs.
#[derive(Debug, PartialEq)]
pub(crate) enum IdMatch {
    /// Exactly one job: its full id.
    One(String),
    /// A prefix of several jobs: their full ids, sorted.
    Several(Vec<String>),
    /// No job has this id or prefix.
    None,
    /// Fewer than `MIN_ID_PREFIX` characters, and not an exact id.
    TooShort,
}

/// Resolve `wanted` against the ids of the stored jobs: an exact id at any
/// length (a UUID compares without case), otherwise a prefix of at least
/// `MIN_ID_PREFIX` characters.
pub(crate) fn resolve_id_prefix(ids: &[String], wanted: &str) -> IdMatch {
    let wanted = wanted.trim();
    if let Some(exact) = ids.iter().find(|id| id.eq_ignore_ascii_case(wanted)) {
        return IdMatch::One(exact.clone());
    }
    if wanted.chars().count() < MIN_ID_PREFIX {
        return IdMatch::TooShort;
    }
    let prefix = wanted.to_ascii_lowercase();
    let mut hits: Vec<String> = ids
        .iter()
        .filter(|id| id.to_ascii_lowercase().starts_with(&prefix))
        .cloned()
        .collect();
    match hits.len() {
        0 => IdMatch::None,
        1 => IdMatch::One(hits.remove(0)),
        _ => {
            hits.sort();
            IdMatch::Several(hits)
        }
    }
}

/// Remove a cron job by its id, or by a unique prefix of it
/// (`resolve_id_prefix`). The full-id case takes the same read of the
/// collection, so one path answers every miss with the same text.
pub async fn cron_remove(db: &WardsonDbClient, param: &str) -> String {
    if param.is_empty() {
        return "Usage: cron_remove <id>".into();
    }

    let wanted = param.trim();
    let crons = match db.fetch_collection("crons").await {
        Ok(docs) => docs,
        Err(e) => return format!("Failed to read cron jobs: {}", e),
    };
    let ids: Vec<String> = crons.iter().filter_map(doc_id).map(str::to_string).collect();
    match resolve_id_prefix(&ids, wanted) {
        IdMatch::One(id) => match db.delete("crons", &id).await {
            Ok(()) => format!("Cron job {} removed.", id),
            Err(e) => format!("Failed to remove cron job: {}", e),
        },
        IdMatch::Several(ids) => format!(
            "{} is a prefix of {} cron jobs: {}; nothing removed. Give more of the id; cron_list shows ids.",
            wanted,
            ids.len(),
            ids.join(", ")
        ),
        IdMatch::None => format!("no cron job has id or prefix {}; cron_list shows ids", wanted),
        IdMatch::TooShort => format!(
            "{} is too short; give at least {} characters of the id, or the full id; cron_list shows ids",
            wanted, MIN_ID_PREFIX
        ),
    }
}

/// A job that ran: the report the console shows, the command as shown,
/// the result cut at `CRON_RESULT_MAX`, and whether the job asked for a
/// turn (`act`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronFired {
    pub text: String,
    pub display: String,
    pub result: String,
    pub act: bool,
}

impl CronFired {
    /// `note` is the job's own note, already parenthesized, or empty.
    pub(crate) fn new(display: &str, result: &str, act: bool, note: &str) -> Self {
        CronFired {
            text: format!("embraCRON [{}]: {}{}", display, result, note),
            display: display.to_string(),
            result: truncate_str(result, CRON_RESULT_MAX).to_string(),
            act,
        }
    }
}

/// What this process has of a job and could not put on record, by the job's
/// id: the `last_run` and the `next_run` of a run it made, or the `next_run`
/// that was brought back alone.
pub(crate) type OffRecord = std::collections::HashMap<String, serde_json::Value>;

/// Check for due cron jobs and execute them. Called by the proactive engine.
/// Returns what fired: the report of each run, and its trigger when the
/// job asked for one. `off_record` is this process's own: a job whose next
/// run the database did not take, as it takes nothing while DATA is full,
/// was due again at every look, and ran every 15 seconds.
pub(crate) async fn check_crons(db: &WardsonDbClient, config_tz: &str, off_record: &mut OffRecord) -> Vec<CronFired> {
    check_crons_by(db, config_tz, off_record, clock_is_set()).await
}

async fn check_crons_by(db: &WardsonDbClient, config_tz: &str, off_record: &mut OffRecord, clock_is_set: bool) -> Vec<CronFired> {
    // A tick whose read failed runs nothing and says so; the loop goes on.
    let crons = match db.fetch_collection("crons").await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(target: "proactive", "cron jobs not read this tick: {e}");
            return Vec::new();
        }
    };

    let now = Utc::now().to_rfc3339();
    let mut results = Vec::new();
    off_record.retain(|id, _| crons.iter().any(|doc| doc_id(doc) == Some(id)));

    for doc in &crons {
        let enabled = doc.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        if !enabled {
            continue;
        }

        // What this process has of it goes before the record, which the
        // database did not take yet.
        let known = doc_id(doc).and_then(|id| off_record.get(id)).cloned();
        let next_run = known.as_ref().and_then(|known| known["next_run"].as_str()).or_else(|| doc.get("next_run").and_then(|v| v.as_str())).unwrap_or("");
        if clock_is_set
            && known.is_none()
            && next_run > now.as_str()
            && let Some(id) = doc_id(doc)
            && due_sooner(doc, config_tz).is_some()
            // In the time zone that is stored now: this process can have
            // been started in another.
            && let Ok(Some(cfg)) = crate::config::config_if_set_up(db).await
            && let Some(sooner) = due_sooner(doc, &cfg.timezone)
        {
            tracing::warn!(target: "cron", job = id, "its next run, {next_run}, is later than its schedule gives: the clock was ahead when it was counted. It runs at {sooner}");
            let brought_back = serde_json::json!({"next_run": sooner});
            if let Err(e) = db.patch_document("crons", id, &brought_back).await {
                tracing::warn!(target: "cron", job = id, "the sooner time is not on its record: {e}; the job goes by it all the same");
                off_record.insert(id.to_string(), brought_back);
            }
            continue;
        }
        if next_run.is_empty() {
            continue;
        }
        if next_run > now.as_str() {
            // It ran, or its time was brought back, and its document does
            // not say so yet.
            if let (Some(id), Some(known)) = (doc_id(doc), &known)
                && db.patch_document("crons", id, known).await.is_ok()
            {
                off_record.remove(id);
            }
            continue;
        }

        let Some(plan) = cron_dispatch_plan(doc) else { continue };

        // Execute the command via tool dispatch, on the configuration as it
        // is stored; before the setup, on a minimal one. One that could not
        // be read is neither: a run on the fallback went past the provider,
        // the gateway and the stored secrets, and was the job's run. The job
        // stays due, and the next look tries it.
        let cfg = match crate::config::config_if_set_up(db).await {
            Ok(Some(cfg)) => cfg,
            Ok(None) => crate::config::SystemConfig::boot_fallback(String::new(), config_tz.to_string()),
            Err(e) => {
                tracing::warn!(target: "cron", command = %plan.display, "the configuration could not be read: the job waits, and the next look tries it: {e}");
                continue;
            }
        };
        // Direct registry dispatch — no model round-trip. The arguments are
        // the job's own (`cron_dispatch_plan`); a job whose arguments could
        // not be read runs without them and says so, here and in its report.
        if let Some(note) = &plan.note {
            tracing::warn!(target: "cron", command = %plan.display, "{}", note);
        }

        // Crons fire outside a user turn, so there's no in-turn trace to
        // record into. A fresh empty handle + turn_index 0 keeps the
        // DispatchContext signature satisfied without polluting user
        // turn traces.
        let cron_trace = embra_tools_core::new_turn_trace_handle();
        let hub = crate::swarm::hub::hub();
        let ctx = super::registry::DispatchContext {
            db,
            config: &cfg,
            session_name: "cron",
            config_tz: &cfg.timezone,
            trace: &cron_trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: hub.as_deref(),
        };
        let seq = crate::tool_calls::next_seq();
        let started = std::time::Instant::now();
        let started_at = Utc::now();
        let (dispatched, input_json) =
            super::registry::dispatch_recorded(&plan.name, plan.args.clone(), ctx).await;
        let (result_text, is_error) = match dispatched {
            // Cron consumes the text only — a cron-fired media tool's images
            // have no operator stream to land on.
            Ok(out) => (out.text, false),
            Err(e) => (format!("cron dispatch failed: {e}"), true),
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        // The run is recorded whatever happens to its report: the channel
        // may drop the report, the record stays.
        if let Some(id) = doc_id(doc) {
            // The runs collection, for a brain upgraded in place: the boot
            // creates it with its index, this covers the first fire before
            // the next boot.
            super::ensure_collection(db, CRON_RUNS).await;
            let run = cron_run_doc(id, &plan.display, started_at, elapsed_ms, is_error, &result_text);
            if let Err(e) = db.write(CRON_RUNS, &run).await {
                tracing::warn!(target: "cron", command = %plan.display, "cron run not recorded: {e}");
            }
        }
        // The live record for the web console's Tools tab: a cron-fired
        // call is in the list with its job, and never in a transcript.
        if crate::tool_calls::has_watchers() {
            crate::tool_calls::emit(crate::tool_calls::record(crate::tool_calls::Call {
                seq,
                tool_use_id: "",
                name: &plan.name,
                session: "cron",
                job_id: doc_id(doc).unwrap_or(""),
                started_at,
                elapsed_ms,
                is_error,
                input_json: &input_json,
                result: &result_text,
            }));
        }
        let note = plan.note.as_ref().map(|n| format!(" ({n})")).unwrap_or_default();
        let act = doc.get("act").and_then(|v| v.as_bool()).unwrap_or(false);
        results.push(CronFired::new(&plan.display, &result_text, act, &note));

        if let Some(id) = doc_id(doc) {
            let ran = serde_json::json!({
                "last_run": Utc::now().to_rfc3339(),
                "next_run": next_run_of(doc, &cfg.timezone),
            });
            match db.patch_document("crons", id, &ran).await {
                Ok(()) => {
                    off_record.remove(id);
                }
                Err(e) if crate::db::error::is_not_found(&e) => {} // removed while it ran
                // Said once, and tried again at each look (#60).
                Err(e) => {
                    tracing::warn!(target: "proactive", job = id, "the run is not on the job's record: {e}; it runs again at {}", ran["next_run"]);
                    off_record.insert(id.to_string(), ran);
                }
            }
        }
    }

    results
}

#[cfg(test)]
mod run_record_tests {
    use super::*;

    fn configured(mem: &crate::db::mem::MemDb) {
        let mut config = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
        config["_id"] = serde_json::json!("config");
        mem.put("config.system", config);
    }

    /// A clock that was ahead counted a job's next run. Set right, the job
    /// was silent for as long as the clock had been ahead. One whose time is
    /// what its schedule gives keeps it, a daily one of tomorrow too.
    #[tokio::test]
    async fn a_next_run_that_a_clock_ahead_counted_is_brought_back() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        configured(&mem);
        let at = |from_now: chrono::Duration| (Utc::now() + from_now).to_rfc3339();
        let job = |id: &str, schedule: &str, next_run: String| serde_json::json!({"_id": id, "schedule": schedule, "command": "time", "tool": "time", "enabled": true, "interval_secs": 300, "next_run": next_run});
        let daily = parse_schedule("daily 09:00", "UTC").unwrap().1;
        mem.put("crons", job("ahead", "every 5m", at(chrono::Duration::days(40))));
        mem.put("crons", job("right", "every 5m", at(chrono::Duration::seconds(290))));
        mem.put("crons", job("daily", "daily 09:00", daily.clone()));
        mem.put("crons", job("daily-ahead", "daily 09:00", at(chrono::Duration::days(3))));
        // It ran a moment ago, by a clock that was set back since: what its schedule gives is the same time again.
        let mut just_ran = job("just-ran", "daily 09:00", at(chrono::Duration::days(3)));
        just_ran["last_run"] = serde_json::json!(at(chrono::Duration::seconds(20)));
        mem.put("crons", just_ran);
        // So did this one, by a clock that was most of an hour ahead: its next run is five minutes from now, not an hour and more.
        let mut interval = job("interval", "every 5m", at(chrono::Duration::minutes(64)));
        interval["last_run"] = serde_json::json!(at(chrono::Duration::minutes(59)));
        mem.put("crons", interval);
        let before = mem.docs("crons");

        // Without a time server's word it can be this clock that is wrong.
        assert!(check_crons_by(&db, "UTC", &mut OffRecord::new(), false).await.is_empty());
        assert_eq!(mem.docs("crons"), before);

        // While the configuration cannot be read nothing is counted: the
        // time zone that is stored may be another.
        mem.fail("config.system", true);
        assert!(check_crons_by(&db, "UTC", &mut OffRecord::new(), true).await.is_empty());
        assert_eq!(mem.docs("crons"), before);
        mem.fail("config.system", false);

        assert!(check_crons_by(&db, "UTC", &mut OffRecord::new(), true).await.is_empty(), "none is due");
        let after = mem.docs("crons");
        for job in [&after[0], &after[5]] {
            assert!(job["next_run"].as_str().unwrap() < at(chrono::Duration::seconds(301)).as_str(), "{job}");
        }
        assert_eq!((&after[1], &after[2], &after[4]), (&before[1], &before[2], &before[4]));
        assert_eq!(after[3]["next_run"], daily);
    }

    /// A time that was brought back and that the database did not take, as
    /// it takes no change while DATA is full, is gone by all the same. It
    /// was counted anew at each look, and the job was never due.
    #[tokio::test]
    async fn a_time_that_was_brought_back_holds_while_it_is_not_on_record() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        configured(&mem);
        let ahead = (Utc::now() + chrono::Duration::days(40)).to_rfc3339();
        mem.put("crons", serde_json::json!({"_id": "ahead", "schedule": "every 5m", "command": "time", "tool": "time", "enabled": true, "interval_secs": 300, "next_run": ahead}));
        mem.fail_writes("crons", true);
        let mut off_record = OffRecord::new();
        assert!(check_crons_by(&db, "UTC", &mut off_record, true).await.is_empty());
        let sooner = off_record["ahead"]["next_run"].as_str().unwrap().to_string();
        assert!(sooner < ahead && mem.docs("crons")[0]["next_run"] == ahead.as_str());
        assert!(check_crons_by(&db, "UTC", &mut off_record, true).await.is_empty());
        assert_eq!(off_record["ahead"]["next_run"], sooner, "it is not counted anew");
        // It comes.
        off_record.get_mut("ahead").unwrap()["next_run"] = serde_json::json!("2026-10-08T12:05:00+00:00");
        assert_eq!(check_crons_by(&db, "UTC", &mut off_record, true).await.len(), 1, "the job runs");
        mem.fail_writes("crons", false);
        assert!(check_crons_by(&db, "UTC", &mut off_record, true).await.is_empty());
        assert!(off_record.is_empty() && mem.docs("crons")[0]["last_run"].is_string(), "and is on record once it is taken");
    }

    /// A time past the year 9999 stands before every other as a text, and was
    /// due at once; one past what a date holds ended the tool, and for a job
    /// that stood in the store the loop, at every look.
    #[tokio::test]
    async fn a_time_past_every_date_is_refused_and_never_due() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        configured(&mem);
        for far in ["every 999999999h", "every 99999999999999h", "every 18446744073709551615s"] {
            assert!(cron_add(&db, &format!("{far} | time"), "UTC", false).await.starts_with("Could not parse schedule"), "{far}");
        }
        assert!(mem.docs("crons").is_empty());
        for interval in [3_600 * 999_999_999u64, u64::MAX] {
            let job = serde_json::json!({"_id": "far", "schedule": "every 999999999h", "command": "time", "tool": "time", "enabled": true, "interval_secs": interval, "next_run": "+12000-01-01T00:00:00+00:00"});
            mem.put("crons", job);
            assert_eq!(check_crons(&db, "UTC", &mut OffRecord::new()).await.len(), 1, "as it was stored it is due");
            assert_eq!(mem.docs("crons")[0]["next_run"], "9999-12-31T23:59:59+00:00", "{interval}");
            assert!(check_crons(&db, "UTC", &mut OffRecord::new()).await.is_empty());
        }
    }

    /// A job that is due while the configuration cannot be read waits: it
    /// ran on a stand-in with another provider and no stored secret, and was
    /// on record as run. The next look runs it, on the configuration.
    #[tokio::test]
    async fn a_due_job_waits_for_a_configuration_that_reads() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let mut config = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
        config["_id"] = serde_json::json!("config");
        mem.put("config.system", config);
        let job = serde_json::json!({"_id": "j1", "schedule": "every 5m", "command": "time", "tool": "time", "enabled": true, "interval_secs": 300, "next_run": "2026-10-08T12:00:00+00:00"});
        mem.put("crons", job.clone());

        mem.fail("config.system", true);
        assert!(check_crons(&db, "UTC", &mut OffRecord::new()).await.is_empty());
        assert_eq!(mem.docs("crons"), [job]);
        assert!(mem.docs(CRON_RUNS).is_empty());

        mem.fail("config.system", false);
        assert_eq!(check_crons(&db, "UTC", &mut OffRecord::new()).await.len(), 1);
        assert_eq!(mem.docs(CRON_RUNS).len(), 1);
        assert!(mem.docs("crons")[0]["next_run"].as_str().unwrap() > "2026-12-30", "{:?}", mem.docs("crons"));
    }

    /// A job whose run cannot be put on its record runs once all the same,
    /// and again when its next time has come. It ran at every look. The
    /// record is made up for once the database takes it.
    #[tokio::test]
    async fn a_run_that_is_not_on_record_is_not_made_again_before_its_next_time() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let mut config = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
        config["_id"] = serde_json::json!("config");
        mem.put("config.system", config);
        mem.put("crons", serde_json::json!({"_id": "j1", "schedule": "every 5m", "command": "time", "enabled": true, "interval_secs": 300, "next_run": "2026-10-08T12:00:00+00:00"}));
        let mut off_record = OffRecord::new();
        let next = || mem.docs("crons")[0]["next_run"].clone();

        mem.fail_writes("crons", true);
        assert_eq!(check_crons(&db, "UTC", &mut off_record).await.len(), 1);
        for _ in 0..2 {
            assert!(check_crons(&db, "UTC", &mut off_record).await.is_empty());
        }
        assert_eq!(next(), "2026-10-08T12:00:00+00:00");
        // Its next time comes, and nothing is on record still.
        off_record.get_mut("j1").unwrap()["next_run"] = serde_json::json!("2026-10-08T12:05:00+00:00");
        assert_eq!(check_crons(&db, "UTC", &mut off_record).await.len(), 1);
        assert_eq!(mem.docs(CRON_RUNS).len(), 2);

        mem.fail_writes("crons", false);
        let ran = off_record["j1"].clone();
        assert!(check_crons(&db, "UTC", &mut off_record).await.is_empty());
        assert!(off_record.is_empty());
        assert_eq!((next(), mem.docs("crons")[0]["last_run"].clone()), (ran["next_run"].clone(), ran["last_run"].clone()));
        assert_eq!(mem.docs("crons")[0]["schedule"], "every 5m");
        // A job that is gone leaves nothing behind.
        off_record.insert("gone".into(), ran);
        check_crons(&db, "UTC", &mut off_record).await;
        assert!(off_record.is_empty());
    }

    /// A daily job that ran late keeps its hour: the next run is the hour
    /// its schedule names, in the operator's zone, and not a day after the
    /// late one. An interval counts from the run, and a schedule nobody can
    /// read keeps the interval it was stored with.
    #[tokio::test]
    async fn a_daily_job_keeps_its_hour_whenever_it_ran_last() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let mut config = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
        config["_id"] = serde_json::json!("config");
        config["timezone"] = serde_json::json!("America/Los_Angeles");
        mem.put("config.system", config);
        // An hour that is hours away from now, whenever this runs, and none
        // that the change to or from summer time touches.
        let zone = chrono_tz::America::Los_Angeles;
        let in_hours = |ahead| (Utc::now() + chrono::Duration::hours(ahead)).with_timezone(&zone).format("%H").to_string();
        let hour = [7, 12].map(in_hours).into_iter().find(|hour| !["00", "01", "02", "03"].contains(&hour.as_str())).unwrap();
        for (id, schedule, interval) in [("daily", format!("daily {hour}:30"), 86400), ("every", "every 5m".into(), 300), ("unread", "at dawn".into(), 600)] {
            mem.put("crons", serde_json::json!({"_id": id, "schedule": schedule, "command": "time", "enabled": true, "interval_secs": interval, "next_run": "2026-10-08T12:00:00+00:00"}));
        }
        let before = Utc::now();
        // The zone the caller hands over is the fallback's; the stored one counts.
        assert_eq!(check_crons(&db, "UTC", &mut OffRecord::new()).await.len(), 3);
        let next = |id: &str| -> DateTime<Utc> {
            let job = mem.docs("crons").into_iter().find(|job| job["_id"] == id).unwrap();
            job["next_run"].as_str().unwrap().parse().unwrap()
        };
        assert_eq!(next("daily").with_timezone(&zone).format("%H:%M:%S").to_string(), format!("{hour}:30:00"));
        assert!(next("daily") > before && next("daily") < before + chrono::Duration::hours(14));
        for (id, seconds) in [("every", 300), ("unread", 600)] {
            let after = next(id) - before;
            assert!(after >= chrono::Duration::seconds(seconds) && after < chrono::Duration::seconds(seconds + 200), "{id}: {after}");
        }
    }

    #[test]
    fn a_run_document_carries_the_job_its_timing_and_a_capped_result() {
        let at: DateTime<Utc> = "2026-10-08T12:00:00Z".parse().unwrap();
        let doc = cron_run_doc("0199abcd-0000-7000-8000-000000000000", "system_status", at, 42, false, "ok");
        assert_eq!(doc["job_id"], "0199abcd-0000-7000-8000-000000000000");
        assert_eq!(doc["command"], "system_status");
        assert_eq!(doc["started_at"], "2026-10-08T12:00:00+00:00");
        assert_eq!(doc["elapsed_ms"], 42);
        assert_eq!(doc["is_error"], false);
        assert_eq!(doc["result"], "ok");
        assert_eq!(doc["truncated"], false);
        let long = "x".repeat(CRON_RESULT_MAX + 1);
        let doc = cron_run_doc("j", "time", at, 1, true, &long);
        assert_eq!(doc["result"].as_str().unwrap().len(), CRON_RESULT_MAX);
        assert_eq!(doc["truncated"], true);
        assert_eq!(doc["is_error"], true);
        assert_eq!(CRON_RESULT_MAX, 4096);
        assert_eq!(CRON_RUN_RETENTION_DAYS, 30);
        assert_eq!(CRON_RUN_TTL_FIELD, "started_at");
    }

    #[test]
    fn a_result_is_cut_on_a_character_boundary() {
        let at: DateTime<Utc> = "2026-10-08T12:00:00Z".parse().unwrap();
        // Three-byte characters: the cap falls inside one.
        let text = "日".repeat(CRON_RESULT_MAX / 3 + 10);
        let doc = cron_run_doc("j", "time", at, 1, false, &text);
        let kept = doc["result"].as_str().unwrap();
        assert!(kept.len() <= CRON_RESULT_MAX);
        assert!(kept.len() > CRON_RESULT_MAX - 3);
        assert!(text.starts_with(kept));
        assert_eq!(doc["truncated"], true);
    }
}

#[cfg(test)]
mod act_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_fire_carries_a_capped_result_and_the_whole_report() {
        let long = "x".repeat(CRON_RESULT_MAX + 50);
        let fired = CronFired::new("time", &long, true, "");
        assert_eq!(fired.result.len(), CRON_RESULT_MAX);
        assert_eq!(fired.text, format!("embraCRON [time]: {long}"));
        assert!(fired.act);
    }

    #[test]
    fn act_defaults_to_false_and_round_trips_on_a_job() {
        let plain = cron_job_doc("every 5m", 300, "time", "time", json!({}), "2026-10-08T12:05:00+00:00", false);
        assert_eq!(plain["act"], false);
        assert_eq!(plain["enabled"], true);
        assert_eq!(plain["command_name"], "time");
        let acting = cron_job_doc("every 5m", 300, "time", "time", json!({}), "2026-10-08T12:05:00+00:00", true);
        assert_eq!(acting["act"], true);
        let args: CronAddArgs = serde_json::from_value(json!({"schedule": "every 5m", "command": "time"})).unwrap();
        assert_eq!(args.act, None);
        let args: CronAddArgs =
            serde_json::from_value(json!({"schedule": "every 5m", "command": "time", "act": true})).unwrap();
        assert_eq!(args.act, Some(true));
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;
    use serde_json::json;

    fn job() -> serde_json::Value {
        json!({
            "_id": "0199abcd-0000-7000-8000-000000000000", "schedule": "every 5m",
            "command": "system_status", "enabled": true,
            "next_run": "2026-10-08T12:05:00+00:00", "last_run": "2026-10-08T12:00:00+00:00",
        })
    }

    #[test]
    fn the_runs_query_is_per_job_sorted_newest_first_under_a_limit() {
        let body = runs_query_body("0199abcd-0000-7000-8000-000000000000", 3);
        assert_eq!(body["filter"], json!({"job_id": "0199abcd-0000-7000-8000-000000000000"}));
        assert_eq!(body["sort"], json!([{"started_at": "desc"}, {"_id": "desc"}]));
        assert_eq!(body["limit"], json!(3));
        assert_eq!(CRON_LIST_RUNS_MAX, 20);
    }

    #[test]
    fn cron_list_without_runs_prints_as_before() {
        let out = render_cron_list(&[job()], &std::collections::HashMap::new(), "UTC");
        assert_eq!(
            out,
            "=== embraCRON Jobs (1) ===\n  [0199abcd-0000-7000-8000-000000000000] [ON] every 5m → system_status\n    Next: 2026-10-08T12:05:00+00:00 | Last: 2026-10-08T12:00:00+00:00\n"
        );
    }

    #[test]
    fn a_job_that_starts_a_turn_is_listed_as_one() {
        let mut acting = job();
        acting["act"] = json!(true);
        let out = render_cron_list(&[job(), acting], &std::collections::HashMap::new(), "UTC");
        assert_eq!(out.matches("(act: each run starts a turn with its result)").count(), 1, "{out}");
    }

    #[test]
    fn cron_list_with_runs_shows_each_jobs_runs_under_it() {
        let mut runs_by_job = std::collections::HashMap::new();
        runs_by_job.insert(
            "0199abcd-0000-7000-8000-000000000000".to_string(),
            Ok(vec![
                json!({"started_at": "2026-10-08T12:00:00+00:00", "elapsed_ms": 42, "is_error": false,
                       "result": "uptime 3h\nmemory 177 MB"}),
                json!({"started_at": "2026-10-08T11:55:00+00:00", "elapsed_ms": 7, "is_error": true,
                       "result": format!("cron dispatch failed: {}", "x".repeat(300))}),
            ]),
        );
        let out = render_cron_list(&[job()], &runs_by_job, "America/Los_Angeles");
        assert!(out.contains("    run 2026-10-08 05:00:00 PDT ok 42ms: uptime 3h memory 177 MB\n"), "{out}");
        assert!(out.contains("    run 2026-10-08 04:55:00 PDT ERR 7ms: cron dispatch failed: xxx"), "{out}");
        let err_line = out.lines().find(|l| l.contains("ERR 7ms")).unwrap();
        assert!(err_line.ends_with('…'), "{err_line}");
        assert!(err_line.len() < RUN_PREVIEW_MAX + 60);
        // A job with no recorded runs says so when runs were asked for.
        let mut empty = std::collections::HashMap::new();
        let id = || job()["_id"].as_str().unwrap().to_string();
        empty.insert(id(), Ok(Vec::new()));
        assert!(render_cron_list(&[job()], &empty, "UTC").contains("    runs: none recorded\n"));
        // And one whose runs could not be read says that, and no "none".
        empty.insert(id(), Err("busy".to_string()));
        let out = render_cron_list(&[job()], &empty, "UTC");
        assert!(out.contains("    runs: could not be read (busy)\n") && !out.contains("none recorded"), "{out}");
    }
}

#[cfg(test)]
mod daily_next_tests {
    use super::daily_next;
    use chrono::TimeZone;
    use chrono_tz::Tz;

    fn la() -> Tz {
        "America/Los_Angeles".parse().unwrap()
    }

    #[test]
    fn daily_0900_la_in_winter_is_1700_utc() {
        // 2026-01-15 12:00 UTC (04:00 PST) → next 09:00 PST is 2026-01-15 17:00 UTC.
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
        let next = daily_next(now, la(), 9, 0).unwrap();
        assert_eq!(next, chrono::Utc.with_ymd_and_hms(2026, 1, 15, 17, 0, 0).unwrap());
    }

    #[test]
    fn daily_0900_la_in_summer_is_1600_utc() {
        // 2026-07-15 12:00 UTC (05:00 PDT) → next 09:00 PDT is 2026-07-15 16:00 UTC.
        let now = chrono::Utc.with_ymd_and_hms(2026, 7, 15, 12, 0, 0).unwrap();
        let next = daily_next(now, la(), 9, 0).unwrap();
        assert_eq!(next, chrono::Utc.with_ymd_and_hms(2026, 7, 15, 16, 0, 0).unwrap());
    }

    #[test]
    fn daily_in_past_rolls_to_tomorrow() {
        // 2026-01-15 18:00 UTC (10:00 PST) → next 09:00 PST is 2026-01-16 17:00 UTC (today has passed).
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 15, 18, 0, 0).unwrap();
        let next = daily_next(now, la(), 9, 0).unwrap();
        assert_eq!(next, chrono::Utc.with_ymd_and_hms(2026, 1, 16, 17, 0, 0).unwrap());
    }

    #[test]
    fn dst_gap_falls_back_to_next_day() {
        // 2026-03-08 is spring-forward in the US; 02:30 local does not exist.
        // `daily_next` should fall through to 2026-03-09 02:30 (valid).
        let now = chrono::Utc.with_ymd_and_hms(2026, 3, 8, 0, 0, 0).unwrap();
        let next = daily_next(now, la(), 2, 30);
        assert!(next.is_some(), "should fall forward to next-day target");
    }

    #[test]
    fn invalid_hour_minute_returns_none() {
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
        assert!(daily_next(now, la(), 25, 0).is_none());
        assert!(daily_next(now, la(), 9, 60).is_none());
    }

    #[test]
    fn utc_tz_is_no_op() {
        // 2026-01-15 08:00 UTC → next 09:00 UTC is 2026-01-15 09:00 UTC.
        let now = chrono::Utc.with_ymd_and_hms(2026, 1, 15, 8, 0, 0).unwrap();
        let next = daily_next(now, chrono_tz::UTC, 9, 0).unwrap();
        assert_eq!(next, chrono::Utc.with_ymd_and_hms(2026, 1, 15, 9, 0, 0).unwrap());
    }
}

// ── Native tool-use registrations (NATIVE-TOOLS-01) ──
//
// Tool definitions only. `check_crons` above runs a job through the same
// registry these register into (`registry::dispatch`).

use embra_tool_macro::embra_tool;
use embra_tools_core::DispatchError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::registry::DispatchContext;

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "cron_add",
    is_side_effectful = true,
    description = "Schedule recurring tool execution. schedule accepts \"every 5m\", \"every 1h\", \"every 30s\", \"hourly\", \"daily HH:MM\" (resolved in the configured timezone; avoid 02:00-03:00 on DST days). command is a tool name, optionally followed by a JSON object of arguments, e.g. system_logs {\"service\":\"embra-brain\"}; the tool must exist and its required arguments must be given, or the job is refused. Cron dispatches it at each fire; every run is recorded (cron_list runs=N) and your next turn carries the results. With act=true each run also gives you a turn of your own with its result, in the active session, to act on it with your tools."
)]
pub struct CronAddArgs {
    pub schedule: String,
    /// A tool name, optionally followed by a JSON object of arguments.
    pub command: String,
    /// Start a model turn with the result when this job fires, so you can
    /// act on it. Default false: the result is shown and recorded only.
    #[serde(default)]
    pub act: Option<bool>,
}

impl CronAddArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let param = format!("{} | {}", self.schedule, self.command);
        Ok(cron_add(ctx.db, &param, ctx.config_tz, self.act.unwrap_or(false)).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "cron_list",
    description = "List all scheduled cron jobs with their id, schedule, command, enabled flag, and when each runs next and ran last. With runs=N, each job's last N recorded runs are listed under it: when each started, whether the dispatch failed, how long it took, and a preview of its result. Runs are kept for thirty days."
)]
pub struct CronListArgs {
    /// Recorded runs to show per job, newest first (default 0, at most 20).
    #[serde(default)]
    pub runs: Option<u32>,
}

impl CronListArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let runs = (self.runs.unwrap_or(0) as usize).min(CRON_LIST_RUNS_MAX);
        Ok(cron_list(ctx.db, runs, ctx.config_tz).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "cron_remove",
    is_side_effectful = true,
    description = "Remove a cron job by its id, or by the first eight characters of it or more where they name one job."
)]
pub struct CronRemoveArgs {
    pub id: String,
}

impl CronRemoveArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(cron_remove(ctx.db, &self.id).await)
    }
}

#[cfg(test)]
mod command_tests {
    //! A cron command is a tool name and a JSON object of arguments,
    //! checked when the job is scheduled; a stored job of either shape
    //! yields the plan the executor runs.
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_name_alone_schedules_with_no_arguments() {
        assert_eq!(parse_cron_command("system_status").unwrap(), ("system_status".to_string(), json!({})));
        assert_eq!(parse_cron_command("  system_status  ").unwrap().0, "system_status");
    }

    #[test]
    fn a_json_object_after_the_name_is_the_arguments() {
        let (name, args) = parse_cron_command(r#"system_logs {"service": "embra-brain", "lines": 50}"#).unwrap();
        assert_eq!(name, "system_logs");
        assert_eq!(args, json!({"service": "embra-brain", "lines": 50}));
    }

    #[test]
    fn a_name_that_is_not_a_tool_is_refused() {
        let why = parse_cron_command("make_coffee").unwrap_err();
        assert!(why.contains("not a tool"), "{why}");
        assert!(parse_cron_command("").is_err());
    }

    #[test]
    fn arguments_that_are_not_a_json_object_are_refused() {
        // The shape that was silently cut off before: words after the name.
        let why = parse_cron_command("system_logs embra-brain").unwrap_err();
        assert!(why.contains("JSON object"), "{why}");
        assert!(parse_cron_command("system_logs [1, 2]").is_err());
    }

    #[test]
    fn a_missing_required_argument_is_refused_when_scheduled_not_at_the_fire() {
        let why = parse_cron_command("remember").unwrap_err();
        assert!(why.contains("needs") && why.contains("content"), "{why}");
        assert!(parse_cron_command(r#"remember {"content": "check the build"}"#).is_ok());
    }

    #[test]
    fn a_job_runs_with_the_arguments_it_was_scheduled_with() {
        let doc = json!({"command": r#"system_logs {"service":"embrad"}"#,
                         "command_name": "system_logs", "command_args": {"service": "embrad"}});
        let plan = cron_dispatch_plan(&doc).unwrap();
        assert_eq!(plan.name, "system_logs");
        assert_eq!(plan.args, json!({"service": "embrad"}));
        assert_eq!(plan.note, None);
        assert_eq!(plan.display, r#"system_logs {"service":"embrad"}"#);
    }

    #[test]
    fn a_job_from_before_runs_with_what_can_be_read_and_says_what_cannot() {
        // Migration v7 kept the raw text; a JSON object in it is read.
        let doc = json!({"command": r#"system_logs {"service":"embrad"}"#, "command_name": "system_logs",
                         "command_args": {"_legacy_raw": r#"{"service":"embrad"}"#}});
        let plan = cron_dispatch_plan(&doc).unwrap();
        assert_eq!(plan.args, json!({"service": "embrad"}));
        assert!(plan.note.is_none());
        // Raw text that is not a JSON object is not passed, and the job says so.
        let doc = json!({"command": "system_logs embrad", "command_name": "system_logs",
                         "command_args": {"_legacy_raw": "embrad"}});
        let plan = cron_dispatch_plan(&doc).unwrap();
        assert_eq!(plan.args, json!({}));
        assert!(plan.note.as_deref().unwrap().contains("not passed"), "{:?}", plan.note);
        // A document with the command string alone, from before v7.
        let plan = cron_dispatch_plan(&json!({"command": "time"})).unwrap();
        assert_eq!((plan.name.as_str(), plan.args.clone(), plan.note.clone()), ("time", json!({}), None));
        assert!(cron_dispatch_plan(&json!({"command": ""})).is_none());
    }
}

#[cfg(test)]
mod id_prefix_tests {
    use super::{IdMatch, MIN_ID_PREFIX, resolve_id_prefix};

    /// A UUIDv7-shaped id whose timestamp is `ts_ms`.
    fn id_at(ts_ms: u64, tail: &str) -> String {
        let hex = format!("{:012x}", ts_ms);
        format!("{}-{}-7000-8000-{tail:0>12}", &hex[..8], &hex[8..])
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    const A: &str = "01a0edf5-4316-7a2b-8c3d-000000000001";
    const B: &str = "01a0edf5-9999-7a2b-8c3d-000000000002";
    const C: &str = "01b1ffff-0000-7a2b-8c3d-000000000003";

    #[test]
    fn a_full_id_resolves_to_itself() {
        assert_eq!(resolve_id_prefix(&ids(&[A, B, C]), A), IdMatch::One(A.to_string()));
    }

    #[test]
    fn a_unique_prefix_resolves_to_the_one_job_with_its_full_id() {
        assert_eq!(resolve_id_prefix(&ids(&[A, B, C]), "01b1ffff"), IdMatch::One(C.to_string()));
        assert_eq!(resolve_id_prefix(&ids(&[A, B, C]), "01a0edf5-43"), IdMatch::One(A.to_string()));
    }

    /// Two jobs created in the same minute share their first eight
    /// characters: the prefix names both and removes neither.
    #[test]
    fn an_ambiguous_prefix_names_every_matching_job_and_resolves_none() {
        assert_eq!(
            resolve_id_prefix(&ids(&[B, A, C]), "01a0edf5"),
            IdMatch::Several(ids(&[A, B]))
        );
    }

    /// Short prefixes are refused before matching, unique or not: seven
    /// characters would cover every job of a 17-minute window.
    #[test]
    fn a_prefix_shorter_than_eight_characters_is_refused_before_it_is_matched() {
        assert_eq!(resolve_id_prefix(&ids(&[C]), "01b1fff"), IdMatch::TooShort);
        assert_eq!(resolve_id_prefix(&ids(&[C]), ""), IdMatch::TooShort);
    }

    #[test]
    fn an_unknown_id_or_prefix_resolves_to_nothing() {
        assert_eq!(resolve_id_prefix(&ids(&[A, B]), "ffffffff"), IdMatch::None);
        assert_eq!(resolve_id_prefix(&ids(&[A, B]), C), IdMatch::None);
        assert_eq!(resolve_id_prefix(&[], "01a0edf5"), IdMatch::None);
    }

    #[test]
    fn matching_ignores_ascii_case() {
        assert_eq!(resolve_id_prefix(&ids(&[A, C]), "01B1FFFF"), IdMatch::One(C.to_string()));
        assert_eq!(resolve_id_prefix(&ids(&[A, C]), &C.to_uppercase()), IdMatch::One(C.to_string()));
    }

    /// Why eight: the first eight hex digits are the top 32 bits of the
    /// 48-bit millisecond timestamp, one value per 65,536 ms.
    #[test]
    fn eight_characters_separate_jobs_created_more_than_a_minute_apart() {
        let t0 = 1_700_000_000_000u64;
        let a = id_at(t0, "a");
        let later = id_at(t0 + 65_536, "b");
        let same_minute = id_at(t0 + 1, "c");
        assert_eq!(MIN_ID_PREFIX, 8);
        assert_ne!(&a[..MIN_ID_PREFIX], &later[..MIN_ID_PREFIX]);
        assert_eq!(&a[..MIN_ID_PREFIX], &same_minute[..MIN_ID_PREFIX]);
        assert_eq!(
            resolve_id_prefix(&[a.clone(), later.clone(), same_minute.clone()], &later[..8]),
            IdMatch::One(later)
        );
    }
}

#[cfg(test)]
mod native_args_tests {
    use super::*;

    #[test]
    fn cron_add_requires_schedule_and_command() {
        let a: CronAddArgs = serde_json::from_value(serde_json::json!({
            "schedule": "every 5m", "command": "system_status"
        }))
        .unwrap();
        assert_eq!(a.schedule, "every 5m");
        assert_eq!(a.command, "system_status");

        let err =
            serde_json::from_value::<CronAddArgs>(serde_json::json!({"schedule": "x"})).unwrap_err();
        assert!(err.to_string().contains("command"));
    }

    #[test]
    fn cron_tools_register() {
        let names: Vec<&'static str> = inventory::iter::<crate::tools::registry::ToolDescriptor>()
            .map(|d| d.name)
            .filter(|n| matches!(*n, "cron_add" | "cron_list" | "cron_remove"))
            .collect();
        assert_eq!(names.len(), 3, "all 3 cron tools register: {:?}", names);
    }
}
