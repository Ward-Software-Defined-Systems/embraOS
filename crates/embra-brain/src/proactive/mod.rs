use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::config;
use crate::db::WardsonDbClient;
use crate::provider::health::{self, ProviderProbe};

const NORMAL_CHECK_INTERVAL: Duration = Duration::from_secs(300); // 5 minutes
/// Most reminders handed over by one 15-second check.
const REMINDER_BATCH_MAX: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Priority {
    Critical,
    Normal,
    Low,
}

impl Priority {
    pub fn label(&self) -> &'static str {
        match self {
            Priority::Critical => "CRITICAL",
            Priority::Normal => "NOTICE",
            Priority::Low => "INFO",
        }
    }
}

/// What a reminder or a cron job set with `act=true` asks for when it
/// fires: a turn of the intelligence's own, run by one console's stream
/// (`grpc_service::notices`) in the active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActTrigger {
    pub kind: TriggerKind,
    /// What fired: the reminder's message, or the job's command as shown.
    pub headline: String,
    /// What the turn carries: the reminder's message, or the run's result
    /// (already cut at `CRON_RESULT_MAX`).
    pub body: String,
    /// The reminder's id, settled once its turn has begun or is not run
    /// (`tools::settle_reminder`).
    pub reminder: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Reminder,
    Cron,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TriggerKind::Reminder => "reminder",
            TriggerKind::Cron => "cron",
        }
    }
}

/// What a trigger turn persists as its user text starts with; retrieval
/// skips such turns like the other synthetic markers.
pub const TRIGGER_REMINDER_PREFIX: &str = "[Reminder fired]";
pub const TRIGGER_CRON_PREFIX: &str = "[embraCRON acted]";

/// What the proactive loops have the consoles say. It carries no timestamp
/// and no delivery flag: a notification is shown once, on every console
/// that is attached then, and nothing looks it up afterwards. What must not
/// repeat is decided before it is built (`health::transition_events`).
/// `act` is set when the reminder or job that fired asked for a turn, and
/// `reminder` is the id of a reminder that is settled by being shown
/// (`tools::settle_reminder`): one with `act` waits for its turn.
#[derive(Debug, Clone)]
pub struct Notification {
    pub priority: Priority,
    pub message: String,
    pub act: Option<ActTrigger>,
    pub reminder: Option<String>,
}

impl Notification {
    pub fn new(priority: Priority, message: impl Into<String>) -> Self {
        Self {
            priority,
            message: message.into(),
            act: None,
            reminder: None,
        }
    }

    pub fn with_act(mut self, act: ActTrigger) -> Self {
        self.act = Some(act);
        self
    }

    pub fn priority_label(&self) -> &str {
        self.priority.label()
    }
}

/// The notification for a reminder that fired: the text the console shows,
/// and the trigger when the reminder asked for a turn.
pub(crate) fn reminder_notification(fired: &crate::tools::FiredReminder) -> Notification {
    let notification = Notification::new(Priority::Normal, fired.text.clone());
    if fired.act {
        notification.with_act(ActTrigger {
            kind: TriggerKind::Reminder,
            headline: fired.message.clone(),
            body: fired.message.clone(),
            reminder: Some(fired.id.clone()),
        })
    } else {
        Notification { reminder: Some(fired.id.clone()), ..notification }
    }
}

/// The notification for a cron run: the report the console shows, and the
/// trigger with the run's result when the job asked for a turn.
pub(crate) fn cron_notification(fired: &crate::tools::cron::CronFired) -> Notification {
    let notification = Notification::new(Priority::Normal, fired.text.clone());
    if fired.act {
        notification.with_act(ActTrigger {
            kind: TriggerKind::Cron,
            headline: fired.display.clone(),
            body: fired.result.clone(),
            reminder: None,
        })
    } else {
        notification
    }
}

/// The pause before a proactive loop that died is started again.
const SUPERVISE_RESTART_PAUSE: Duration = Duration::from_secs(5);

/// Runs a proactive loop under supervision. The loops never return; one
/// that panicked (a tool handler unwinding through `check_crons`, a probe)
/// would otherwise die silently and take its subsystem with it until the
/// next boot (#59). The panic is logged and the loop built again by `make`
/// after [`SUPERVISE_RESTART_PAUSE`]; a loop that returns is logged the
/// same way. The activity sampler (`activity::db_sample`) runs under it too.
pub(crate) fn supervise<F, Fut>(name: &'static str, make: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    supervise_with(name, SUPERVISE_RESTART_PAUSE, make);
}

