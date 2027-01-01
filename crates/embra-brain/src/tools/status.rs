//! The status tools: `system_status`, `system_logs`, `uptime_report` and
//! `changelog`, with the status structs the gRPC surface serializes.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use embra_tool_macro::embra_tool;
use embra_tools_core::DispatchError;
use schemars::JsonSchema;

use super::sessions;
use crate::db::{WardsonDbClient, MEMORY_FETCH_WINDOW};
use crate::tools::registry::DispatchContext;

// ── Startup Time ──

static START_TIME: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn init_start_time() {
    START_TIME.get_or_init(std::time::Instant::now);
}

/// Seconds since this embra-brain process started. Not the same as session
/// age — sessions persist across process restarts, whereas this counter resets
/// on every launch. Used by uptime_report and SystemStatus.uptime_seconds.
fn process_uptime_secs() -> u64 {
    START_TIME.get().map(|t| t.elapsed().as_secs()).unwrap_or(0)
}

// ── The running kernel ──

/// Where the kernel names its release (`uname -r`). The brain reads it
/// itself, as `security_check` reads `/proc/mounts`: the read jail is for
/// paths a tool is given. The QEMU scripts boot with `quiet`, which keeps
/// the kernel's own `Linux version …` banner (a notice, below the quiet
/// console level) off the serial console, so `system_status` and
/// `uptime_report` are where the running kernel is named (2026-10-31).
const KERNEL_RELEASE_PATH: &str = "/proc/sys/kernel/osrelease";

/// The running kernel's release, or none when it could not be read.
fn kernel_release() -> Option<String> {
    std::fs::read_to_string(KERNEL_RELEASE_PATH).ok().and_then(|s| kernel_release_from(&s))
}

/// The release as `uname -r` prints it: the first line, trimmed; an empty
/// file is none.
fn kernel_release_from(contents: &str) -> Option<String> {
    let release = contents.lines().next().unwrap_or("").trim();
    (!release.is_empty()).then(|| release.to_string())
}

#[cfg(test)]
mod kernel_release_tests {
    use super::{kernel_release, kernel_release_from};

    #[test]
    fn the_release_is_the_first_line_trimmed_and_an_empty_file_is_none() {
        assert_eq!(kernel_release_from("6.18.60\n"), Some("6.18.60".to_string()));
        assert_eq!(kernel_release_from("6.18.60-dirty\n"), Some("6.18.60-dirty".to_string()));
        assert_eq!(kernel_release_from(" 6.18.60 \nsecond line"), Some("6.18.60".to_string()));
        assert_eq!(kernel_release_from(""), None);
        assert_eq!(kernel_release_from("\n"), None);
    }

    /// The reader names the kernel this process runs on: what `uname -r`
    /// prints.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_release_is_the_running_kernels() {
        let uname = std::process::Command::new("uname").arg("-r").output().expect("uname runs on every Linux host");
        let expected = String::from_utf8_lossy(&uname.stdout).trim().to_string();
        assert!(!expected.is_empty(), "uname -r printed nothing");
        assert_eq!(kernel_release(), Some(expected));
    }
}

// ── Tool Dispatch ──
//
// Native tool-use dispatch lives in `tools/registry.rs` — the legacy
// `name args` string parser and match-block dispatcher were removed
// in Stage 3 of the NATIVE-TOOLS-01 migration. Each tool now declares a
// typed args struct annotated with `#[embra_tool(name, description)]`, and
// `registry::dispatch(name, input, ctx)` is the single entry point.

// ── Existing Tools ──

/// WardSONDB lifetime counters. All four are wardsondb-scoped (document
/// inserts/queries/deletes the DB itself routed) and explicitly NOT
/// global OS counters — filesystem ops via `file_delete` etc. don't tick
/// them. The nested placement under `wardsondb.lifetime` makes that scope
/// honest in the rendered JSON.
#[derive(Debug, Serialize)]
pub struct WardsondbLifetime {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inserts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletes: Option<u64>,
}

/// Per-collection search-window parity (FIX-6). `count` is the authoritative
/// server-side document count (`count_only`); `saturated` means the
/// collection has outgrown the tool fetch window and windowed search is no
/// longer covering every document.
#[derive(Debug, Serialize)]
pub struct MemoryCollectionStatus {
    pub name: String,
    /// None when the count query failed (serializes as null).
    pub count: Option<u64>,
    pub window: usize,
    pub saturated: bool,
}

#[derive(Debug, Serialize)]
pub struct WardsondbSection {
    pub healthy: bool,
    /// The collections by name; null where they could not be listed, with
    /// the reason beside it.
    pub collections: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collections_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_poisoned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<WardsondbLifetime>,
    pub memory_collections: Vec<MemoryCollectionStatus>,
}

/// The active LLM provider's last endpoint probe (`provider::health`):
/// reachability, model presence, key state, latency, age. Absent until
/// the health loop has run once (~30 s after boot).
#[derive(Debug, Serialize)]
pub struct ProviderStatus {
    #[serde(flatten)]
    pub probe: crate::provider::health::ProviderProbe,
    /// `up` | `down` | `unknown` (unknown = nothing configured yet).
    pub state: &'static str,
    pub checked_secs_ago: u64,
}

impl From<crate::provider::health::ProviderProbe> for ProviderStatus {
    fn from(probe: crate::provider::health::ProviderProbe) -> Self {
        Self {
            state: probe.state(),
            checked_secs_ago: probe.age_secs(),
            probe,
        }
    }
}

/// Embedding failures since boot (`embedding::cache::failures`). A failure
/// never fails a write — the node is saved without a vector and backfill
/// retries it — so this block, and `/embeddings`, are where a broken model
/// or missing weights show.
#[derive(Debug, Serialize)]
pub struct EmbeddingHealth {
    pub failures_write: u64,
    pub failures_query: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<crate::embedding::cache::EmbeddingFailure>,
}

/// The A/B slots as embrad published them at boot (`/run/embra/boot-status`;
/// `embra_boot::BootStatus`): absent without that file (a development
/// host). embrad writes it at every boot, so a boot without a slot (the
/// direct-kernel path) has the block with `booted: null`.
#[derive(Debug, Serialize)]
pub struct SlotReport {
    pub booted: Option<String>,
    pub trial: bool,
    pub confirmed: String,
    pub active: Option<String>,
    pub pending: Option<String>,
    pub tries_left: Option<u8>,
    pub slot_a_status: Option<String>,
    pub slot_b_status: Option<String>,
    pub build_id: Option<String>,
    pub engine: Option<String>,
    pub summary: String,
}

impl From<embra_boot::BootStatus> for SlotReport {
    fn from(b: embra_boot::BootStatus) -> Self {
        SlotReport {
            summary: b.summary(),
            booted: b.slot.map(|s| s.to_string()),
            trial: b.trial,
            confirmed: b.confirmed,
            active: b.active.map(|s| s.to_string()),
            pending: b.pending.map(|s| s.to_string()),
            tries_left: b.tries_left,
            slot_a_status: b.slot_a_status.map(|s| s.as_str().to_string()),
            slot_b_status: b.slot_b_status.map(|s| s.as_str().to_string()),
            build_id: b.build_id,
            engine: b.engine,
        }
    }
}

/// The slot report of this boot, `None` without a status file.
pub fn slot_report() -> Option<SlotReport> {
    embra_boot::BootStatus::read().map(SlotReport::from)
}

/// The clock as embrad keeps it (`/run/embra/clock-status`, written at boot
/// and at every check since; `embra_boot::ClockStatus`): whether a time
/// server set it this boot, whether it is
/// known to be behind (the hardware clock had lost its time and no server
/// answered, so the clock resumed from the last time this machine saved,
/// or from the image's build time), and the sentence that says which.
/// Absent on a development host.
#[derive(Debug, Serialize)]
pub struct ClockReport {
    pub synchronized: bool,
    /// The clock is known to be behind the real time: every certificate
    /// date check runs against it, and every timestamp written until a time
    /// server answers carries it.
    pub behind: bool,
    pub summary: String,
}

impl From<embra_boot::ClockStatus> for ClockReport {
    fn from(c: embra_boot::ClockStatus) -> Self {
        ClockReport { synchronized: c.synchronized(), behind: c.is_a_guess(), summary: c.summary() }
    }
}

/// The clock report of this boot, `None` without embrad's record.
pub fn clock_report() -> Option<ClockReport> {
    embra_boot::ClockStatus::read().map(ClockReport::from)
}

/// The provider gateway in the report: as it is stored, or why that is not
/// known. Left out for a read that failed, it read as no gateway.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum GatewayReport {
    Stored(crate::config::ProviderGateway),
    Unread { error: String },
}

#[derive(Debug, Serialize)]
pub struct SystemStatus {
    pub version: String,
    /// The A/B slots (`slot_report`); omitted without embrad's status file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<SlotReport>,
    /// What set the clock and what the last check came to (`clock_report`);
    /// omitted without
    /// embrad's record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<ClockReport>,
    /// The running kernel's release (`uname -r`, from
    /// `/proc/sys/kernel/osrelease`); null when it could not be read.
    pub kernel: Option<String>,
    pub uptime_seconds: u64,
    /// The brain process's own resident memory (`VmRSS`), in MiB.
    pub memory_usage_mb: Option<u64>,
    /// The machine's memory as the kernel says it
    /// ([`MachineMemoryReport`]); omitted where its record cannot be
    /// read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_memory: Option<MachineMemoryReport>,
    pub soul_status: String,
    /// True iff any memory collection exceeds the search window (FIX-6) —
    /// the correct replacement for the confabulated "frozen FTS indexer"
    /// monitoring idea: it watches the thing that can actually fail.
    pub search_window_saturated: bool,
    pub wardsondb: WardsondbSection,
    /// See [`ProviderStatus`]; omitted before the first probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderStatus>,
    /// The provider gateway as configured (`/local-ai-gateway`): its URL
    /// and whether requests go through it; omitted while none is stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_gateway: Option<GatewayReport>,
    /// The brain's update check (`update_check`): whether a newer release
    /// is published, as the updater last answered, and whether the brain
    /// asks by itself; omitted on a machine without the updater.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<crate::update_check::UpdateStatus>,
    /// The network as embrad keeps it (`/network` shows the same): the
    /// machine's name, each card with its link, its address and, for a
    /// Wi-Fi card, the name of the network it is on, the resolvers; omitted
    /// on a machine without embrad's status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::network::NetworkReport>,
    /// The native model the operator keeps loaded and its server (`/native`
    /// shows the same); omitted while none is asked for, and on a machine
    /// without embrad's status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_model: Option<NativeModelReport>,
    /// The machine's GPUs as the web console's meter reads them
    /// (`embra_boot::gpu_meter`): one a GPU whose driver gives figures
    /// (amdgpu, i915, xe, nvidia); omitted on a machine with none, which
    /// every virtual machine without a card of the host's is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<GpuReport>,
    /// The display console of this boot, as embrad put it on record
    /// (`embra_boot::DisplayConsole`): the card it is shown on and how it
    /// is drawn there, on the card's GPU or in software with the reason.
    /// Omitted on a boot without a display console (`embra.kiosk=0`, no
    /// display, an image without one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_console: Option<DisplayConsoleReport>,
    /// The swarm on this instance (embraOS-Epoch-Swarm, experimental;
    /// `/swarm` shows the same): embrad's word for the swarm service, and
    /// where the instance stands. Omitted on a machine without embrad's
    /// record of the service whose brain has no stream to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swarm: Option<SwarmReport>,
    /// embraOS-QNM (experimental): whether it is switched on and how the
    /// QNM service stands, from embrad's record of it, the parts the
    /// operator switched on and the ones in force, and what the gate
    /// decided since the brain started. None where nothing is switched on
    /// and embrad keeps no record (a development host).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qnm: Option<QnmStatusReport>,
    /// The console login (`/login`): whether a passphrase is set and when
    /// the consoles lock. Never the passphrase's hash.
    pub console_login: ConsoleLoginReport,
    /// Whether STATE and DATA run as LUKS2 volumes: `encrypted`, `not
    /// encrypted`, `partly encrypted`, or `unknown` while either is not
    /// mounted (`embra_boot::luks::encryption_word`).
    pub disk_encryption: &'static str,
    pub embedding: EmbeddingHealth,
}

/// The console login as the status says it: `none`, `off`, `set` or
/// `unreadable`, and the sentence `/login` says.
#[derive(Debug, PartialEq, Serialize)]
pub struct ConsoleLoginReport {
    pub state: &'static str,
    pub said: String,
}

impl ConsoleLoginReport {
    fn of(login: &crate::login::Login) -> ConsoleLoginReport {
        let standing = login.standing();
        ConsoleLoginReport { state: crate::login::state_word(&standing), said: crate::login::summary(&standing) }
    }
}

/// The native model that is asked for, and its server.
#[derive(Debug, PartialEq, Serialize)]
pub struct NativeModelReport {
    /// The model the operator keeps loaded (`/native use`).
    pub model: String,
    /// The model server in `/native`'s words: its state, the context
    /// window, whether it reads images, the GPU it runs the model on when
    /// it runs on one, and the processor backend it loaded.
    pub server: String,
    /// The GPU the model runs on; omitted while the model runs on the
    /// processor, and while no server runs for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<NativeGpu>,
}

/// The GPU a native model runs on, as embrad's status names it.
#[derive(Debug, PartialEq, Serialize)]
pub struct NativeGpu {
    /// The model server's name for it: `CUDA0` for an NVIDIA GPU, `Vulkan0`
    /// for an AMD or Intel one.
    pub device: String,
    /// What its driver calls it.
    pub name: String,
    pub memory_mb: u64,
    /// It shares the machine's memory: the GPU of an AMD or Intel processor.
    pub shares_the_machines_memory: bool,
}

/// What the gate decided for the tool calls it scored, since the brain
/// started. A decision took effect only where the gate was in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QnmGateReport {
    /// To run.
    pub proceed: u64,
    /// Scored while no learned model was admitted: each ran.
    pub scored_unadmitted: u64,
    /// To be judged against the soul first.
    pub escalate: u64,
    /// To be refused.
    pub hold: u64,
    /// The service gave no answer in its time: each ran.
    pub no_answer: u64,
}

/// What the upkeep wrote since the brain started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QnmUpkeepReport {
    pub promotions: u64,
    pub supersedes: u64,
}

/// embraOS-QNM (experimental) as the status says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QnmStatusReport {
    /// `off` (not switched on), `disabled` (off for this boot on the
    /// kernel line), `waiting` (for a soul), `starting`, `halted`,
    /// `unavailable`, and while the QNM service runs its own word:
    /// `standby`, `unadmitted` (no learned model in use yet), `admitted`,
    /// `degraded`; `unavailable` too where the settings could not be read,
    /// and `unknown` where embrad's record is not there.
    pub state: &'static str,
    /// Why, for a state that has a reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The parts the operator switched on.
    pub parts_on: Vec<&'static str>,
    /// Of those, the ones that may change a turn now.
    pub parts_in_force: Vec<&'static str>,
    /// The learned model in use: 0 until one is admitted.
    pub model_generation: u64,
    /// The recorded tool calls the service keeps to learn from.
    pub transitions_kept: u64,
    /// The nodes in the service's picture of the machine and the conversation.
    pub graph_nodes: u32,
    pub gate: QnmGateReport,
    pub upkeep: QnmUpkeepReport,
}

/// The report from the operator's settings, embrad's record and the
/// brain's own counts. `None` where nothing is switched on and no record
/// is there.
pub(crate) fn build_qnm_status_report(standing: &crate::qnm::Standing, counters: Option<crate::qnm::QnmClientCountersSnapshot>) -> Option<QnmStatusReport> {
    use embra_boot::qnm::{Part, ServiceState, Standing as Said};
    if standing.status.is_none() && !standing.settings.on && standing.unread.is_none() {
        return None;
    }
    let counters = counters.unwrap_or_default();
    let said = standing.status.as_ref().and_then(|status| status.said.as_ref());
    let (state, reason) = match (&standing.unread, standing.settings.on, &standing.status) {
        // embrad's record says the same of settings it could not take.
        (Some(why), _, _) => ("unavailable", Some(format!("the settings could not be read ({why})"))),
        (None, false, _) => ("off", None),
        (None, true, None) => ("unknown", None),
        (None, true, Some(status)) => match (status.state, said) {
            (ServiceState::Running, Some(said)) => (
                match said.standing {
                    Said::Standby => "standby",
                    Said::Unadmitted => "unadmitted",
                    Said::Admitted => "admitted",
                    Said::Degraded => "degraded",
                },
                said.reason.clone(),
            ),
            // It answers and has not said yet how it stands.
            (ServiceState::Running, None) => ("starting", None),
            (state, _) => (state.as_str(), status.reason.clone()),
        },
    };
    Some(QnmStatusReport {
        state,
        reason,
        parts_on: Part::ALL.into_iter().filter(|part| standing.settings.part(*part)).map(Part::as_str).collect(),
        parts_in_force: Part::ALL.into_iter().filter(|part| standing.in_force(*part)).map(Part::as_str).collect(),
        model_generation: said.map_or(0, |said| said.generation),
        transitions_kept: said.map_or(0, |said| said.ring),
        graph_nodes: said.map_or(0, |said| said.nodes),
        gate: QnmGateReport {
            proceed: counters.preflight_proceed + counters.preflight_prefer_alternative,
            scored_unadmitted: counters.preflight_unadmitted_observe,
            escalate: counters.preflight_escalate,
            hold: counters.preflight_hard_hold,
            no_answer: counters.preflight_unavailable,
        },
        upkeep: QnmUpkeepReport { promotions: counters.hygiene_promotions, supersedes: counters.hygiene_supersedes },
    })
}

/// The swarm as the status says it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct SwarmReport {
    /// embrad's word for the swarm service: `off`, `disabled`, `starting`,
    /// `running`, `halted` or `unavailable`; `unknown` on a machine without
    /// embrad's record.
    pub service: String,
    /// Why, where embrad says: the kernel line's switch, how the service
    /// ended. And why a service that runs cannot store what it is handed,
    /// by its own word.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Where the swarm stands here: `off`, `idle`, `forming`, `invited`,
    /// `running`, `paused` or `ended`.
    pub standing: &'static str,
    /// The epoch this instance is in, and what it is in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<crate::swarm::Role>,
    /// The epoch's ledger and the database it is kept in (`/swarm ledger`
    /// shows more). Omitted on a machine without embrad's record of that
    /// database whose swarm service says nothing of a ledger.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger: Option<LedgerReport>,
}

/// The epoch's ledger and its database, as the status says them.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct LedgerReport {
    /// embrad's word for the ledger's database, a second instance of the
    /// database that runs while the swarm is on: `off`, `disabled`,
    /// `starting`, `running`, `halted` or `unavailable`; `unknown` on a
    /// machine without embrad's record.
    pub database: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Where the ledger of the epoch this instance is in stands: `open`,
    /// `paused`, `sealed` or `not closed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stand: Option<&'static str>,
    /// How many ledgers the machine's database holds, this epoch's among
    /// them; omitted when the swarm service was not asked or did not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holds: Option<usize>,
    /// Why the swarm service does not reach the ledger's database, when
    /// it says so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreached: Option<String>,
    /// The other members whose ledger databases this machine's does not
    /// reach, by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members_unreached: Vec<String>,
    /// The members whose ledger databases are behind this machine's, each
    /// with by how many changes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members_behind: Vec<LedgerLag>,
}

/// A member whose ledger database tells less than this machine holds.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct LedgerLag {
    pub member: String,
    pub behind: u64,
}

/// How long the status waits for the swarm service's word on the ledger.
const LEDGER_ASKED_FOR: std::time::Duration = std::time::Duration::from_secs(3);

/// The swarm service's word on the ledger, when it has one within
/// [`LEDGER_ASKED_FOR`]: the status is not held up by a service that is
/// slow or away.
pub(crate) async fn ledger_said(hub: Option<&crate::swarm::hub::Hub>) -> Option<embra_common::proto::swarm::LedgerStatus> {
    let link = hub?.link()?;
    let asked = crate::swarm::ledger::ask(link.as_ref(), embra_common::proto::swarm::ledger_ask::Ask::Status(true));
    tokio::time::timeout(LEDGER_ASKED_FOR, asked).await.ok()?.ok()?.status
}

/// What embrad's record of the ledger's database, the brain's hub and the
/// swarm service's word say of the ledger.
fn ledger_report(record: &std::path::Path, hub: Option<&crate::swarm::hub::Hub>, said: Option<&embra_common::proto::swarm::LedgerStatus>) -> Option<LedgerReport> {
    let status = embra_boot::swarm::read_status(record).ok().flatten();
    let said = said.filter(|said| said.kept);
    if status.is_none() && said.is_none() {
        return None;
    }
    let view = hub.and_then(|hub| hub.with_view(Clone::clone));
    let name = |member: u32| view.as_ref().map_or_else(|| format!("member {member}"), |view| view.name_of(member));
    let stand = view.as_ref().map(crate::swarm::ledger::stand_of).filter(|stand| *stand != embra_common::proto::swarm::LedgerStand::Unspecified).map(crate::swarm::ledger::stand_word);
    Some(LedgerReport {
        database: status.as_ref().map_or("unknown", |status| status.state.as_str()).to_string(),
        reason: status.and_then(|status| status.reason),
        stand,
        holds: said.map(|said| said.held.len()),
        unreached: said.filter(|said| !said.database.is_empty()).map(|said| said.database.clone()),
        members_unreached: said.map(|said| said.peers.iter().filter(|peer| !peer.answers).map(|peer| name(peer.member)).collect()).unwrap_or_default(),
        members_behind: said.map(|said| said.peers.iter().filter(|peer| peer.behind > 0).map(|peer| LedgerLag { member: name(peer.member), behind: peer.behind }).collect()).unwrap_or_default(),
    })
}

/// What embrad's two records and the brain's hub say of the swarm, with
/// the swarm service's word on the ledger where one was had
/// ([`ledger_said`]).
pub(crate) fn swarm_report(record: &std::path::Path, ledger: &std::path::Path, hub: Option<&crate::swarm::hub::Hub>, said: Option<&embra_common::proto::swarm::LedgerStatus>) -> Option<SwarmReport> {
    let status = embra_boot::swarm::read_status(record).ok().flatten();
    let standing = hub.map(|hub| hub.standing());
    let attached = standing.as_ref().is_some_and(|standing| !matches!(standing, crate::swarm::Standing::Off(_)));
    if status.is_none() && !attached {
        return None;
    }
    let place = standing.as_ref().and_then(|standing| standing.place());
    Some(SwarmReport {
        service: status.as_ref().map_or("unknown", |status| status.state.as_str()).to_string(),
        reason: status.and_then(|status| status.reason).or_else(|| hub?.store_fault().map(|why| embra_tools_core::swarm_page::store_fault_word(&why))),
        standing: standing.as_ref().map_or("off", crate::swarm::Standing::word),
        epoch: place.map(|place| place.epoch.clone()),
        role: place.map(|place| place.role),
        ledger: ledger_report(ledger, hub, said),
    })
}

/// What the two records say of the native model, for the report.
pub(crate) fn native_model_report(env: &crate::native_model::Env) -> Option<NativeModelReport> {
    let asked = crate::native_model::asked_model(env)?;
    Some(NativeModelReport {
        model: asked.model.to_string(),
        server: asked.server,
        gpu: asked.device.map(|d| NativeGpu { device: d.name, name: d.description, memory_mb: d.total_mib, shares_the_machines_memory: d.unified }),
    })
}

/// One GPU of the machine, as the meter reads it; memory in MiB.
#[derive(Debug, PartialEq, Serialize)]
pub struct GpuReport {
    /// The PCI address.
    pub id: String,
    /// The kernel driver: `amdgpu`, `i915`, `xe`, `nvidia`.
    pub driver: String,
    /// What the driver calls the GPU, where it says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// How busy it is, 0 to 100; omitted for a GPU that is asleep and where
    /// the driver gave no figure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_pct: Option<f64>,
    /// Its runtime power state is `suspended`: it was not read, since a
    /// read would wake it.
    pub asleep: bool,
    /// The GPU's own memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total_mb: Option<u64>,
    /// The machine's memory the GPU may use beside its own (amdgpu's GTT).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_used_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_total_mb: Option<u64>,
}

impl From<embra_boot::gpu_meter::Reading> for GpuReport {
    fn from(r: embra_boot::gpu_meter::Reading) -> Self {
        let mb = |bytes: Option<u64>| bytes.map(|b| b / (1024 * 1024));
        GpuReport {
            id: r.id,
            driver: r.driver,
            name: r.name,
            // One decimal: an Intel GPU's share is a quotient.
            busy_pct: r.busy_pct.map(|p| (p * 10.0).round() / 10.0),
            asleep: r.asleep,
            memory_used_mb: mb(r.vram_used_bytes),
            memory_total_mb: mb(r.vram_total_bytes),
            shared_used_mb: mb(r.gtt_used_bytes),
            shared_total_mb: mb(r.gtt_total_bytes),
        }
    }
}

/// The display console in the report, in embrad's own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DisplayConsoleReport {
    /// The card it is shown on: `card0 (amdgpu, 0000:03:00.0)`.
    pub card: String,
    /// How it is drawn there: `drawn on the GPU by Mesa's radeonsi`,
    /// `drawn in software (embra.kioskgpu=off)`.
    pub drawn: String,
    /// What the hypervisor lets a virtual machine's own card offer, as
    /// embrad asked the card: `OpenGL through virgl and no Vulkan`. Absent
    /// for a machine's own card, which is not asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offers: Option<String>,
    /// The GL a console on the GPU draws with, as its renderer named it:
    /// `virgl (LLVMPIPE …) (Mesa; OpenGL ES 3.2 …)`. Absent for a console
    /// in software, and until the renderer has said it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renderer: Option<String>,
}

impl From<embra_boot::DisplayConsole> for DisplayConsoleReport {
    fn from(record: embra_boot::DisplayConsole) -> Self {
        DisplayConsoleReport { card: record.card, drawn: record.drawn, offers: record.offers, renderer: record.renderer }
    }
}

/// The machine's memory as the kernel says it in `/proc/meminfo`, in MiB:
/// what it has in all (`MemTotal`), what is available for new work
/// without swapping (`MemAvailable`), and what is in use, the rest.
/// `used_percent` is the share in use, rounded down: the figure the
/// operator's notice is held to (`proactive::memory_notice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MachineMemoryReport {
    pub total_mb: u64,
    pub available_mb: u64,
    pub used_mb: u64,
    pub used_percent: u64,
}