/// [`supervise`] with the pause as a parameter, for a test.
fn supervise_with<F, Fut>(name: &'static str, pause: Duration, make: F) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::spawn(make()).await {
                Ok(()) => tracing::error!(target: "proactive", loop_name = name, "proactive loop ended; starting it again"),
                Err(e) => tracing::error!(target: "proactive", loop_name = name, "proactive loop panicked: {e}; starting it again"),
            }
            tokio::time::sleep(pause).await;
        }
    })
}

/// The running engine's sender, for a notice that comes from outside the
/// loops: work that outlives the turn it belongs to and has no stream of
/// its own to answer on (a stopped image call's cancel, answered after the
/// turn has ended). Set once, by `start_proactive_engine`.
static OPERATOR_NOTICES: std::sync::OnceLock<mpsc::Sender<Notification>> = std::sync::OnceLock::new();

/// Hands the operator a notice from outside the proactive loops, as the
/// loops hand theirs over (`push_notification`): it never waits, and one
/// that finds no room or no listener is logged with its text. Not for what
/// a loop already says: a second path would say it twice.
pub(crate) fn tell_operator(notification: Notification) {
    hand_over(OPERATOR_NOTICES.get(), notification);
}

/// `tell_operator` with the sender given: there is none before the engine
/// is started (a development run, a test).
fn hand_over(tx: Option<&mpsc::Sender<Notification>>, notification: Notification) {
    match tx {
        Some(tx) => push_notification(tx, notification),
        None => warn!(
            priority = notification.priority_label(),
            "notice not handed over (the proactive engine is not started): {}",
            notification.message
        ),
    }
}