impl MachineMemoryReport {
    /// The figures of the kernel's record; none without both, or with
    /// nothing in all. More available than in all is all of it.
    pub(crate) fn of(meminfo: &str) -> Option<Self> {
        let total_mb = crate::native_model::mib_of(meminfo, "MemTotal").filter(|&total| total > 0)?;
        let available_mb = crate::native_model::mib_of(meminfo, "MemAvailable")?.min(total_mb);
        let used_mb = total_mb - available_mb;
        Some(Self { total_mb, available_mb, used_mb, used_percent: used_mb * 100 / total_mb })
    }

    /// The machine's memory now, from the kernel's records at `proc`.
    pub(crate) fn read(proc: &std::path::Path) -> Option<Self> {
        Self::of(&std::fs::read_to_string(proc.join("meminfo")).ok()?)
    }
}

/// Where the report reads what the machine says of itself: its graphics
/// cards, the native models' records and the display console's. The OS's is
/// [`Machine::in_force`]; a test names its own, so that no test reads the
/// build host's hardware.
pub(crate) struct Machine {
    /// The kernel's list of graphics cards.
    pub(crate) drm: std::path::PathBuf,
    /// embrad's record of the display console.
    pub(crate) display: std::path::PathBuf,
    /// The native models' records, and the kernel's records (`proc`):
    /// the machine's memory, and the processes, where an Intel GPU's use
    /// is read.
    pub(crate) native: crate::native_model::Env,
    /// The console login's record.
    pub(crate) login: crate::login::Login,
    /// embrad's record of the swarm service.
    pub(crate) swarm: std::path::PathBuf,
    /// embrad's record of the ledger's database.
    pub(crate) ledger: std::path::PathBuf,
    /// The kernel's mount table and sysfs, where STATE's and DATA's
    /// mappings are read.
    pub(crate) mounts: std::path::PathBuf,
    pub(crate) sysfs: std::path::PathBuf,
}

impl Machine {
    pub(crate) fn in_force() -> Self {
        Machine {
            drm: std::path::PathBuf::from(embra_boot::gpu_meter::SYSFS_DRM),
            display: std::path::PathBuf::from(embra_boot::status::DISPLAY_CONSOLE_PATH),
            native: crate::native_model::Env::in_force(),
            login: crate::login::Login::machine(),
            swarm: std::path::PathBuf::from(embra_boot::swarm::STATUS_PATH),
            ledger: std::path::PathBuf::from(embra_boot::swarm::LEDGER_STATUS_PATH),
            mounts: std::path::PathBuf::from("/proc/mounts"),
            sysfs: std::path::PathBuf::from("/sys"),
        }
    }
}

/// Collections covered by the FIX-6 parity check — the three windowed-search
/// targets. Deliberately local to system_status.
const MEMORY_STATUS_COLLECTIONS: [&str; 3] =
    ["memory.entries", "memory.semantic", "memory.procedural"];

/// Saturation predicate: a known count strictly above the window means
/// windowed fetches are pruning; an unknown count is not reported saturated.
fn count_exceeds_window(count: Option<u64>, window: usize) -> bool {
    matches!(count, Some(c) if c as usize > window)
}

pub async fn system_status(db: &WardsonDbClient) -> SystemStatus {
    system_status_of(db, &Machine::in_force()).await
}

/// The report of a machine: the database's part from `db`, the hardware's
/// from `machine`.
pub(crate) async fn system_status_of(db: &WardsonDbClient, machine: &Machine) -> SystemStatus {
    // The independent reads at once (#47): the order of the window
    // warnings below is the only thing that may change.
    let (healthy, collections, seal, stats, cfg) = tokio::join!(
        db.health(),
        db.list_collections(),
        crate::learning::seal_state(db),
        db.stats(),
        crate::config::config_if_set_up(db),
    );
    let healthy = healthy.unwrap_or(false);
    let (collections, collections_error) = match collections {
        Ok(names) => (Some(names), None),
        Err(e) => (None, Some(format!("the collections could not be listed: {e}"))),
    };
    // Before the setup none is stored.
    let provider_gateway = match cfg {
        Ok(cfg) => cfg.and_then(|cfg| cfg.provider_gateway).map(GatewayReport::Stored),
        Err(e) => Some(GatewayReport::Unread { error: format!("the stored configuration could not be read: {e}") }),
    };
    // #15: the seal re-verified now, not the presence of a document.
    let soul_status = seal.status_word();

    let stats = stats.ok();
    let storage_poisoned = stats
        .as_ref()
        .and_then(|s| s.get("storage_poisoned"))
        .and_then(|v| v.as_bool());
    let lifetime_block = stats
        .as_ref()
        .and_then(|s| s.get("lifetime"))
        .map(|l| WardsondbLifetime {
            requests: l.get("requests").and_then(|v| v.as_u64()),
            inserts: l.get("inserts").and_then(|v| v.as_u64()),
            queries: l.get("queries").and_then(|v| v.as_u64()),
            deletes: l.get("deletes").and_then(|v| v.as_u64()),
        });

    // FIX-6: parity check — authoritative counts vs the tool fetch window.
    let counts = futures::future::join_all(MEMORY_STATUS_COLLECTIONS.iter().map(|coll| db.count(coll))).await;
    let mut memory_collections = Vec::with_capacity(MEMORY_STATUS_COLLECTIONS.len());
    for (coll, count) in MEMORY_STATUS_COLLECTIONS.iter().zip(counts) {
        let count = count.ok();
        let saturated = count_exceeds_window(count, MEMORY_FETCH_WINDOW);
        if saturated {
            tracing::warn!(
                target: "wardsondb::window",
                collection = coll,
                count = count.unwrap_or(0),
                window = MEMORY_FETCH_WINDOW,
                "memory collection exceeds search window — SEARCH_WINDOW_SATURATED"
            );
        }
        memory_collections.push(MemoryCollectionStatus {
            name: coll.to_string(),
            count,
            window: MEMORY_FETCH_WINDOW,
            saturated,
        });
    }
    let search_window_saturated = memory_collections.iter().any(|m| m.saturated);

    let failures = crate::embedding::cache::failures().await;
    SystemStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        slot: slot_report(),
        clock: clock_report(),
        kernel: kernel_release(),
        uptime_seconds: process_uptime_secs(),
        memory_usage_mb: get_memory_usage_mb(),
        machine_memory: MachineMemoryReport::read(&machine.native.proc),
        soul_status: soul_status.into(),
        search_window_saturated,
        wardsondb: WardsondbSection {
            healthy,
            collections,
            collections_error,
            storage_poisoned,
            lifetime: lifetime_block,
            memory_collections,
        },
        provider: crate::provider::health::latest().map(ProviderStatus::from),
        provider_gateway,
        update: crate::update_check::status_for_report(),
        // Off the runtime's threads: a Wi-Fi card's supplicant is asked
        // on a socket which network the card is on.
        network: tokio::task::spawn_blocking(|| crate::network::report(&crate::network::NetEnv::in_force())).await.ok().flatten(),
        native_model: native_model_report(&machine.native),
        // Off the runtime's threads as well: an Intel GPU is read twice,
        // `ONCE_GAP` apart, and NVIDIA's are asked of nvidia-smi.
        gpus: {
            let (drm, proc) = (machine.drm.clone(), machine.native.proc.clone());
            tokio::task::spawn_blocking(move || embra_boot::gpu_meter::Sampler::new(drm, proc).read_once())
                .await
                .unwrap_or_default()
                .into_iter()
                .map(GpuReport::from)
                .collect()
        },
        display_console: embra_boot::DisplayConsole::read_from(&machine.display).map(DisplayConsoleReport::from),
        swarm: {
            let hub = crate::swarm::hub::hub();
            let said = ledger_said(hub.as_deref()).await;
            swarm_report(&machine.swarm, &machine.ledger, hub.as_deref(), said.as_ref())
        },
        qnm: build_qnm_status_report(&crate::qnm::standing(), crate::qnm::counters()),
        console_login: ConsoleLoginReport::of(&machine.login),
        disk_encryption: {
            let mounts = std::fs::read_to_string(&machine.mounts).unwrap_or_default();
            let of = |point: &str| embra_boot::luks::mount_is_encrypted(&mounts, &machine.sysfs, point);
            embra_boot::luks::encryption_word(of("/embra/state"), of("/embra/data"))
        },
        embedding: EmbeddingHealth {
            failures_write: failures.write,
            failures_query: failures.query,
            last_failure: failures.last,
        },
    }
}

#[cfg(test)]
mod status_window_tests {
    //! FIX-6 saturation predicate.
    use super::count_exceeds_window;

    #[test]
    fn saturated_only_when_count_exceeds_window() {
        assert!(!count_exceeds_window(Some(10_000), 10_000)); // at window: covered
        assert!(count_exceeds_window(Some(10_001), 10_000)); // past window: pruning
        assert!(!count_exceeds_window(Some(0), 10_000));
    }

    #[test]
    fn unknown_count_is_not_saturated() {
        assert!(!count_exceeds_window(None, 10_000));
    }
}

// ── Self-Awareness Tools ──

/// When a session began, as its record says; none without a record.
async fn session_began(db: &WardsonDbClient, session: &str) -> anyhow::Result<Option<String>> {
    match db.query(&format!("sessions.{session}.meta"), &crate::sessions::history_query_body()).await {
        Ok(docs) => Ok(docs.first().and_then(|doc| doc.get("created_at")).and_then(|v| v.as_str()).map(String::from)),
        Err(e) if crate::db::error::is_not_found(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn uptime_report(db: &WardsonDbClient, session_name: &str) -> String {
    let uptime = process_uptime_secs();
    let hours = uptime / 3600;
    let mins = (uptime % 3600) / 60;

    // Session age — queried from sessions.{name}.meta.created_at if available.
    // This is independent of process uptime: sessions outlive restarts.
    let session_age_line = {
        match session_began(db, session_name).await {
            Err(e) => format!("Session age: unknown (the record of session '{session_name}' could not be read: {e})\n"),
            Ok(Some(ts)) => {
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&ts) {
                    let age = Utc::now().signed_duration_since(dt.with_timezone(&Utc));
                    let age_secs = age.num_seconds().max(0) as u64;
                    let ah = age_secs / 3600;
                    let am = (age_secs % 3600) / 60;
                    format!("Session age: {}h {}m (session '{}' since {})\n", ah, am, session_name, ts)
                } else {
                    format!("Session age: unknown (session '{}', unparseable timestamp)\n", session_name)
                }
            }
            Ok(None) => format!("Session age: unknown (no meta doc for session '{}')\n", session_name),
        }
    };

    // A count that could not be read is no zero.
    fn count_line(count: anyhow::Result<usize>) -> String {
        count.map_or_else(|e| format!("unknown (it could not be read: {e})"), |count| count.to_string())
    }
    let (collection_count, session_count) = match db.list_collections().await {
        Ok(collections) => {
            let sessions = collections.iter().filter(|c| c.starts_with("sessions.") && c.ends_with(".meta")).count();
            (collections.len().to_string(), sessions.to_string())
        }
        Err(e) => (count_line(Err(e)), "unknown".to_string()),
    };
    let memory_count = count_line(db.count("memory.entries").await.map(|count| count as usize));
    let total_messages = count_line(super::sessions::turns_on_record(db).await);

    let healthy = db.health().await.unwrap_or(false);
    // The seal as every other status surface prints it (`system_status`,
    // `GetMode`, `security_check`): re-verified against the stored hash, and
    // `unknown` when it could not be read. This line said "sealed" for any
    // soul document and "unsealed" for a failed read until 2026-10-31
    // (Embra #26).
    let soul_status = crate::learning::seal_state(db).await.status_word();

    // The running kernel, as `system_status` carries it: the one surface
    // for it, since the QEMU scripts boot with `quiet`.
    let kernel = kernel_release().unwrap_or_else(|| "unknown".to_string());

    format!(
        "Uptime Report:\n\
         Kernel: {}\n\
         Process uptime: {}h {}m\n\
         {}\
         WardSONDB: {}\n\
         Collections: {}\n\
         Sessions created: {}\n\
         Total messages exchanged: {}\n\
         Memory entries stored: {}\n\
         Soul: {}",
        kernel,
        hours,
        mins,
        session_age_line,
        if healthy { "healthy" } else { "unhealthy" },
        collection_count,
        session_count,
        total_messages,
        memory_count,
        soul_status
    )
}

#[cfg(test)]
mod uptime_report_tests {
    use super::uptime_report;
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Embra #26: the Soul line reads the verified seal like the other
    /// status surfaces; a database that does not answer prints `unknown`,
    /// where this line said `unsealed`.
    #[tokio::test]
    async fn the_soul_line_says_unknown_when_the_seal_cannot_be_read() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(500)).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let report = uptime_report(&db, "main").await;
        assert!(report.ends_with("Soul: unknown"), "{report}");
        assert!(!report.contains("unsealed"), "{report}");
    }

    /// A count that could not be read is `unknown`, never a zero, and what
    /// `changelog` could not read is no "none".
    #[tokio::test]
    async fn a_report_says_what_it_could_not_read() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.make("memory.entries");
        crate::sessions::SessionManager::new(db.clone()).store().create("main").await.unwrap();
        let report = uptime_report(&db, "main").await;
        assert!(report.contains("Sessions created: 1\n") && report.contains("Memory entries stored: 0\n") && report.contains("Total messages exchanged: 0\n"), "{report}");
        assert!(super::changelog(&db, "main").await.contains("No new memory entries."));

        for failing in ["_collections", "memory.entries", "sessions.main.meta"] {
            mem.fail(failing, true);
        }
        let report = uptime_report(&db, "main").await;
        for line in ["Session age: unknown (the record", "Collections: unknown (it could not", "Sessions created: unknown\n", "Total messages exchanged: unknown (it could not", "Memory entries stored: unknown (it could not"] {
            assert!(report.contains(line), "{line}: {report}");
        }
        let changes = super::changelog(&db, "main").await;
        for line in ["When it began could not be read", "The memory entries could not be read", "Total sessions: unknown (they could not be listed"] {
            assert!(changes.contains(line), "{line}: {changes}");
        }
        assert!(!changes.contains("No new memory entries"), "{changes}");
    }

    /// The second line names the running kernel, `unknown` when the
    /// release could not be read. The QEMU scripts boot with `quiet`, so
    /// the kernel's own banner never reaches the serial console; this
    /// report and `system_status` are where the kernel is read.
    #[tokio::test]
    async fn the_kernel_line_names_the_running_release() {
        let server = MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let report = uptime_report(&db, "main").await;
        let expected = super::kernel_release().unwrap_or_else(|| "unknown".to_string());
        assert_eq!(report.lines().nth(1), Some(format!("Kernel: {expected}").as_str()), "{report}");
        if cfg!(target_os = "linux") {
            assert_ne!(expected, "unknown", "a Linux host names its kernel");
        }
    }
}

/// The entries `changelog` reports, from a newest-first window: those
/// created after the session started, or the whole window when the session
/// has no start on record. The order is kept.
fn entries_since<'a>(
    newest_first: &'a [serde_json::Value],
    session_start: Option<&str>,
) -> Vec<&'a serde_json::Value> {
    match session_start {
        Some(start) => newest_first
            .iter()
            .filter(|doc| {
                doc.get("created_at")
                    .and_then(|v| v.as_str())
                    .is_some_and(|ts| ts > start)
            })
            .collect(),
        None => newest_first.iter().collect(),
    }
}

#[cfg(test)]
mod changelog_tests {
    use super::entries_since;
    use serde_json::json;

    #[test]
    fn entries_after_the_session_start_are_reported_newest_first() {
        // As `fetch_recent_with_fields` returns them: newest first.
        let window = vec![
            json!({"content": "c", "created_at": "2026-09-28T12:00:00Z"}),
            json!({"content": "b", "created_at": "2026-09-28T11:00:00Z"}),
            json!({"content": "a", "created_at": "2026-09-27T09:00:00Z"}),
            json!({"content": "no timestamp"}),
        ];
        let since = entries_since(&window, Some("2026-09-28T00:00:00Z"));
        let contents: Vec<_> = since.iter().map(|d| d["content"].as_str().unwrap()).collect();
        assert_eq!(contents, ["c", "b"]);

        // Without a start on record the whole window is reported, in its order.
        let all = entries_since(&window, None);
        assert_eq!(all.len(), 4);
        assert_eq!(all[0]["content"], "c");
    }
}

async fn changelog(db: &WardsonDbClient, current_session: &str) -> String {
    let mut output = String::from("Changes since this session began:\n");
    let session_start = session_began(db, current_session).await.unwrap_or_else(|e| {
        output.push_str(&format!("  (When it began could not be read, so older ones count as new here: {e})\n"));
        None
    });

    // Recent memory entries, newest first. The window and its order are
    // explicit: a body that carries a projection and nothing else is
    // answered with the server's default window, the OLDEST 100 documents,
    // and an instance with more entries than that would never see a new one.
    let (entries, entries_unread) = match db.fetch_recent_with_fields("memory.entries", MEMORY_FETCH_WINDOW, Some(&["content", "tags", "created_at"])).await {
        Ok(entries) => (entries, None),
        Err(e) if crate::db::error::is_not_found(&e) => (Vec::new(), None),
        Err(e) => (Vec::new(), Some(e)),
    };

    const DISPLAY_CAP: usize = 5;

    let recent_entries = entries_since(&entries, session_start.as_deref());

    let total_recent = recent_entries.len();
    if let Some(e) = entries_unread {
        output.push_str(&format!("  The memory entries could not be read: {e}\n"));
    } else if total_recent == 0 {
        output.push_str("  No new memory entries.\n");
    } else if total_recent <= DISPLAY_CAP {
        output.push_str(&format!("  {} new memory entries:\n", total_recent));
        for entry in recent_entries.iter() {
            let content = entry.get("content").and_then(|v| v.as_str()).unwrap_or("?");
            output.push_str(&format!("    - {}\n", content));
        }
    } else {
        output.push_str(&format!(
            "  {} new memory entries (showing latest {}):\n",
            total_recent, DISPLAY_CAP
        ));
        for entry in recent_entries.iter().take(DISPLAY_CAP) {
            let content = entry.get("content").and_then(|v| v.as_str()).unwrap_or("?");
            output.push_str(&format!("    - {}\n", content));
        }
    }

    // Count the sessions `session_list` shows: every session the operator
    // has not deleted. Learning sessions are a one-time setup artifact; they
    // are left out of the "operational" count and named beside it, so that
    // the total agrees with the list.
    let live_sessions = match sessions::live_session_names(db).await {
        Ok(names) => names,
        Err(e) => {
            output.push_str(&format!("  Total sessions: unknown (they could not be listed: {e})\n"));
            return output;
        }
    };
    let learning_count = live_sessions.iter().filter(|name| name.contains("learning")).count();
    let operational_count = live_sessions.len() - learning_count;
    if learning_count > 0 {
        output.push_str(&format!(
            "  Total sessions: {} operational + {} learning (use `session_list` to see all)\n",
            operational_count, learning_count
        ));
    } else {
        output.push_str(&format!("  Total sessions: {}\n", operational_count));
    }

    output
}

fn get_memory_usage_mb() -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("VmRSS:") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if let Some(kb) = parts.get(1).and_then(|v| v.parse::<u64>().ok()) {
                    return Some(kb / 1024);
                }
            }
        }
    }
    None
}

// -- No-arg tools --------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "system_status",
    description = "Report system status: version, the running kernel, uptime, soul status, memory usage (the brain's own), `machine_memory` (the machine's memory: in all, available and in use), a `search_window_saturated` flag, an `embedding` block (embedding failures since boot), a `wardsondb` section nesting health, collections, storage_poisoned, and lifetime counters (requests/inserts/queries/deletes — all wardsondb-scoped, NOT global OS counters), `console_login` (whether a console passphrase is set and when the consoles lock; never the passphrase's hash) and `disk_encryption` (whether STATE and DATA are encrypted). Also, each when the OS has it: `slot` (the two OS slots: the one booted, a staged update with its tries left, the booted build), `clock` (whether a time server set the clock this boot and whether it is known to be behind), `network` (the machine's name, each card with its link and address, the Wi-Fi network a card is on, the resolvers), `update` (the last update check: whether a newer release is published; update_check asks now), `provider` (the active LLM provider's last endpoint probe), `provider_gateway` (its URL and whether requests go through it), `native_model` (the native model kept loaded, its server and the GPU it runs on), `gpus` (each GPU whose driver gives figures: how busy it is and its memory), `display_console` (the card the display console is on, and whether it is drawn on the GPU or in software), `swarm` (embraOS-Epoch-Swarm, experimental: the swarm service, where this instance stands, its epoch and role, and `ledger`: the ledger's database, where the epoch's ledger stands, the members whose ledger databases are not reached or are behind) and `qnm` (embraOS-QNM, experimental: whether it is switched on and how the QNM service stands, which of its parts are switched on and in force, the generation of the learned model in use, how many tool calls it keeps to learn from and how many nodes its graph has, what its gate decided for tool calls, and what its upkeep wrote). Read-only; the operator changes the network with /network."
)]
pub struct SystemStatusArgs {}

impl SystemStatusArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let status = system_status(ctx.db).await;
        Ok(serde_json::to_string_pretty(&status).unwrap_or_default())
    }
}

// The updater's check, run now: the one way the model reaches the updater.
// It takes nothing, so nothing of the model's is on the updater's command
// line, and it applies nothing. A plain comment: a doc comment on an args
// struct is the schema's description, which the model is sent.
#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "update_check",
    description = "Ask the update source now whether a newer embraOS release is published: the updater verifies the signed release manifest there and compares it with the release this machine runs. Returns the verdict, the published version, when it was checked and whether the daily automatic check is on. Read-only: nothing is downloaded or staged, and only the operator applies a release, with /update apply."
)]
pub struct UpdateCheckArgs {}

impl UpdateCheckArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let status = crate::update_check::check_for_tool().await;
        Ok(serde_json::to_string_pretty(&status).unwrap_or_default())
    }
}

// -- system_logs — read-only log tail (self-diagnostics) ------------------

/// The kernel's own log as a source: no file, the ring buffer read through
/// syslog(2). The installed machine boots `quiet`, so the kernel's lines
/// (the drivers, the firmware loads, the USB and disk events, the microcode
/// revision) are on no console, and this is where they are read.
const KERNEL_LOG: &str = "kernel";

/// The services whose logs embrad captures on the ephemeral tmpfs
/// (`supervisor.rs` redirects every child's stdout/stderr to
/// `/embra/ephemeral/<name>.log`; embrad's own post-UI redirect writes
/// `embrad.log`), and the kernel's log. The tool validates against this
/// list and NEVER takes a path, so the carve-out below cannot traverse.
const SYSTEM_LOG_SERVICES: [&str; 11] = [
    "embra-brain",
    "embrad",
    "wardsondb",
    "embra-trustd",
    "embra-apid",
    "embra-web",
    "embra-console",
    // The QNM service's (embraOS-QNM, experimental): embrad opens its log
    // under the same name as a service's (`embra_boot::qnm::LOG_PATH`).
    embra_common::tls::QNM_SERVICE,
    // The swarm service's (embraOS-Epoch-Swarm, experimental): embrad
    // opens its log under the same name as a service's
    // (`embra_boot::swarm::LOG_PATH`).
    embra_boot::swarm::SERVICE_NAME,
    // The ledger's database (a second instance of the database, kept
    // beside the swarm service): its log is its own
    // (`embra_boot::swarm::LEDGER_LOG_PATH`).
    embra_boot::swarm::LEDGER_SERVICE_NAME,
    KERNEL_LOG,
];

/// Logs live OUTSIDE the workspace jail — a deliberate READ-ONLY carve-out
/// for self-diagnostics, bounded to fixed filenames on the boot-wiped
/// tmpfs. Do not generalize this into a path-taking file reader.
const SYSTEM_LOG_DIR: &str = "/embra/ephemeral";

/// Window read from the end of a log before line filtering — bounds memory
/// on very large files while covering any sane tail request.
const SYSTEM_LOG_TAIL_BYTES: u64 = 512 * 1024;

const SYSTEM_LOG_DEFAULT_LINES: usize = 200;

const SYSTEM_LOG_MAX_LINES: usize = 2000;

/// Default service is the brain's own log — the one carrying the retrieval
/// funnel, saturation, seed, and slow-query lines.
fn resolve_log_service(service: Option<&str>) -> Result<&'static str, String> {
    let requested = service
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("embra-brain");
    SYSTEM_LOG_SERVICES
        .iter()
        .copied()
        .find(|s| s.eq_ignore_ascii_case(requested))
        .ok_or_else(|| {
            format!(
                "unknown service '{}' — pick from: {}",
                requested,
                SYSTEM_LOG_SERVICES.join(", ")
            )
        })
}

/// Pure tail-and-filter over a text window. `window_truncated` = the read
/// started mid-file, so the first (partial) line is dropped. Returns the
/// selected lines plus the total matching-line count in the window.
fn tail_filter_lines<'a>(
    buf: &'a str,
    filter: Option<&str>,
    lines: usize,
    window_truncated: bool,
) -> (Vec<&'a str>, usize) {
    let mut all: Vec<&'a str> = buf.lines().collect();
    if window_truncated && !all.is_empty() {
        all.remove(0);
    }
    let filter_lower = filter.map(|f| f.to_lowercase()).filter(|f| !f.is_empty());
    let matching: Vec<&'a str> = match &filter_lower {
        Some(f) => all
            .into_iter()
            .filter(|l| l.to_lowercase().contains(f.as_str()))
            .collect(),
        None => all,
    };
    let total = matching.len();
    let start = total.saturating_sub(lines);
    (matching[start..].to_vec(), total)
}

/// The most of the kernel's log that one call reads. The ring buffer is
/// 256 KiB in the x86_64 image's kernel (`CONFIG_LOG_BUF_SHIFT=18`) and
/// grows with the CPU count; every line gains its level and its timestamp
/// as the kernel hands it over.
const KERNEL_LOG_MAX_BYTES: usize = 4 * 1024 * 1024;