pub fn start_proactive_engine(
    db: &WardsonDbClient,
    config_tz: &str,
    boot_api_key: &str,
) -> mpsc::Receiver<Notification> {
    let (tx, rx) = mpsc::channel(64);
    // The same channel for `tell_operator`. A second start in one process
    // keeps the first sender, which is the one that is drained.
    let _ = OPERATOR_NOTICES.set(tx.clone());
    let db = db.clone();
    let config_tz = config_tz.to_string();

    // Normal health checks every 5 minutes: WardSONDB, the machine's memory
    // and the room on DATA, then the active LLM provider's endpoint (the first run, ~30 s after
    // boot, is the model check the config load never did). A `/provider`
    // switch or a finished setup flow re-runs the tick immediately.
    let tx_health = tx.clone();
    let db_health = db.clone();
    let boot_key = boot_api_key.to_string();
    supervise("health", move || {
        let db_health = db_health.clone();
        let tx_health = tx_health.clone();
        let boot_key = boot_key.clone();
        async move {
            // Initial delay to let the system stabilize
            tokio::time::sleep(Duration::from_secs(30)).await;

            let mut previous: Option<ProviderProbe> = None;
            // Whether the machine's memory stood at or over its line at the
            // last reading (`memory_notice`), and DATA's room under its own
            // (`room_notice`).
            let (mut memory_high, mut room_low) = (false, false);
            loop {
                run_health_checks(&db_health, &tx_health, &mut memory_high).await;
                tell_datas_room(&tx_health, &mut room_low, std::path::Path::new(crate::durable::DATA_MOUNT));
                previous = run_provider_probe(&db_health, &boot_key, previous, &tx_health).await;
                tokio::select! {
                    _ = tokio::time::sleep(NORMAL_CHECK_INTERVAL) => {}
                    _ = health::probe_requested() => {}
                }
            }
        }
    });

    // Reminder checks every 15 seconds. What was handed over is this
    // process's to know, and outlives a loop that is started again.
    let tx_reminders = tx.clone();
    let db_reminders = db.clone();
    let handed_over = Arc::new(tokio::sync::Mutex::new(crate::tools::HandedOver::new()));
    supervise("reminders", move || {
        let db_reminders = db_reminders.clone();
        let tx_reminders = tx_reminders.clone();
        let handed_over = handed_over.clone();
        async move {
            let mut handed_over = handed_over.lock().await;
            // Initial delay
            tokio::time::sleep(Duration::from_secs(10)).await;

            loop {
                deliver_due_reminders(&db_reminders, &tx_reminders, &mut handed_over).await;
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        }
    });

    // The OS's update check (`update_check`): a few minutes after boot and
    // once a day while the automatic check is on, a failed one again after
    // an hour. The operator is told once when a newer release is first
    // seen, whichever check saw it, this loop's or the tool's.
    let tx_update = tx.clone();
    supervise("update", move || {
        let tx_update = tx_update.clone();
        async move {
            tokio::time::sleep(crate::update_check::FIRST_CHECK_AFTER).await;

            loop {
                crate::update_check::tick().await;
                if let Some(text) = crate::update_check::take_notice() {
                    push_notification(&tx_update, Notification::new(Priority::Normal, text));
                }
                tokio::select! {
                    _ = tokio::time::sleep(crate::update_check::TICK) => {}
                    _ = crate::update_check::woken() => {}
                }
            }
        }
    });

    // Cron checks every 15 seconds. The report of a run is handed over
    // without waiting: this loop is what RUNS the jobs, and waiting for room
    // in the channel would stop every job behind the one being reported.
    let tx_cron = tx;
    let db_cron = db.clone();
    let config_tz_cron = config_tz;
    let off_record = Arc::new(tokio::sync::Mutex::new(crate::tools::cron::OffRecord::new()));
    supervise("cron", move || {
        let db_cron = db_cron.clone();
        let tx_cron = tx_cron.clone();
        let config_tz_cron = config_tz_cron.clone();
        let off_record = off_record.clone();
        async move {
            let mut off_record = off_record.lock().await;
            // Initial delay
            tokio::time::sleep(Duration::from_secs(15)).await;

            loop {
                let fired = crate::tools::cron::check_crons(&db_cron, &config_tz_cron, &mut off_record).await;
                for run in fired {
                    push_notification(&tx_cron, cron_notification(&run));
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        }
    });

    // embraOS-QNM (experimental): once a minute, while there is a QNM service
    // and every session is idle, the service is asked to learn from what it
    // recorded, where the GPUs and the processor's temperature leave room
    // (`maybe_consolidate_qnm_on_idle`; a GPU that sleeps is not woken for
    // the look). While the feature is off, which is how every machine
    // starts, a look reads the two records and nothing else: no GPU is
    // sampled and nothing is dialled.
    let db_qnm = db;
    supervise("qnm-consolidation", move || {
        let db_qnm = db_qnm.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let mut sampler: Option<embra_boot::gpu_meter::Sampler> = None;
            let thermal_dir = std::path::Path::new(crate::sessions::away::SYSFS_THERMAL);
            loop {
                if crate::qnm::current().is_some() {
                    let sampler = sampler.get_or_insert_with(embra_boot::gpu_meter::Sampler::of_this_machine);
                    let _ = crate::sessions::away::maybe_consolidate_qnm_on_idle(
                        &db_qnm,
                        sampler,
                        thermal_dir,
                        chrono::Utc::now(),
                        crate::sessions::away::IDLE_CONSOLIDATION_MIN_SECS,
                    )
                    .await;
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
    });

    rx
}

/// Non-blocking hand-off to the consoles. The channel is bounded (64) and
/// drained only while a console is attached (`grpc_service::notices`);
/// a headless boot fills it, and an awaiting `send` would park this loop
/// — and every check after it — forever. Dropping a notification nobody
/// is listening to is the right trade. What is dropped is logged with its
/// text, so a cron report that found no room can still be read back
/// (`system_logs`).
fn push_notification(tx: &mpsc::Sender<Notification>, notification: Notification) {
    handed_over(tx, notification);
}

/// [`push_notification`], and whether the notice found room.
fn handed_over(tx: &mpsc::Sender<Notification>, notification: Notification) -> bool {
    use mpsc::error::TrySendError;
    let (why, lost) = match tx.try_send(notification) {
        Ok(()) => return true,
        Err(TrySendError::Full(n)) => ("channel full", n),
        Err(TrySendError::Closed(n)) => ("channel closed", n),
    };
    warn!(
        priority = lost.priority_label(),
        "proactive notification dropped ({why}): {}",
        lost.message
    );
    false
}

/// Hands over a notice that is said once, where `state` changes. One that
/// found no room is said at the next look: `state` moves with the hand-over.
fn say_once(tx: &mpsc::Sender<Notification>, state: &mut bool, notice: impl FnOnce(&mut bool) -> Option<Notification>) {
    let mut next = *state;
    if notice(&mut next).is_none_or(|notice| handed_over(tx, notice)) {
        *state = next;
    }
}

/// Room for up to `max` notifications, reserved — or `None` when the
/// channel has none. A reserved slot cannot be taken by another loop, and
/// one that goes unused is returned when its permit drops.
fn reserve_slots(
    tx: &mpsc::Sender<Notification>,
    max: usize,
) -> Option<mpsc::PermitIterator<'_, Notification>> {
    let room = tx.capacity().min(max);
    if room == 0 {
        return None;
    }
    tx.try_reserve_many(room).ok()
}

/// Hand over the reminders that are due. Unlike every other notification a
/// reminder is never dropped: it is handed over only into a slot reserved
/// for it, and stays owed on its record until a console was shown it and the
/// turn it asked for has begun (`tools::settle_reminder`). With the channel
/// full, or the brain started again in between, the operator gets it late
/// instead of not at all.
async fn deliver_due_reminders(db: &WardsonDbClient, tx: &mpsc::Sender<Notification>, handed_over: &mut crate::tools::HandedOver) {
    let Some(slots) = reserve_slots(tx, REMINDER_BATCH_MAX) else {
        debug!("proactive channel full — due reminders wait in the store");
        return;
    };
    let fired = crate::tools::check_reminders(db, slots.len(), handed_over).await;
    for (slot, reminder) in slots.zip(fired) {
        slot.send(reminder_notification(&reminder));
    }
}

/// One provider probe: resolve the target from persisted config the way a
/// turn would, run it, keep the last context-window reading while the
/// model is unloaded (`health::carry_context_window`), publish it for
/// `/status`, and tell the operator about CHANGES
/// (`health::transition_events`).
async fn run_provider_probe(
    db: &WardsonDbClient,
    boot_key: &str,
    previous: Option<ProviderProbe>,
    tx: &mpsc::Sender<Notification>,
) -> Option<ProviderProbe> {
    // A pre-wizard boot has no config yet → nothing to probe. One that could
    // not be read says nothing of the provider: the last reading stands, and
    // nobody is told that the provider is not configured.
    let target = match config::config_if_set_up(db).await {
        Ok(cfg) => cfg.and_then(|cfg| crate::grpc_service::provider_probe_target(&cfg, boot_key)),
        Err(e) => {
            tracing::warn!("the provider is not probed this time: the stored configuration could not be read ({e})");
            return previous;
        }
    };
    let mut probe = health::probe(target.as_ref()).await;
    health::carry_context_window(previous.as_ref(), &mut probe);
    if probe.configured {
        if probe.healthy() {
            info!(
                target: "provider::health",
                kind = %probe.kind,
                model = %probe.model,
                endpoint = %probe.endpoint,
                latency_ms = ?probe.latency_ms,
                context_window = ?probe.context_window,
                "provider endpoint ok"
            );
        } else {
            warn!(
                target: "provider::health",
                kind = %probe.kind,
                model = %probe.model,
                endpoint = %probe.endpoint,
                reachable = probe.reachable,
                model_present = ?probe.model_present,
                key_state = ?probe.key_state,
                error = ?probe.error,
                context_window = ?probe.context_window,
                "provider endpoint check failed"
            );
        }
    }
    for notification in health::transition_events(previous.as_ref(), &probe) {
        push_notification(tx, notification);
    }
    health::record(probe.clone());
    Some(probe)
}

async fn run_health_checks(db: &WardsonDbClient, tx: &mpsc::Sender<Notification>, memory_high: &mut bool) {
    // Check WardSONDB health with degradation awareness
    match db.health_detailed().await {
        Ok(detail) if detail.up => {
            if detail.status == "degraded" {
                warn!("WardSONDB storage engine degraded");
                let warning_msg = detail
                    .warning
                    .unwrap_or_else(|| "Storage engine degraded".into());
                push_notification(
                    tx,
                    Notification::new(
                        Priority::Critical,
                        format!(
                        "CRITICAL: WardSONDB storage engine is degraded — {}. Memory and session writes may be failing silently.",
                        warning_msg
                        ),
                    ),
                );
            }
            if detail.write_pressure.as_deref() == Some("high") {
                push_notification(
                    tx,
                    Notification::new(
                        Priority::Normal,
                        "WardSONDB write pressure is high — compaction in progress, non-essential queries may be slow.",
                    ),
                );
            }
        }
        Ok(_) => {
            warn!("WardSONDB health check failed");
            push_notification(
                tx,
                Notification::new(
                    Priority::Critical,
                    "WardSONDB is not responding. Data persistence may be affected.",
                ),
            );
        }
        Err(e) => {
            error!("WardSONDB health check error: {}", e);
            push_notification(
                tx,
                Notification::new(
                    Priority::Critical,
                    format!("WardSONDB health check error: {}", e),
                ),
            );
        }
    }

    tell_machine_memory(tx, memory_high, std::path::Path::new("/proc"));
}

/// The machine's memory at a health check, read from the kernel's
/// records at `proc`: said once when the share in use reaches the line,
/// and once when it is back under it (`memory_notice`).
fn tell_machine_memory(tx: &mpsc::Sender<Notification>, high: &mut bool, proc: &std::path::Path) {
    let reading = crate::tools::status::MachineMemoryReport::read(proc);
    say_once(tx, high, |high| memory_notice(high, reading.as_ref()));
}

/// The share of the machine's memory in use, in percent, at which the
/// operator is told (`memory_notice`).
const MEMORY_NOTICE_PERCENT: u64 = 95;

/// What the operator is told of the machine's memory at a health check:
/// once when the share in use reaches `MEMORY_NOTICE_PERCENT`, and once
/// when it is back under it. `high` is where the last reading stood, and
/// this one moves it; a reading that could not be taken says nothing and
/// moves nothing. The brain's own memory is not what is said: it is one
/// process of the machine, and `system_status` shows it beside the
/// machine's.
fn memory_notice(high: &mut bool, now: Option<&crate::tools::status::MachineMemoryReport>) -> Option<Notification> {
    let now = now?;
    let at_or_over = now.used_percent >= MEMORY_NOTICE_PERCENT;
    if at_or_over == *high {
        return None;
    }
    *high = at_or_over;
    let gb = crate::native_model::gb;
    let figures = format!("{} GB of {} GB, {} GB available", gb(now.used_mb), gb(now.total_mb), gb(now.available_mb));
    let message = if at_or_over {
        format!("The machine's memory is {}% in use: {figures}.", now.used_percent)
    } else {
        format!("The machine's memory is back under {MEMORY_NOTICE_PERCENT}% in use: {figures}.")
    };
    Some(Notification::new(Priority::Normal, message))
}

/// The room that is left on DATA at a health check: said once when it falls
/// under `DATA_RESERVE_MIB`, and once when it is back (`room_notice`).
fn tell_datas_room(tx: &mpsc::Sender<Notification>, low: &mut bool, data: &std::path::Path) {
    let free = crate::tools::file_copy::available_bytes(data).ok();
    say_once(tx, low, |low| room_notice(low, free.map(|bytes| bytes / embra_boot::layout::MIB)));
}

/// What the operator is told of DATA's room: once when less than
/// `DATA_RESERVE_MIB` is free, where the file tools stop
/// (`file_copy::room_for`) and before the database takes nothing new, and
/// once when twice that is free again. Between the two it says nothing: the
/// database's own tidying moves the figure by some tens of MiB.
fn room_notice(low: &mut bool, free_mib: Option<u64>) -> Option<Notification> {
    use embra_boot::layout::{DATA_RESERVE_MIB, DATABASE_FLOOR_MIB};
    let free = free_mib?;
    let now_low = free < DATA_RESERVE_MIB * if *low { 2 } else { 1 };
    if now_low == *low {
        return None;
    }
    *low = now_low;
    let message = if now_low {
        format!(
            "DATA has {free} MiB free. Under {DATA_RESERVE_MIB} MiB the file tools write nothing that grows, and with less than {DATABASE_FLOOR_MIB} MiB the database takes nothing new: no memory, no new session, no reminder. {}.",
            crate::db::error::MAKES_ROOM
        )
    } else {
        format!("DATA has room again: {free} MiB free.")
    };
    Some(Notification::new(Priority::Normal, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DATA's room is said once when it runs low, not again while it is
    /// low, and once when there is plenty again.
    #[test]
    fn datas_room_is_said_once_when_it_runs_low_and_once_when_it_is_back() {
        let mut low = false;
        let mut at = |free| room_notice(&mut low, Some(free)).map(|notice| notice.message);
        assert_eq!(at(256), None);
        let told = at(255).expect("under the line");
        for part in ["DATA has 255 MiB free", "Under 256 MiB the file tools write nothing that grows", "less than 128 MiB", "/embra/workspace", "/backup delete", "/native remove"] {
            assert!(told.contains(part), "{part}: {told}");
        }
        assert_eq!([at(90), at(256), at(511)], [None, None, None], "still low: told once");
        assert_eq!(at(512).as_deref(), Some("DATA has room again: 512 MiB free."));
        assert_eq!(at(300), None);
        assert!(room_notice(&mut low, None).is_none());

        // What a file system says of itself, and nothing where there is none.
        let (tx, mut rx) = mpsc::channel(4);
        let mut low = true;
        tell_datas_room(&tx, &mut low, std::path::Path::new("/no/such/place"));
        assert!(rx.try_recv().is_err() && low);

        // One that finds no room with the consoles is said at the next look.
        let (tx, mut rx) = mpsc::channel(1);
        assert!(handed_over(&tx, note("first")));
        let mut low = false;
        say_once(&tx, &mut low, |low| room_notice(low, Some(100)));
        assert_eq!((rx.try_recv().unwrap().message.as_str(), low), ("first", false));
        say_once(&tx, &mut low, |low| room_notice(low, Some(100)));
        assert!(low && rx.try_recv().unwrap().message.starts_with("DATA has 100 MiB free"));
    }

    fn note(text: &str) -> Notification {
        Notification::new(Priority::Normal, text)
    }

    /// The kernel's record of a machine of `total_mb` with `available_mb`
    /// available.
    fn reading(total_mb: u64, available_mb: u64) -> crate::tools::status::MachineMemoryReport {
        crate::tools::status::MachineMemoryReport::of(&format!("MemTotal: {} kB\nMemAvailable: {} kB\n", total_mb * 1024, available_mb * 1024)).expect("both figures")
    }

    /// The machine's memory is said once when the share in use reaches
    /// 95%, not again while it stays there, and once when it is back
    /// under.
    #[test]
    fn the_machines_memory_is_said_once_at_95_percent_in_use_and_once_when_it_is_back_under() {
        let mut high = false;
        // 128 GB: 124,518 MiB in use is 94%, 124,519 is 95%.
        assert!(memory_notice(&mut high, Some(&reading(131_072, 6_554))).is_none(), "94% says nothing");
        let told = memory_notice(&mut high, Some(&reading(131_072, 6_553))).expect("95% is told");
        assert_eq!(
            (told.priority_label(), told.message.as_str()),
            ("NOTICE", "The machine's memory is 95% in use: 121.6 GB of 128.0 GB, 6.4 GB available.")
        );
        assert!(told.act.is_none(), "a notice asks for no turn");
        assert!(memory_notice(&mut high, Some(&reading(131_072, 1_024))).is_none(), "still over: told once");
        let back = memory_notice(&mut high, Some(&reading(131_072, 47_000))).expect("back under is told");
        assert_eq!(back.message, "The machine's memory is back under 95% in use: 82.1 GB of 128.0 GB, 45.9 GB available.");
        assert!(memory_notice(&mut high, Some(&reading(131_072, 47_000))).is_none(), "still under: told once");
    }

    /// A health check reads the machine's memory from the kernel's record
    /// and hands the operator its notice: once at the line, once back
    /// under, and nothing without the record.
    #[test]
    fn a_health_check_hands_over_the_machines_memory_from_the_kernels_record() {
        let proc = std::env::temp_dir().join(format!("embra-brain-proactive-memory-{}", std::process::id()));
        std::fs::create_dir_all(&proc).unwrap();
        let write = |available_mib: u64| {
            std::fs::write(proc.join("meminfo"), format!("MemTotal: {} kB\nMemAvailable: {} kB\n", 131_072 * 1024, available_mib * 1024)).unwrap()
        };
        let (tx, mut rx) = mpsc::channel(4);
        let mut high = false;
        write(6_553);
        tell_machine_memory(&tx, &mut high, &proc);
        tell_machine_memory(&tx, &mut high, &proc);
        write(47_000);
        tell_machine_memory(&tx, &mut high, &proc);
        let said: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).map(|n| n.message).collect();
        assert_eq!(
            said,
            [
                "The machine's memory is 95% in use: 121.6 GB of 128.0 GB, 6.4 GB available.",
                "The machine's memory is back under 95% in use: 82.1 GB of 128.0 GB, 45.9 GB available.",
            ]
        );
        // Without the kernel's record nothing is said.
        std::fs::remove_file(proc.join("meminfo")).unwrap();
        tell_machine_memory(&tx, &mut high, &proc);
        assert!(rx.try_recv().is_err(), "no record: nothing is said");
        let _ = std::fs::remove_dir_all(&proc);
    }

    /// A reading that could not be taken says nothing and leaves where
    /// the last one stood.
    #[test]
    fn a_memory_reading_that_could_not_be_taken_says_nothing_and_moves_nothing() {
        for stood in [false, true] {
            let mut high = stood;
            assert!(memory_notice(&mut high, None).is_none());
            assert_eq!(high, stood);
        }
    }

    #[test]
    fn a_full_channel_drops_the_notification_and_returns() {
        // Not a #[tokio::test]: push_notification must not need a runtime
        // to get out of the way.
        let (tx, mut rx) = mpsc::channel(2);
        push_notification(&tx, note("one"));
        push_notification(&tx, note("two"));
        push_notification(&tx, note("three")); // no room: dropped, not awaited
        assert_eq!(rx.try_recv().unwrap().message, "one");
        assert_eq!(rx.try_recv().unwrap().message, "two");
        assert!(rx.try_recv().is_err());
        // A closed channel is the same non-event.
        drop(rx);
        push_notification(&tx, note("four"));
    }

    /// A notice from outside the loops goes into the channel the Converse
    /// stream drains, as it is; one that finds the channel full, or no
    /// engine at all, is dropped without a wait.
    #[test]
    fn a_notice_from_outside_the_loops_is_handed_over_or_dropped_and_never_waits() {
        let (tx, mut rx) = mpsc::channel(1);
        hand_over(Some(&tx), Notification::new(Priority::Normal, "the stopped request had started"));
        let got = rx.try_recv().expect("handed over");
        assert_eq!((got.priority_label(), got.message.as_str()), ("NOTICE", "the stopped request had started"));
        assert!(got.act.is_none(), "a notice asks for no turn");
        hand_over(Some(&tx), Notification::new(Priority::Low, "one"));
        hand_over(Some(&tx), Notification::new(Priority::Low, "two")); // no room: dropped, not awaited
        assert_eq!(rx.try_recv().unwrap().message, "one");
        assert!(rx.try_recv().is_err());
        hand_over(None, Notification::new(Priority::Low, "nobody listens"));
    }

    #[test]
    fn slots_are_reserved_up_to_what_is_free() {
        let (tx, mut rx) = mpsc::channel(4);
        push_notification(&tx, note("health"));

        let slots = reserve_slots(&tx, 16).expect("three slots are free");
        assert_eq!(slots.len(), 3);
        // Reserved means taken: nobody else gets them meanwhile.
        assert_eq!(tx.capacity(), 0);
        push_notification(&tx, note("cron report")); // dropped

        // Two reminders fire into three slots; the third slot goes back.
        for (slot, text) in slots.zip(["first", "second"]) {
            slot.send(note(text));
        }
        assert_eq!(tx.capacity(), 1);
        let got: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|n| n.message)
            .collect();
        assert_eq!(got, ["health", "first", "second"]);
    }

    /// A reminder that fired waits in memory for a console. The brain that
    /// starts again before one came hands it over once more, and none does
    /// after it was shown.
    #[tokio::test]
    async fn a_reminder_that_fired_and_was_shown_to_nobody_is_handed_over_by_the_next_start() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.put("reminders", serde_json::json!({"_id": "r1", "message": "the oven", "trigger_at": "2020-01-01T00:00:00+00:00", "fired": false, "act": true}));
        // One that an earlier release fired: nothing says that it is owed.
        mem.put("reminders", serde_json::json!({"_id": "r0", "message": "long ago", "trigger_at": "2020-01-01T00:00:00+00:00", "fired": true}));
        async fn started(db: &WardsonDbClient, checks: usize) -> Vec<Notification> {
            let (tx, mut rx) = mpsc::channel(8);
            let mut handed_over = crate::tools::HandedOver::new();
            for _ in 0..checks {
                deliver_due_reminders(db, &tx, &mut handed_over).await;
            }
            std::iter::from_fn(|| rx.try_recv().ok()).collect()
        }
        for start in ["the first", "the next", "the one after"] {
            let told = started(&db, 3).await;
            assert_eq!(told.iter().map(|n| n.message.as_str()).collect::<Vec<_>>(), ["Reminder: the oven"], "{start}: once, however often it looks");
            assert_eq!(told[0].act.as_ref().and_then(|act| act.reminder.as_deref()), Some("r1"), "{start}: with the turn it asks for");
        }
        // The clock went back behind the time of one that waits for its
        // console: it is not handed over a second time when that time comes.
        mem.put("reminders", serde_json::json!({"_id": "r2", "message": "the kettle", "trigger_at": "2999-01-01T00:00:00+00:00", "fired": true, "owed": true}));
        let (tx, mut rx) = mpsc::channel(8);
        let mut handed_over = crate::tools::HandedOver::from(["r1", "r2"].map(|id| (id.to_string(), String::new())));
        deliver_due_reminders(&db, &tx, &mut handed_over).await;
        mem.put("reminders", serde_json::json!({"_id": "r2", "message": "the kettle", "trigger_at": "2020-01-01T00:00:00+00:00", "fired": true, "owed": true}));
        deliver_due_reminders(&db, &tx, &mut handed_over).await;
        assert!(rx.try_recv().is_err(), "each was handed over by this process");
        crate::tools::settle_reminder(&db, "r2".to_string());

        let fired_at = |mem: &crate::db::mem::MemDb| mem.docs("reminders").iter().find(|doc| doc["_id"] == "r1").unwrap()["fired_at"].clone();
        let first = fired_at(&mem);
        crate::tools::settle_reminder(&db, "r1".to_string());
        while mem.docs("reminders").iter().any(|doc| doc["owed"] == true) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started(&db, 3).await.is_empty(), "it was shown");
        assert_eq!((fired_at(&mem), first.is_string()), (first, true), "it fired once");
    }

    #[test]
    fn a_reminder_with_act_carries_its_trigger_and_one_without_carries_none() {
        let plain = reminder_notification(&crate::tools::FiredReminder {
            id: "r1".into(),
            text: "Reminder: check the build".into(),
            message: "check the build".into(),
            act: false,
        });
        assert_eq!(plain.message, "Reminder: check the build");
        assert!(plain.act.is_none());
        assert_eq!(plain.reminder.as_deref(), Some("r1"), "settled once it is shown");
        let acting = reminder_notification(&crate::tools::FiredReminder {
            id: "r2".into(),
            text: "Reminder: check the build".into(),
            message: "check the build".into(),
            act: true,
        });
        assert_eq!(acting.message, "Reminder: check the build");
        assert_eq!(
            acting.act,
            Some(ActTrigger {
                kind: TriggerKind::Reminder,
                headline: "check the build".into(),
                body: "check the build".into(),
                reminder: Some("r2".into()),
            })
        );
        assert_eq!(acting.reminder, None, "its turn settles it");
        assert_eq!(TriggerKind::Reminder.as_str(), "reminder");
        assert_eq!(TriggerKind::Cron.as_str(), "cron");
    }

    #[test]
    fn a_cron_fire_with_act_carries_its_result() {
        let run = crate::tools::cron::CronFired::new("system_status", "uptime 3h", true, "");
        let n = cron_notification(&run);
        assert_eq!(n.message, "embraCRON [system_status]: uptime 3h");
        assert_eq!(
            n.act,
            Some(ActTrigger {
                kind: TriggerKind::Cron,
                headline: "system_status".into(),
                body: "uptime 3h".into(),
                reminder: None,
            })
        );
        let quiet = crate::tools::cron::CronFired::new("system_status", "uptime 3h", false, " (note)");
        assert_eq!(quiet.text, "embraCRON [system_status]: uptime 3h (note)");
        assert!(cron_notification(&quiet).act.is_none());
    }

    #[test]
    fn no_room_means_no_slots_and_nothing_to_fire() {
        let (tx, _rx) = mpsc::channel(1);
        push_notification(&tx, note("fills it"));
        assert!(reserve_slots(&tx, 16).is_none());
        // The cap is honored when there is plenty of room.
        let (tx, _rx) = mpsc::channel(64);
        assert_eq!(reserve_slots(&tx, REMINDER_BATCH_MAX).unwrap().len(), REMINDER_BATCH_MAX);
        assert!(reserve_slots(&tx, 0).is_none());
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    /// A configuration that could not be read says nothing of the provider.
    /// The last reading stands, and the operator is not told that nothing is
    /// configured.
    #[tokio::test]
    async fn a_configuration_that_could_not_be_read_is_no_provider_that_is_not_configured() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let before = health::probe(None).await;
        let mut reached = before.clone();
        (reached.configured, reached.reachable, reached.model) = (true, true, "opus".to_string());
        mem.fail("config.system", true);
        let (tx, mut told) = mpsc::channel(8);

        let now = run_provider_probe(&db, "", Some(reached), &tx).await.expect("the reading stands");

        assert!(now.configured && now.model == "opus", "{now:?}");
        assert!(told.try_recv().is_err(), "nothing is said");
    }
}

#[cfg(test)]
mod supervise_tests {
    use super::supervise_with;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// Polls `done` every 10 ms until it holds or `deadline` has passed.
    async fn wait_until(done: impl Fn() -> bool, deadline: Duration) {
        let started = tokio::time::Instant::now();
        while !done() && started.elapsed() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A loop that panics is started again after the pause; one that runs
    /// is left alone (#59). The second start is awaited with a deadline, not
    /// read after a fixed sleep: under a loaded test run the fixed 400 ms
    /// once saw the restart still pending (the verification of 2026-10-24).
    /// The second run never ends, so the count can never pass two.
    #[tokio::test]
    async fn a_proactive_loop_that_panics_is_started_again() {
        let starts = Arc::new(AtomicUsize::new(0));
        let counter = starts.clone();
        let handle = supervise_with("probe", Duration::from_millis(20), move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("the first run dies");
                }
                std::future::pending::<()>().await
            }
        });
        let probe = starts.clone();
        wait_until(move || probe.load(Ordering::SeqCst) == 2, Duration::from_secs(10)).await;
        assert_eq!(starts.load(Ordering::SeqCst), 2, "started, died, started again");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(starts.load(Ordering::SeqCst), 2, "and then left alone");
        handle.abort();
    }
}