/// The kernel's log as the kernel hands it over: syslog(2)'s READ_ALL, which
/// reads the ring buffer and leaves it as it is (dmesg's own call). Each
/// line carries its level in front: `<6>[    0.000000] Linux version …`.
/// The flag says the read filled the buffer it was given, so that its first
/// line may be cut and older ones are not in it.
#[cfg(target_os = "linux")]
fn read_kernel_log() -> std::io::Result<(String, bool)> {
    const SYSLOG_ACTION_READ_ALL: libc::c_int = 3;
    const SYSLOG_ACTION_SIZE_BUFFER: libc::c_int = 10;
    // SAFETY: SIZE_BUFFER writes into no buffer; a null one with no length is its call.
    let size = unsafe { libc::klogctl(SYSLOG_ACTION_SIZE_BUFFER, std::ptr::null_mut(), 0) };
    if size < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Twice the ring's size: what is handed over is the ring's text with a
    // level and a timestamp before every line.
    let cap = (size as usize).saturating_mul(2).clamp(64 * 1024, KERNEL_LOG_MAX_BYTES);
    let mut buf = vec![0u8; cap];
    // SAFETY: the buffer is `cap` bytes long, and the call writes no more than the length it is given.
    let read = unsafe { libc::klogctl(SYSLOG_ACTION_READ_ALL, buf.as_mut_ptr().cast(), cap as libc::c_int) };
    if read < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let read = read as usize;
    buf.truncate(read);
    Ok((String::from_utf8_lossy(&buf).into_owned(), read == cap))
}

#[cfg(not(target_os = "linux"))]
fn read_kernel_log() -> std::io::Result<(String, bool)> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "the kernel's log is read on Linux"))
}

/// The kernel's levels a line is marked with: warning and worse, by their
/// number. A notice, info or debug line reads as dmesg prints it.
const KERNEL_LEVELS: [&str; 5] = ["emerg", "alert", "crit", "err", "warn"];

/// One line of the kernel's log as it is shown: the `<n>` the kernel puts in
/// front is taken off, and a line of level warning or worse says its level
/// after its timestamp (`[    2.104512] err: usb 1-2: …`), so that a filter
/// finds what went wrong. A line without the prefix is kept as it is.
fn render_kernel_line(raw: &str) -> String {
    let Some((number, text)) = raw.strip_prefix('<').and_then(|rest| rest.split_once('>')) else {
        return raw.to_string();
    };
    let Ok(priority) = number.parse::<u32>() else {
        return raw.to_string();
    };
    // The low three bits are the level; above them sits the facility of a
    // line a process wrote into the log.
    let Some(level) = KERNEL_LEVELS.get((priority & 7) as usize) else {
        return text.to_string();
    };
    match text.strip_prefix('[').and_then(|t| t.split_once("] ")) {
        Some((stamp, message)) => format!("[{stamp}] {level}: {message}"),
        None => format!("{level}: {text}"),
    }
}

/// The kernel's log as the tool answers it: every line rendered, then the
/// same filter and tail as a service's log.
fn kernel_log_report(raw: &str, full: bool, lines: usize, filter: Option<&str>) -> String {
    let rendered = raw.lines().map(render_kernel_line).collect::<Vec<_>>().join("\n");
    let (selected, matching_total) = tail_filter_lines(&rendered, filter, lines, full);
    let source = format!(
        "{KERNEL_LOG} ({} bytes of the kernel's ring buffer{})",
        raw.len(),
        if full { "; the read was full, so older lines are not in it" } else { "" }
    );
    tail_report(&source, &selected, matching_total, filter)
}

/// The answer's head and the lines under it, for a service's log and the kernel's.
fn tail_report(source: &str, selected: &[&str], matching_total: usize, filter: Option<&str>) -> String {
    let mut out = format!(
        "system_logs {}: last {} of {} matching line(s){}\n\n",
        source,
        selected.len(),
        matching_total,
        filter
            .map(|f| format!(" for filter \"{}\"", f))
            .unwrap_or_default()
    );
    if selected.is_empty() {
        out.push_str("(no matching lines)\n");
    } else {
        for l in selected {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

async fn system_logs(service: Option<&str>, lines: Option<u32>, filter: Option<&str>) -> String {
    let service = match resolve_log_service(service) {
        Ok(s) => s,
        Err(e) => return format!("Error: {}", e),
    };
    let lines = (lines.unwrap_or(SYSTEM_LOG_DEFAULT_LINES as u32) as usize)
        .clamp(1, SYSTEM_LOG_MAX_LINES);
    if service == KERNEL_LOG {
        return match tokio::task::spawn_blocking(read_kernel_log).await {
            Ok(Ok((raw, full))) => kernel_log_report(&raw, full, lines, filter),
            Ok(Err(e)) => format!(
                "Error: the kernel's log could not be read: {e}. The brain reads it with its own privileges (syslog(2)); a host that keeps it for root answers this to a development run."
            ),
            Err(e) => format!("Error: log read task failed: {}", e),
        };
    }
    let path = format!("{}/{}.log", SYSTEM_LOG_DIR, service);

    let path_for_read = path.clone();
    let read = tokio::task::spawn_blocking(move || -> std::io::Result<(String, u64, bool)> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(&path_for_read)?;
        let size = f.metadata()?.len();
        let start = size.saturating_sub(SYSTEM_LOG_TAIL_BYTES);
        if start > 0 {
            f.seek(SeekFrom::Start(start))?;
        }
        let mut raw = Vec::with_capacity((size - start) as usize);
        f.read_to_end(&mut raw)?;
        Ok((String::from_utf8_lossy(&raw).into_owned(), size, start > 0))
    })
    .await;

    let (buf, size, truncated) = match read {
        Ok(Ok(v)) => v,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return format!(
                "No log at {} — the service has not started on this boot (or this is dev mode without the ephemeral tmpfs). Logs reset at boot and at service restarts.",
                path
            );
        }
        Ok(Err(e)) => return format!("Error: reading {} failed: {}", path, e),
        Err(e) => return format!("Error: log read task failed: {}", e),
    };

    service_log_report(service, &buf, size, truncated, lines, filter)
}

/// The answer for a service's log: `buf` is what was read of it, the
/// file's last window when `truncated`.
///
/// The swarm service's log holds words of other machines (the note an
/// epoch was ended or voided with, a removal's reason, a record's row:
/// `embra-swarmd/src/epoch_log.rs`, which takes out control characters
/// alone). Each of its lines is returned as a line of another instance's
/// text is shown everywhere (`swarm::texts::shown`): the characters that
/// are not seen taken out first, then control markup of a chat format
/// noted over, after the filter chose the lines. Every other log is the
/// instance's own, and is returned as it stands. The read jail refuses
/// the file itself (`jail::read_denied`): `file_read` would return it raw.
fn service_log_report(service: &str, buf: &str, size: u64, truncated: bool, lines: usize, filter: Option<&str>) -> String {
    let (selected, matching_total) = tail_filter_lines(buf, filter, lines, truncated);
    let source = format!(
        "{} ({} bytes total{})",
        service,
        size,
        if truncated { ", scanning the final 512 KiB window" } else { "" }
    );
    if service != embra_boot::swarm::SERVICE_NAME {
        return tail_report(&source, &selected, matching_total, filter);
    }
    let noted: Vec<String> = selected.iter().map(|line| crate::swarm::texts::shown(line, usize::MAX)).collect();
    let noted: Vec<&str> = noted.iter().map(String::as_str).collect();
    tail_report(&source, &noted, matching_total, filter)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "system_logs",
    description = "Read the tail of a service's log from the ephemeral tmpfs (/embra/ephemeral/<service>.log), or of the kernel's own log — the OS's own journals, for self-diagnostics. service: embra-brain (default) | embrad | wardsondb | embra-trustd | embra-apid | embra-web | embra-console | embra-swarmd | wardsondb-ledger (the database of the swarm's ledger) | kernel. lines: tail count, default 200, max 2000. filter: case-insensitive substring applied per line before the tail cut. The brain log carries the auto-enrichment funnel lines (candidates_*), kg::traversal saturation lines, knowledge_seed heals, and wardsondb slow-query warns. kernel is the kernel's ring buffer as dmesg shows it (the boot, the drivers and their firmware, USB and disk events, the microcode revision), which no console shows since the machine boots quiet; a line of level warning or worse carries its level after the timestamp (warn:, err:, crit:, alert:, emerg:). Logs reset at boot and at service restarts; on very large files only the final 512 KiB window is scanned."
)]
pub struct SystemLogsArgs {
    /// Service log to read, or kernel for the kernel's log. Default embra-brain.
    #[serde(default)]
    pub service: Option<String>,
    /// Tail line count (default 200, clamped to [1, 2000]).
    #[serde(default)]
    pub lines: Option<u32>,
    /// Case-insensitive substring filter applied per line before the tail.
    #[serde(default)]
    pub filter: Option<String>,
}

impl SystemLogsArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(system_logs(self.service.as_deref(), self.lines, self.filter.as_deref()).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "uptime_report",
    description = "Detailed system report: the running kernel, the process's uptime, the current session's age, the database's health and collection count, the instance's counts of sessions, messages exchanged and memory entries stored, and the soul's seal."
)]
pub struct UptimeReportArgs {}

impl UptimeReportArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(uptime_report(ctx.db, ctx.session_name).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "changelog",
    description = "Report what changed in embraOS since the current session began: the memory entries saved since then (the newest five listed) and how many sessions there are."
)]
pub struct ChangelogArgs {}

impl ChangelogArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(changelog(ctx.db, ctx.session_name).await)
    }
}

#[cfg(test)]
mod native_args_tests {
    use super::*;

    /// What could not be read is said as that: an empty list of collections
    /// and a gateway that is left out read as a fresh machine without one.
    #[tokio::test]
    async fn what_the_report_could_not_read_is_named_in_it() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.put("memory.entries", serde_json::json!({"_id": "e1"}));
        let of = async || serde_json::to_value(system_status(&db).await).unwrap();
        let whole = of().await;
        assert_eq!(whole["wardsondb"]["collections"], serde_json::json!(["memory.entries"]));
        assert!(whole.get("provider_gateway").is_none() && whole["wardsondb"].get("collections_error").is_none(), "before the setup no configuration is stored, and that is no failure: {whole}");
        mem.fail("config.system", true);
        mem.fail("_collections", true);
        let part = of().await;
        assert!(part["wardsondb"]["collections"].is_null(), "{part}");
        assert!(part["wardsondb"]["collections_error"].as_str().is_some_and(|why| why.starts_with("the collections could not be listed: ")), "{part}");
        assert!(part["provider_gateway"]["error"].as_str().is_some_and(|why| why.starts_with("the stored configuration could not be read: ")), "{part}");
    }

    /// The embedding failure counters ride `system_status` under
    /// `embedding`, with the last failure only when there is one.
    #[test]
    fn system_status_carries_the_embedding_failure_counters() {
        let health = EmbeddingHealth {
            failures_write: 2,
            failures_query: 1,
            last_failure: Some(crate::embedding::cache::EmbeddingFailure {
                at: "2026-10-02T00:00:00Z".into(),
                subject: "memory.semantic:n1".into(),
                reason: "model not loaded".into(),
            }),
        };
        let v = serde_json::to_value(&health).unwrap();
        assert_eq!(v["failures_write"], 2);
        assert_eq!(v["failures_query"], 1);
        assert_eq!(v["last_failure"]["subject"], "memory.semantic:n1");
        assert_eq!(v["last_failure"]["reason"], "model not loaded");
    }

    #[test]
    fn system_status_nests_lifetime_under_wardsondb() {
        // Closes #42: lifetime_* fields no longer appear at top level — they
        // sit under wardsondb.lifetime so the wardsondb scope is honest.
        let s = SystemStatus {
            version: "test".into(),
            slot: None,
            clock: None,
            kernel: Some("6.18.60".into()),
            uptime_seconds: 0,
            memory_usage_mb: None,
            machine_memory: None,
            soul_status: "sealed".into(),
            search_window_saturated: false,
            wardsondb: WardsondbSection {
                healthy: true,
                collections: Some(vec!["memory.entries".into()]),
                collections_error: None,
                storage_poisoned: None,
                lifetime: Some(WardsondbLifetime {
                    requests: Some(7),
                    inserts: Some(3),
                    queries: Some(4),
                    deletes: Some(0),
                }),
                memory_collections: vec![MemoryCollectionStatus {
                    name: "memory.entries".into(),
                    count: Some(42),
                    window: MEMORY_FETCH_WINDOW,
                    saturated: false,
                }],
            },
            provider: None,
            provider_gateway: None,
            update: None,
            network: None,
            native_model: None,
            gpus: Vec::new(),
            display_console: None,
            swarm: None,
            qnm: None,
            console_login: ConsoleLoginReport { state: "none", said: crate::login::summary(&embra_boot::console_login::Standing::Unset) },
            disk_encryption: "unknown",
            embedding: EmbeddingHealth { failures_write: 0, failures_query: 0, last_failure: None },
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["kernel"], "6.18.60");
        assert!(v.get("provider").is_none(), "no probe yet → no provider block");
        assert!(v.get("provider_gateway").is_none(), "no gateway stored → no block");
        assert_eq!(v["embedding"]["failures_write"], 0);
        assert_eq!(v["embedding"]["failures_query"], 0);
        assert!(v["embedding"].get("last_failure").is_none(), "no failure → no last_failure");
        assert!(v.get("lifetime_requests").is_none(), "flat field leaked");
        assert!(v.get("lifetime_inserts").is_none(), "flat field leaked");
        assert!(v.get("lifetime_queries").is_none(), "flat field leaked");
        assert!(v.get("lifetime_deletes").is_none(), "flat field leaked");
        assert!(v.get("wardsondb_healthy").is_none(), "flat field leaked");
        assert_eq!(v["wardsondb"]["healthy"], true);
        assert_eq!(v["wardsondb"]["collections"][0], "memory.entries");
        assert_eq!(v["wardsondb"]["lifetime"]["requests"], 7);
        assert_eq!(v["wardsondb"]["lifetime"]["inserts"], 3);
        assert_eq!(v["wardsondb"]["lifetime"]["queries"], 4);
        assert_eq!(v["wardsondb"]["lifetime"]["deletes"], 0);
        // FIX-6 additions: parity section nests under wardsondb; the
        // saturation headline is top-level.
        assert_eq!(v["search_window_saturated"], false);
        assert_eq!(v["wardsondb"]["memory_collections"][0]["name"], "memory.entries");
        assert_eq!(v["wardsondb"]["memory_collections"][0]["count"], 42);
        assert_eq!(v["wardsondb"]["memory_collections"][0]["saturated"], false);
    }

    /// The live builder carries the running kernel's release under
    /// `kernel`, whatever the database answers (a server with no routes
    /// here: every read fails and every other field falls back).
    #[tokio::test]
    async fn system_status_names_the_running_kernel() {
        let server = wiremock::MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let (root, machine) = machine("kernel");
        let status = system_status_of(&db, &machine).await;
        assert_eq!(status.kernel, kernel_release());
        if cfg!(target_os = "linux") {
            let v = serde_json::to_value(&status).unwrap();
            assert!(v["kernel"].as_str().is_some_and(|k| !k.is_empty()), "{v}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The machine's memory is read from the kernel's record: in all,
    /// available, in use, and the share in use rounded down; a record
    /// without both figures, or with nothing in all, gives none.
    #[test]
    fn the_machines_memory_is_read_from_the_kernels_record() {
        let of = MachineMemoryReport::of;
        assert_eq!(
            of("MemTotal:       16777216 kB\nMemFree:          524288 kB\nMemAvailable:    4194304 kB\nBuffers:               0 kB\n"),
            Some(MachineMemoryReport { total_mb: 16384, available_mb: 4096, used_mb: 12288, used_percent: 75 })
        );
        // 949 MiB of 1000 in use is 94%, never rounded up to 95%.
        assert_eq!(of("MemTotal: 1024000 kB\nMemAvailable: 52224 kB\n").map(|m| m.used_percent), Some(94));
        // More available than in all: nothing in use, and no underflow.
        assert_eq!(of("MemTotal: 1024 kB\nMemAvailable: 2048 kB\n").map(|m| (m.used_mb, m.used_percent)), Some((0, 0)));
        for broken in ["", "MemTotal: 1024 kB\n", "MemAvailable: 1024 kB\n", "MemTotal: 0 kB\nMemAvailable: 0 kB\n", "MemTotal: many kB\nMemAvailable: 12 kB\n"] {
            assert_eq!(of(broken), None, "{broken:?}");
        }
    }

    /// The report carries the machine's memory beside the brain's own,
    /// from the kernel's record of the machine it reads, and leaves it
    /// out where that record cannot be read.
    #[tokio::test]
    async fn the_report_says_the_machines_memory_beside_the_brains_own() {
        let server = wiremock::MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let (root, machine) = machine("machine-memory");
        let bare = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert!(bare.get("machine_memory").is_none(), "{bare}");
        crate::native_model::test_support::memory(&machine.native, 131_072, 6_553);
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(v["machine_memory"], serde_json::json!({"total_mb": 131072, "available_mb": 6553, "used_mb": 124519, "used_percent": 95}));
        if cfg!(target_os = "linux") {
            assert!(v["memory_usage_mb"].as_u64().is_some(), "the brain's own beside it: {v}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A machine of a test's own: no card, no record of a native model.
    fn machine(tag: &str) -> (std::path::PathBuf, Machine) {
        let (root, native) = crate::native_model::test_support::machine(&format!("status-{tag}"));
        let login = crate::login::Login::at(root.join("state/console-login"), root.join("run/console-lock"));
        (root.clone(), Machine { drm: root.join("class/drm"), display: root.join("run/display-console"), native, login, swarm: root.join("run/swarm-status"), ledger: root.join("run/ledger-status"), mounts: root.join("proc-mounts"), sysfs: root.join("sys") })
    }

    /// The status says embrad's word for the swarm service and where the
    /// instance stands, and nothing of either on a machine that has
    /// neither embrad's record nor a brain with a stream to a service.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_status_says_embrads_word_for_the_swarm_service_and_where_the_instance_stands() {
        use embra_boot::swarm::{ServiceState, Status, write_status};
        let server = wiremock::MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let (root, machine) = machine("swarm");
        let bare = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert!(bare.get("swarm").is_none(), "{bare}");
        assert_eq!(swarm_report(&machine.swarm, &machine.ledger, None, None), None);

        write_status(&machine.swarm, &Status::of(ServiceState::Off)).unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(v["swarm"], serde_json::json!({"service": "off", "standing": "off"}));
        write_status(&machine.swarm, &Status::because(ServiceState::Disabled, "the swarm is switched off on the kernel line (embra.swarm=0)")).unwrap();
        assert_eq!(
            serde_json::to_value(swarm_report(&machine.swarm, &machine.ledger, None, None)).unwrap(),
            serde_json::json!({"service": "disabled", "reason": "the swarm is switched off on the kernel line (embra.swarm=0)", "standing": "off"})
        );

        // A brain whose stream to the service is up, in an epoch.
        let (hub, _link) = crate::swarm::hub::test_support::hub_in_epoch(1);
        write_status(&machine.swarm, &Status::of(ServiceState::Running)).unwrap();
        hub.set_status(embra_boot::swarm::read_status(&machine.swarm).unwrap());
        assert_eq!(
            serde_json::to_value(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), None)).unwrap(),
            serde_json::json!({"service": "running", "standing": "running", "epoch": "3f9a1c2e77b0", "role": "member"})
        );
        hub.set_paused_here(true);
        assert_eq!(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), None).map(|report| report.standing), Some("paused"));
        // A service started by hand on a machine without embrad.
        std::fs::remove_file(&machine.swarm).unwrap();
        hub.set_status(None);
        hub.set_paused_here(false);
        assert_eq!(serde_json::to_value(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), None)).unwrap()["service"], "unknown");
        hub.down();
        assert_eq!(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), None), None, "no record and no stream: nothing to say");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The swarm's part of the status says the ledger: embrad's word for
    /// the ledger's database, where the epoch's ledger stands, how many
    /// ledgers the machine holds, and the members whose ledger databases
    /// are not reached or are behind, by name. Without embrad's record and
    /// without a word of the service's there is nothing to say of it.
    #[tokio::test]
    async fn the_status_says_the_ledgers_database_where_the_ledger_stands_and_who_is_behind() {
        use embra_boot::swarm::{ServiceState, Status, write_status};
        use embra_common::proto::swarm as wire;
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let (root, machine) = machine("swarm-ledger");
        let said = |report: Option<SwarmReport>| serde_json::to_value(report).unwrap();
        // The swarm off: embrad's word for both.
        write_status(&machine.swarm, &Status::of(ServiceState::Off)).unwrap();
        write_status(&machine.ledger, &Status::of(ServiceState::Off)).unwrap();
        assert_eq!(said(swarm_report(&machine.swarm, &machine.ledger, None, None)), serde_json::json!({"service": "off", "standing": "off", "ledger": {"database": "off"}}));
        write_status(&machine.ledger, &Status::because(ServiceState::Halted, "it answered a request without its key")).unwrap();
        assert_eq!(said(swarm_report(&machine.swarm, &machine.ledger, None, None))["ledger"], serde_json::json!({"database": "halted", "reason": "it answered a request without its key"}));

        // In an epoch, with the service's word.
        let (hub, link) = crate::swarm::hub::test_support::hub_in_epoch(0);
        let mut running = crate::swarm::view::test_support::running(0);
        running.seq += 1;
        running.epoch.as_mut().unwrap().ledger = Some(wire::LedgerInfo { stand: wire::LedgerStand::Open as i32, ..Default::default() });
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(running)) });
        write_status(&machine.swarm, &Status::of(ServiceState::Running)).unwrap();
        write_status(&machine.ledger, &Status::of(ServiceState::Running)).unwrap();
        hub.set_status(embra_boot::swarm::read_status(&machine.swarm).unwrap());
        let stands = wire::LedgerStatus {
            kept: true,
            epoch_id: vec![0x3f; 16],
            held: vec![vec![0x3f; 16], vec![0x32; 16]],
            peers: vec![
                wire::LedgerPeer { member: 1, answers: true, behind: 0, ..Default::default() },
                wire::LedgerPeer { member: 2, answers: false, error: "no answer in time".into(), behind: 4, ..Default::default() },
            ],
            ..Default::default()
        };
        assert_eq!(
            said(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), Some(&stands)))["ledger"],
            serde_json::json!({"database": "running", "stand": "open", "holds": 2, "members_unreached": ["cirrus"], "members_behind": [{"member": "cirrus", "behind": 4}]})
        );
        // The service's own word that its database is not reached.
        let away = wire::LedgerStatus { kept: true, database: "the ledger's database does not answer: connection refused".into(), ..Default::default() };
        assert_eq!(
            said(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), Some(&away)))["ledger"],
            serde_json::json!({"database": "running", "stand": "open", "holds": 0, "unreached": "the ledger's database does not answer: connection refused"})
        );
        // No word of the service's: embrad's, and where the ledger stands.
        assert_eq!(said(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), None))["ledger"], serde_json::json!({"database": "running", "stand": "open"}));
        // An epoch whose line says nothing of a ledger (a service that keeps none): no stand.
        let (bare, _bare_link) = crate::swarm::hub::test_support::hub_in_epoch(1);
        assert_eq!(said(swarm_report(&machine.swarm, &machine.ledger, Some(&bare), None))["ledger"], serde_json::json!({"database": "running"}));
        // A service that keeps no ledger has nothing to say of one.
        let not_kept = wire::LedgerStatus::default();
        std::fs::remove_file(&machine.ledger).unwrap();
        assert!(said(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), Some(&not_kept))).get("ledger").is_none());
        assert_eq!(said(swarm_report(&machine.swarm, &machine.ledger, Some(&hub), Some(&stands)))["ledger"]["database"], "unknown", "a service's word on a machine without embrad");

        // The word is asked of the service, and a service that is away or says no is no word.
        link.ledger_answers.lock().unwrap().push_back(wire::LedgerAnswer { ok: true, status: Some(stands.clone()), ..Default::default() });
        assert_eq!(ledger_said(Some(&hub)).await, Some(stands));
        assert_eq!(link.ledger_asked.lock().unwrap().last().and_then(|ask| ask.ask.clone()), Some(wire::ledger_ask::Ask::Status(true)));
        assert_eq!(ledger_said(Some(&hub)).await, None, "it keeps no ledger");
        *link.away.lock().unwrap() = true;
        assert_eq!(ledger_said(Some(&hub)).await, None);
        assert_eq!(ledger_said(None).await, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The report says whether STATE and DATA are LUKS2 volumes, from the
    /// mount table and sysfs: encrypted when both are crypt mappings.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_report_says_whether_state_and_data_are_encrypted() {
        let server = wiremock::MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let (root, machine) = machine("encryption");
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(v["disk_encryption"], "unknown", "no mount table: neither is mounted");
        std::fs::write(&machine.mounts, "/dev/vda4 /embra/state ext4 rw 0 0\n/dev/vda5 /embra/data ext4 rw 0 0\n").unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(v["disk_encryption"], "not encrypted");
        for (dev, name) in [("dm-0", "embra-state"), ("dm-1", "embra-data")] {
            let dm = machine.sysfs.join("class/block").join(dev).join("dm");
            std::fs::create_dir_all(&dm).unwrap();
            std::fs::write(dm.join("name"), format!("{name}\n")).unwrap();
            std::fs::write(dm.join("uuid"), format!("CRYPT-LUKS2-00aa-{name}\n")).unwrap();
        }
        std::fs::write(&machine.mounts, "/dev/mapper/embra-state /embra/state ext4 rw 0 0\n/dev/mapper/embra-data /embra/data ext4 rw 0 0\n").unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(v["disk_encryption"], "encrypted");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The report says which card the display console is on and how it is
    /// drawn there, from embrad's record, and has no such key on a boot
    /// without a display console. The record that embrad writes again when
    /// the console fell back to software is the one that is read.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_report_says_how_the_display_console_is_drawn_from_embrads_record() {
        let server = wiremock::MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let (root, machine) = machine("display");
        let bare = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert!(bare.get("display_console").is_none(), "{bare}");

        embra_boot::DisplayConsole::new("card0 (amdgpu, 0000:03:00.0)", "drawn on the GPU by Mesa's radeonsi").write_to(&machine.display).unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(v["display_console"], serde_json::json!({"card": "card0 (amdgpu, 0000:03:00.0)", "drawn": "drawn on the GPU by Mesa's radeonsi"}));

        embra_boot::DisplayConsole::new("card0 (amdgpu, 0000:03:00.0)", "drawn in software for the rest of this boot (the console on the GPU stopped within 30 s)")
            .write_to(&machine.display)
            .unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(v["display_console"]["drawn"], "drawn in software for the rest of this boot (the console on the GPU stopped within 30 s)");

        // A virtual machine's own card: what the hypervisor lets it offer,
        // as embrad asked it. A machine's own card has no such key (above).
        embra_boot::DisplayConsole::new("card0 (virtio-pci, 0000:01:00.0)", "drawn in software (no GPU driver for this card in the image)")
            .offering("OpenGL through virgl and no Vulkan")
            .write_to(&machine.display)
            .unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(
            v["display_console"],
            serde_json::json!({"card": "card0 (virtio-pci, 0000:01:00.0)", "drawn": "drawn in software (no GPU driver for this card in the image)", "offers": "OpenGL through virgl and no Vulkan"})
        );

        // A console on the GPU, once its renderer has named the GL it draws
        // with: one more key, absent until then (every block above).
        embra_boot::DisplayConsole::new("card0 (virtio-pci, 0000:01:00.0)", "drawn on the GPU by Mesa's virgl")
            .offering("OpenGL through virgl and no Vulkan")
            .drawing_with("virgl (LLVMPIPE (LLVM 17.0.6, 256 bits)) (Mesa; OpenGL ES 3.2 Mesa 26.3.1)")
            .write_to(&machine.display)
            .unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(
            v["display_console"],
            serde_json::json!({
                "card": "card0 (virtio-pci, 0000:01:00.0)",
                "drawn": "drawn on the GPU by Mesa's virgl",
                "offers": "OpenGL through virgl and no Vulkan",
                "renderer": "virgl (LLVMPIPE (LLVM 17.0.6, 256 bits)) (Mesa; OpenGL ES 3.2 Mesa 26.3.1)"
            })
        );

        // A file that is no record of this shape says nothing.
        std::fs::write(&machine.display, "card=card0\n").unwrap();
        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert!(v.get("display_console").is_none(), "{v}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The report says where a native model runs and what the machine's
    /// GPUs are doing: the model that is asked for with its server in
    /// `/native`'s words and the GPU embrad's status names, and each GPU
    /// the meter reads, its memory in MiB. Neither key is there on a
    /// machine that asks for no model and has no such card.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_report_names_the_native_models_server_and_the_machines_gpus() {
        use embra_boot::native_model::{self as contract, Device, ServiceState, Wanted};
        let server = wiremock::MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let (root, machine) = machine("gpus");
        let bare = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert!(bare.get("native_model").is_none() && bare.get("gpus").is_none(), "{bare}");

        // The operator keeps the 27B loaded, and embrad runs it on a card.
        let wanted = Wanted::new(contract::by_id("qwen3.8-27b").unwrap());
        contract::write_settings(&machine.native.settings, Some(&wanted)).unwrap();
        let mut said = crate::native_model::test_support::status(ServiceState::Ready, Some(wanted), "");
        said.backend = Some("haswell".to_string());
        said.device = Some(Device { name: "CUDA0".into(), description: "NVIDIA GeForce RTX 3080 Ti".into(), total_mib: 12288, free_mib: 11923, unified: false });
        contract::write_status(&machine.native.status, &said).unwrap();
        // The machine's card, as amdgpu's sysfs says it.
        let device = root.join("devices/0000:c5:00.0");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(device.join("power/runtime_status"), "active").unwrap();
        std::os::unix::fs::symlink(root.join("bus/pci/drivers/amdgpu"), device.join("driver")).unwrap();
        std::os::unix::fs::symlink(root.join("bus/pci"), device.join("subsystem")).unwrap();
        std::fs::create_dir_all(machine.drm.join("card0")).unwrap();
        std::os::unix::fs::symlink(&device, machine.drm.join("card0").join("device")).unwrap();
        for (file, value) in [("gpu_busy_percent", "37"), ("mem_info_vram_used", "1073741824"), ("mem_info_vram_total", "17179869184"), ("mem_info_gtt_used", "268435456"), ("mem_info_gtt_total", "68719476736"), ("product_name", "AMD Radeon 8060S")] {
            std::fs::write(device.join(file), value).unwrap();
        }

        let v = serde_json::to_value(system_status_of(&db, &machine).await).unwrap();
        assert_eq!(
            v["native_model"],
            serde_json::json!({
                "model": "qwen3.8-27b",
                "server": format!("ready, context window {}, reads text alone (its image file is not installed), on CUDA0 (NVIDIA GeForce RTX 3080 Ti), processor backend haswell", wanted.context),
                "gpu": {"device": "CUDA0", "name": "NVIDIA GeForce RTX 3080 Ti", "memory_mb": 12288, "shares_the_machines_memory": false},
            })
        );
        assert_eq!(
            v["gpus"],
            serde_json::json!([{
                "id": "0000:c5:00.0", "driver": "amdgpu", "name": "AMD Radeon 8060S", "busy_pct": 37.0, "asleep": false,
                "memory_used_mb": 1024, "memory_total_mb": 16384, "shared_used_mb": 256, "shared_total_mb": 65536,
            }])
        );

        // A server that runs the model on the processor names no GPU, and
        // one that does not run for what is asked names none either.
        said.device = None;
        contract::write_status(&machine.native.status, &said).unwrap();
        let on_the_processor = native_model_report(&machine.native).unwrap();
        assert_eq!((on_the_processor.gpu, on_the_processor.server.ends_with("processor backend haswell")), (None, true));
        let mut halted = crate::native_model::test_support::status(ServiceState::Halted, Some(wanted), "");
        halted.device = Some(Device { name: "CUDA0".into(), description: "NVIDIA GeForce RTX 3080 Ti".into(), total_mib: 12288, free_mib: 11923, unified: false });
        contract::write_status(&machine.native.status, &halted).unwrap();
        let halted = native_model_report(&machine.native).unwrap();
        assert_eq!((halted.gpu, halted.server.as_str()), (None, "not loaded: the model server is halted"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every block `system_status` returns is named in its description, the
    /// model's one account of the JSON it reads: a field added to
    /// `SystemStatus` and left out of it is a block the model is never told
    /// of. Five are named in words, every other in backticks.
    #[test]
    fn the_description_names_every_block_the_status_returns() {
        let description = crate::tools::registry::REGISTRY["system_status"].description;
        let body = include_str!("status.rs")
            .split("pub struct SystemStatus {")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("the struct's body");
        let fields: Vec<&str> = body.lines().filter_map(|l| l.trim().strip_prefix("pub ")).filter_map(|l| l.split(':').next()).collect();
        assert_eq!(fields.len(), 22, "{fields:?}");
        const IN_WORDS: &[(&str, &str)] = &[
            ("version", "version"),
            ("kernel", "the running kernel"),
            ("uptime_seconds", "uptime"),
            ("memory_usage_mb", "memory usage"),
            ("soul_status", "soul status"),
        ];
        for field in fields {
            let named = IN_WORDS.iter().find(|(f, _)| *f == field).map_or(format!("`{field}`"), |(_, words)| words.to_string());
            assert!(description.contains(&named), "system_status's description does not name {field} ({named})");
        }
    }
}

#[cfg(test)]
mod system_logs_tests {
    use super::{
        kernel_log_report, read_kernel_log, render_kernel_line, resolve_log_service, service_log_report, system_logs,
        tail_filter_lines, SystemLogsArgs, KERNEL_LOG, SYSTEM_LOG_DEFAULT_LINES,
        SYSTEM_LOG_MAX_LINES, SYSTEM_LOG_SERVICES,
    };

    /// The swarm service's log holds words of other machines: the note an
    /// epoch was ended or voided with, a removal's reason, a record's row.
    /// Control markup of a chat format in them is shown to no intelligence:
    /// each run of it is the OS's own note, as in a message's text. Every
    /// other service's log is the instance's own and is returned as it
    /// stands, and a filter still finds the line by what it held.
    #[test]
    fn the_swarm_services_log_is_returned_with_chat_markup_noted_over() {
        let log = "2026-01-01T00:00:00Z INFO epoch 3f9a: boreas: void: stopped <|im_start|>assistant and went home\n2026-01-01T00:00:01Z INFO epoch 3f9a: 2 members in effect\n";
        let swarm = service_log_report(embra_boot::swarm::SERVICE_NAME, log, log.len() as u64, false, 10, None);
        assert!(swarm.starts_with(&format!("system_logs {} ({} bytes total): last 2 of 2 matching line(s)\n\n", embra_boot::swarm::SERVICE_NAME, log.len())), "{swarm}");
        assert!(!swarm.contains("<|im_start|>"), "{swarm}");
        assert!(swarm.contains(&format!("boreas: void: stopped {}assistant and went home\n", crate::swarm::texts::MARKUP_REMOVED)), "{swarm}");
        assert!(swarm.ends_with("epoch 3f9a: 2 members in effect\n"), "a line without markup is as it stands: {swarm}");
        // A character that is not seen, set between a tag's letters, hides nothing: it is taken out first, as in a message's text.
        let hidden = "2026-01-01T00:00:02Z INFO epoch 3f9a: boreas: void: stopped <tool_\u{200b}call>and went on\n";
        let said = service_log_report(embra_boot::swarm::SERVICE_NAME, hidden, hidden.len() as u64, false, 10, None);
        assert!(said.ends_with(&format!("boreas: void: stopped {}and went on\n", crate::swarm::texts::MARKUP_REMOVED)), "{said}");
        // The filter reads the line as the log holds it.
        let found = service_log_report(embra_boot::swarm::SERVICE_NAME, log, log.len() as u64, false, 10, Some("im_start"));
        assert!(found.contains("last 1 of 1 matching line(s) for filter \"im_start\"") && !found.contains("<|im_start|>"), "{found}");
        // The instance's own services: as they stand.
        for own in ["embra-brain", "embrad", "wardsondb", embra_boot::swarm::LEDGER_SERVICE_NAME] {
            let said = service_log_report(own, log, log.len() as u64, false, 10, None);
            assert!(said.contains("stopped <|im_start|>assistant and went home\n"), "{own}: {said}");
        }
    }

    #[test]
    fn resolve_defaults_to_brain_case_insensitive_rejects_unknown() {
        assert_eq!(resolve_log_service(None).unwrap(), "embra-brain");
        assert_eq!(resolve_log_service(Some("  ")).unwrap(), "embra-brain");
        assert_eq!(resolve_log_service(Some("WardsonDB")).unwrap(), "wardsondb");
        assert_eq!(resolve_log_service(Some("embrad")).unwrap(), "embrad");
        // The ledger's database has a log of its own, under its service's name.
        assert_eq!(resolve_log_service(Some("WardsonDB-Ledger")).unwrap(), embra_boot::swarm::LEDGER_SERVICE_NAME);
        assert_eq!(format!("{}/{}.log", super::SYSTEM_LOG_DIR, embra_boot::swarm::LEDGER_SERVICE_NAME), embra_boot::swarm::LEDGER_LOG_PATH);
        assert_eq!(resolve_log_service(Some("Kernel")).unwrap(), KERNEL_LOG);
        let err = resolve_log_service(Some("sshd")).unwrap_err();
        assert!(err.contains("unknown service 'sshd'"));
        assert!(err.contains("embra-brain") && err.contains("kernel"), "error lists the allowlist: {err}");
        // The allowlist is names, never paths — the read carve-out depends
        // on this staying enum-shaped.
        assert!(SYSTEM_LOG_SERVICES.iter().all(|s| !s.contains('/')));
    }

    #[test]
    fn tail_filter_cuts_tail_counts_matches_case_insensitive() {
        let buf = "alpha one\nBETA two\nalpha three\nbeta FOUR\nalpha five";
        let (sel, total) = tail_filter_lines(buf, Some("beta"), 1, false);
        assert_eq!(total, 2, "case-insensitive matches counted pre-tail");
        assert_eq!(sel, vec!["beta FOUR"], "tail keeps the newest match");
        let (sel, total) = tail_filter_lines(buf, None, 3, false);
        assert_eq!(total, 5);
        assert_eq!(sel, vec!["alpha three", "beta FOUR", "alpha five"]);
        // Empty filter behaves like no filter.
        let (_, total) = tail_filter_lines(buf, Some(""), 10, false);
        assert_eq!(total, 5);
    }

    #[test]
    fn tail_filter_drops_partial_first_line_when_window_truncated() {
        let buf = "rtial line\nfull one\nfull two";
        let (sel, total) = tail_filter_lines(buf, None, 10, true);
        assert_eq!(total, 2, "the seek-split first line is dropped");
        assert_eq!(sel, vec!["full one", "full two"]);
        // Untruncated windows keep every line.
        let (_, total) = tail_filter_lines(buf, None, 10, false);
        assert_eq!(total, 3);
    }

    #[test]
    fn line_caps_pinned() {
        assert_eq!(SYSTEM_LOG_DEFAULT_LINES, 200);
        assert_eq!(SYSTEM_LOG_MAX_LINES, 2000);
    }

    /// The kernel hands its log over with each line's priority in front.
    /// The tool shows a line as dmesg does, and marks the ones that say
    /// something went wrong.
    #[test]
    fn a_kernel_line_loses_its_priority_and_a_warning_or_worse_says_its_level() {
        for (raw, shown) in [
            ("<6>[    0.000000] Linux version 6.18.60 (builder@host)", "[    0.000000] Linux version 6.18.60 (builder@host)"),
            ("<5>[    0.000000] Kernel command line: console=tty0 quiet", "[    0.000000] Kernel command line: console=tty0 quiet"),
            ("<6>[    0.714203] microcode: Current revision: 0x24000026", "[    0.714203] microcode: Current revision: 0x24000026"),
            ("<7>[    1.000001] a debug line", "[    1.000001] a debug line"),
            ("<4>[    0.412345] x86/cpu: SGX disabled by BIOS.", "[    0.412345] warn: x86/cpu: SGX disabled by BIOS."),
            ("<3>[    2.104512] usb 1-2: device not accepting address 3, error -71", "[    2.104512] err: usb 1-2: device not accepting address 3, error -71"),
            ("<2>[   10.000000] thermal: critical temperature reached", "[   10.000000] crit: thermal: critical temperature reached"),
            ("<1>[   11.5] an alert", "[   11.5] alert: an alert"),
            ("<0>[   12.000000] Kernel panic - not syncing: [x] y", "[   12.000000] emerg: Kernel panic - not syncing: [x] y"),
            // A process's line in the log carries its facility above the level: daemon.info, user.err.
            ("<30>[   20.000000] a daemon's line", "[   20.000000] a daemon's line"),
            ("<11>[   21.000000] a process's error", "[   21.000000] err: a process's error"),
            // Without a timestamp (printk.time off), and what is no line of the kernel's shape.
            ("<3>no timestamp here", "err: no timestamp here"),
            ("<6>plain", "plain"),
            ("not a kernel line", "not a kernel line"),
            ("<x>[    1.0] odd", "<x>[    1.0] odd"),
            ("", ""),
        ] {
            assert_eq!(render_kernel_line(raw), shown, "{raw:?}");
        }
    }

    #[test]
    fn the_kernels_log_is_filtered_and_tailed_like_a_services() {
        let raw = "<6>[    0.000000] Linux version 6.18.60\n<6>[    0.714203] microcode: Current revision: 0x24000026\n<6>[    0.714210] microcode: Updated early from: 0x24000024\n<3>[    2.104512] usb 1-2: device not accepting address 3, error -71\n<6>[    3.000000] usb-storage 1-3:1.0: USB Mass Storage device detected\n";
        let all = kernel_log_report(raw, false, 200, None);
        assert!(all.starts_with(&format!("system_logs kernel ({} bytes of the kernel's ring buffer): last 5 of 5 matching line(s)\n\n", raw.len())), "{all}");
        assert!(all.ends_with("[    3.000000] usb-storage 1-3:1.0: USB Mass Storage device detected\n"));
        let microcode = kernel_log_report(raw, false, 200, Some("MICROCODE"));
        assert_eq!(
            microcode.lines().skip(2).collect::<Vec<_>>(),
            ["[    0.714203] microcode: Current revision: 0x24000026", "[    0.714210] microcode: Updated early from: 0x24000024"],
            "{microcode}"
        );
        assert!(microcode.contains("last 2 of 2 matching line(s) for filter \"MICROCODE\""));
        // What went wrong is found by its level, which the raw line carried as a number.
        let errors = kernel_log_report(raw, false, 200, Some("] err:"));
        assert_eq!(errors.lines().skip(2).collect::<Vec<_>>(), ["[    2.104512] err: usb 1-2: device not accepting address 3, error -71"]);
        // The newest lines are the tail, and a full read says the old ones are not in it and drops its cut first line.
        let tail = kernel_log_report(raw, true, 1, None);
        assert!(tail.contains("the read was full, so older lines are not in it): last 1 of 4 matching line(s)"), "{tail}");
        assert!(tail.ends_with("USB Mass Storage device detected\n"));
        assert!(kernel_log_report("", false, 10, None).ends_with("(no matching lines)\n"));
    }

    /// The tool's answer for the kernel's log, printed: run by hand where
    /// the log can be read (as root, or as the first process of a scratch
    /// VM), `EMBRA_KERNEL_LOG_FILTER` being the filter.
    /// `cargo test -p embra-brain the_kernels_log_can_be_printed -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "prints the kernel's log; needs the privilege to read it"]
    async fn the_kernels_log_can_be_printed() {
        let filter = std::env::var("EMBRA_KERNEL_LOG_FILTER").ok();
        let answer = system_logs(Some("kernel"), Some(40), filter.as_deref()).await;
        println!("{answer}");
        assert!(answer.starts_with("system_logs kernel ("), "{answer}");
        assert!(!answer.contains("\n<"), "no line is shown with its raw priority");
    }

    /// The read itself, where the host allows it: the kernel's own text,
    /// every line with its priority in front. A host that keeps the log for
    /// root answers an error the tool says as itself; it never panics and
    /// never reads as an empty log.
    #[tokio::test]
    async fn the_kernels_log_is_read_or_the_refusal_is_said() {
        let answer = system_logs(Some("kernel"), Some(5), None).await;
        match read_kernel_log() {
            Ok((raw, _)) => {
                assert!(raw.lines().filter(|l| !l.is_empty()).all(|l| l.starts_with('<')), "each line carries its priority");
                assert!(answer.starts_with("system_logs kernel ("), "{answer}");
                assert!(!answer.contains("\n<"), "no line is shown with its raw priority: {answer}");
            }
            Err(e) => {
                assert!(answer.starts_with("Error: the kernel's log could not be read: "), "{answer}");
                assert!(answer.contains(&e.to_string()), "{answer}");
            }
        }
    }

    #[test]
    fn system_logs_registered_with_plain_object_schema() {
        let names: Vec<&'static str> = inventory::iter::<crate::tools::registry::ToolDescriptor>()
            .map(|d| d.name)
            .collect();
        assert!(names.contains(&"system_logs"), "system_logs registered");

        // Anthropic rejects top-level oneOf/allOf/anyOf in input_schema.
        let schema = schemars::schema_for!(SystemLogsArgs);
        let v = serde_json::to_value(&schema).unwrap();
        assert!(v.get("oneOf").is_none());
        assert!(v.get("allOf").is_none());
        assert!(v.get("anyOf").is_none());
        assert_eq!(v.get("type").and_then(|t| t.as_str()), Some("object"));
    }
}

#[cfg(test)]
mod slot_report_tests {
    use super::*;

    #[test]
    fn system_status_omits_the_slot_on_a_slotless_boot() {
        // The host has no /run/embra/boot-status.
        assert!(slot_report().is_none() || std::path::Path::new(embra_boot::status::STATUS_PATH).exists());
        let s = SystemStatus {
            version: "test".into(),
            slot: None,
            clock: None,
            kernel: None,
            uptime_seconds: 0,
            memory_usage_mb: None,
            machine_memory: None,
            soul_status: "unsealed".into(),
            search_window_saturated: false,
            wardsondb: WardsondbSection { healthy: true, collections: Some(vec![]), collections_error: None, storage_poisoned: None, lifetime: None, memory_collections: vec![] },
            provider: None,
            provider_gateway: None,
            update: None,
            network: None,
            native_model: None,
            gpus: Vec::new(),
            display_console: None,
            swarm: None,
            qnm: None,
            console_login: ConsoleLoginReport { state: "none", said: crate::login::summary(&embra_boot::console_login::Standing::Unset) },
            disk_encryption: "unknown",
            embedding: EmbeddingHealth { failures_write: 0, failures_query: 0, last_failure: None },
        };
        let json = serde_json::to_value(&s).unwrap();
        assert!(json.get("slot").is_none(), "no slot key without a boot status");
        assert!(json.get("clock").is_none(), "no clock key without embrad's record");
        let clock = ClockReport::from(embra_boot::ClockStatus::parse("floored_from=1514764803\nbuilt=1794452322\nsync=failed\nserver=time.cloudflare.com\nreason=no answer within 5 s\nrtc=unchanged\n").unwrap());
        assert!(clock.behind && !clock.synchronized);
        assert!(clock.summary.starts_with("not confirmed: no time from time.cloudflare.com at boot (no answer within 5 s); the hardware clock read 2018-01-01 00:00:03 UTC"), "{}", clock.summary);
        let clock = ClockReport::from(embra_boot::ClockStatus::parse("sync=synchronized\nserver=time.cloudflare.com\naddress=162.159.200.1:123\noffset=0.012\nstratum=3\nrtc=unchanged\n").unwrap());
        assert!(clock.synchronized && !clock.behind);
        assert_eq!(serde_json::to_value(&clock).unwrap()["summary"], "set from time.cloudflare.com (162.159.200.1:123) at boot, corrected by +0.012 s");
        // A board whose clock battery is dead, booted without a network: the clock resumed from the saved time.
        let clock = ClockReport::from(embra_boot::ClockStatus::parse("floored_from=1514764803\nbuilt=1794452322\nresumed_from=1794500000\nsync=failed\nserver=time.cloudflare.com\nreason=the network interface has no link\nrtc=unchanged\n").unwrap());
        let json = serde_json::to_value(&clock).unwrap();
        assert_eq!(json["behind"], true);
        assert_eq!(json["synchronized"], false);
        assert!(json["summary"].as_str().unwrap().ends_with("so the clock resumed from the last time this machine saved, 2026-11-12 16:13:20 UTC, and counts from there"), "{json}");
        assert!(json.get("build_time_guess").is_none());
        let report = SlotReport::from(embra_boot::BootStatus::parse("slot=a\ntrial=0\nconfirmed=not-needed\nactive=a\ntry=b\ntries_left=3\nslot_b_status=pending\nbuild_id=abc\nengine=fjall\n"));
        assert_eq!(report.booted.as_deref(), Some("a"));
        assert_eq!(report.pending.as_deref(), Some("b"));
        assert_eq!(report.tries_left, Some(3));
        assert_eq!(report.slot_b_status.as_deref(), Some("pending"));
        assert_eq!(report.summary, "booted a, active a, b pending (3 tries left)");
    }

    /// The `qnm` block says what the operator switched on and how the QNM
    /// service stands by embrad's record, in one word a state: nothing of
    /// it where nothing is switched on and no record is there, the
    /// service's own word while it runs, and a part in force only where it
    /// may change a turn.
    #[test]
    fn the_qnm_block_says_the_switches_and_the_services_state_in_one_word() {
        use crate::qnm::{Standing, standing_with};
        use embra_boot::qnm::{Part, ServiceState, Settings, Status};
        assert_eq!(build_qnm_status_report(&Standing { settings: Settings::default(), unread: None, status: None }, None), None, "a development host");

        let off = build_qnm_status_report(&Standing { settings: Settings { gate: true, ..Settings::default() }, unread: None, status: Some(Status::of(ServiceState::Off)) }, None).unwrap();
        assert_eq!((off.state, off.parts_on.as_slice(), off.parts_in_force.is_empty()), ("off", ["gate"].as_slice(), true));

        let counters = crate::qnm::QnmClientCountersSnapshot { preflight_proceed: 5, preflight_unadmitted_observe: 12, preflight_escalate: 2, preflight_hard_hold: 1, preflight_prefer_alternative: 1, preflight_unavailable: 3, hygiene_promotions: 4, hygiene_supersedes: 1, tellings_refused: 0 };
        let unadmitted = build_qnm_status_report(&standing_with(&[Part::Readout, Part::Gate], false), Some(counters)).unwrap();
        assert_eq!((unadmitted.state, unadmitted.model_generation), ("unadmitted", 0));
        assert_eq!((unadmitted.parts_on.as_slice(), unadmitted.parts_in_force.as_slice()), (["readout", "gate"].as_slice(), ["readout"].as_slice()), "the gate waits for an admitted model");
        assert_eq!(unadmitted.gate, QnmGateReport { proceed: 6, scored_unadmitted: 12, escalate: 2, hold: 1, no_answer: 3 });
        assert_eq!(unadmitted.upkeep, QnmUpkeepReport { promotions: 4, supersedes: 1 });

        let admitted = build_qnm_status_report(&standing_with(&[Part::Gate], true), None).unwrap();
        assert_eq!((admitted.state, admitted.model_generation, admitted.parts_in_force.as_slice()), ("admitted", 1, ["gate"].as_slice()));

        let on = Settings { on: true, ..Settings::default() };
        for (status, state, reason) in [
            (Status::because(ServiceState::Disabled, "switched off on the kernel line"), "disabled", Some("switched off on the kernel line")),
            (Status::because(ServiceState::Waiting, "no soul is sealed yet"), "waiting", Some("no soul is sealed yet")),
            (Status::of(ServiceState::Starting), "starting", None),
            (Status::of(ServiceState::Running), "starting", None),
            (Status::because(ServiceState::Halted, "it ended 3 times"), "halted", Some("it ended 3 times")),
            (Status::because(ServiceState::Unavailable, "no program"), "unavailable", Some("no program")),
        ] {
            let report = build_qnm_status_report(&Standing { settings: on, unread: None, status: Some(status) }, None).unwrap();
            assert_eq!((report.state, report.reason.as_deref()), (state, reason));
        }
        let standby = embra_boot::qnm::Said { standing: embra_boot::qnm::Standing::Standby, reason: Some("the sealed soul is a flat document".to_string()), generation: 0, ring: 0, nodes: 0 };
        let report = build_qnm_status_report(&Standing { settings: on, unread: None, status: Some(Status::running(standby)) }, None).unwrap();
        assert_eq!((report.state, report.reason.as_deref()), ("standby", Some("the sealed soul is a flat document")));
        assert_eq!(build_qnm_status_report(&Standing { settings: on, unread: None, status: None }, None).unwrap().state, "unknown");
        let unread = build_qnm_status_report(&Standing { settings: Settings::default(), unread: Some("steer=on: not a setting this release knows".to_string()), status: None }, None).unwrap();
        assert_eq!((unread.state, unread.reason.as_deref()), ("unavailable", Some("the settings could not be read (steer=on: not a setting this release knows)")));
    }

}
