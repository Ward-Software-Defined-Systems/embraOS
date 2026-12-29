//! embraOS-Epoch-Swarm in the brain (experimental).
//!
//! Several embraOS instances on one network work toward one goal for the
//! life of an epoch. The swarm service (`embra-swarmd`) carries their
//! messages and keeps the epoch's rules; the brain is its client on
//! loopback. What is the brain's own is here, and none of it calls the
//! service or runs a turn (`grpc_service/swarm.rs` does):
//!
//! - `kinds`: what the intelligence may send, and which message that
//!   arrives starts a turn;
//! - `frame`: the frame as the intelligence writes it, and as it is shown
//!   to it;
//! - `charter`: the charter as this instance's soul is asked about it;
//! - `clearance`: who judges it, and what follows from each judgment;
//! - `texts`: every block a swarm turn carries, every row it leaves in the
//!   session, and the operator's sentences;
//! - `budget`: the bound, in swarm turns an hour;
//! - `record`: the record an epoch leaves in the knowledge graph;
//! - `command`: `/swarm`, read into one type;
//! - `view`: what the service last said, folded;
//! - `hub`: the one place that holds the swarm's state, which the tools,
//!   the runner and the command read and ask the service through.

pub(crate) mod act;
pub(crate) mod budget;
pub(crate) mod charter;
pub(crate) mod cited;
pub(crate) mod clearance;
pub(crate) mod command;
pub(crate) mod frame;
pub(crate) mod hub;
pub(crate) mod kinds;
pub(crate) mod known;
pub(crate) mod ledger;
pub(crate) mod link;
pub(crate) mod record;
pub(crate) mod texts;
pub(crate) mod view;

use embra_common::proto::swarm as wire;
use serde::{Deserialize, Serialize};

/// An epoch's session is named `epoch-<id>`. The prefix is the brain's own:
/// no session the operator makes begins with it (`sessions::SessionStore::create`).
pub(crate) const SESSION_PREFIX: &str = "epoch-";

/// What a swarm turn's tools may do on this instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolPolicy {
    /// No tool that changes something runs in a swarm turn.
    ReadOnly,
    /// Every tool, as in the operator's own turns.
    All,
}

/// The policy of an instance whose operator set none.
pub(crate) const DEFAULT_TOOL_POLICY: ToolPolicy = ToolPolicy::All;

impl ToolPolicy {
    /// The policy as the operator types it, which is how it is stored.
    pub(crate) fn parse(word: &str) -> Option<Self> {
        match word {
            "read-only" | "readonly" => Some(ToolPolicy::ReadOnly),
            "all" => Some(ToolPolicy::All),
            _ => None,
        }
    }
}

/// The swarm's settings of one instance (`SystemConfig::swarm`), each the
/// operator's and none with a number or a name of the OS's choosing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmSettings {
    /// What a swarm turn's tools may do here (`/swarm tools`); unset is
    /// [`DEFAULT_TOOL_POLICY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolPolicy>,
    /// The provider the operator named to judge every charter that comes
    /// before this instance, whichever model leads it (`/swarm judge`);
    /// unset, the active one judges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge: Option<String>,
    /// The swarm turns an hour an instance runs in an epoch that is formed
    /// here (`/swarm bound`). Nothing is formed without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<u32>,
    /// Whether a swarm turn here is handed what this instance's memory
    /// holds of the work's own text, as an operator's turn is (`/swarm
    /// enrich`); unset is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrich: Option<bool>,
    /// The size at which an epoch's session here goes on in a new one
    /// (`/swarm roll`): its turns as `/sessions` counts them, a message and
    /// its answer two. Unset, no count of turns moves the session on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll: Option<u32>,
    /// The share of the model's context window, in hundredths, at which an
    /// epoch's session here goes on in a new one (`/swarm roll auto`): the
    /// session's last request as the model server counted it
    /// (`provider::context`). While it is set, a request the model server
    /// refuses for its size moves the session on as well, and its turn is
    /// run once more. It stands beside a size or alone: where both are
    /// set the session goes on at whichever comes first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_auto: Option<u32>,
}

/// The share `/swarm roll auto` sets when its operator names none
/// (William's word, 2026-12-25), and the shares it takes.
pub(crate) const ROLL_AUTO_DEFAULT: u32 = 80;
pub(crate) const ROLL_AUTO_SHARES: std::ops::RangeInclusive<u32> = 1..=100;

impl SwarmSettings {
    pub(crate) fn tool_policy(&self) -> ToolPolicy {
        self.tools.unwrap_or(DEFAULT_TOOL_POLICY)
    }

    /// Whether a swarm turn here is enriched: unset is on.
    pub(crate) fn enriches(&self) -> bool {
        self.enrich.unwrap_or(true)
    }
}

/// A swarm turn, as the tool dispatcher is told of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwarmTurn {
    /// This instance's swarm turns run no tool that changes something
    /// ([`ToolPolicy::ReadOnly`]).
    pub read_only: bool,
    /// The one turn an instance runs when its epoch is over: it keeps what
    /// is worth keeping, so `remember` runs in it whatever the policy.
    pub closing: bool,
}

/// The tools a read-only instance's swarm turn is refused although the
/// registry does not mark them as changing something. That mark exists for
/// another purpose (a silent turn after a tool that changed something is
/// worth a diagnostic) and misses these: `countdown` plants a later turn
/// of the intelligence's own, `port_scan` and `ssh_session_end` act on
/// other machines, `session_summary_save` writes a summary, `file_offer`
/// hands the operator a file.
pub(crate) const ALSO_REFUSED: [&str; 5] = ["countdown", "port_scan", "ssh_session_end", "session_summary_save", "file_offer"];

/// Why `tool` is not run in this swarm turn, when it is not: the sentence
/// the intelligence is told. A read-only instance's swarm turn runs no
/// tool that changes something, with three exceptions: `swarm_send`, which
/// is how the turn answers at all, `ledger_append`, which writes to the
/// epoch's own record and to nothing of this machine's, and `remember` in
/// the closing turn.
pub(crate) fn refused_in_a_swarm_turn(tool: &str, side_effectful: bool, turn: SwarmTurn) -> Option<String> {
    if !turn.read_only || tool == "swarm_send" || tool == "ledger_append" || (tool == "remember" && turn.closing) {
        return None;
    }
    (side_effectful || ALSO_REFUSED.contains(&tool)).then(|| {
        format!("refused: {tool} changes something, and on this instance a swarm turn runs no tool that does (the operator's setting; /swarm tools shows it). Say in your answer what you would have changed.")
    })
}

/// What this instance is in an epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Leader,
    Member,
}

/// Who this instance is to a swarm, asked by the loop at every look: its
/// name from the stored configuration and its soul's seal from STATE.
/// `None` while no soul is sealed. The seal's file is read at every look;
/// the configuration is read once for a seal, so the database is asked when
/// the brain starts and when a soul was sealed again, and at no other
/// time: an instance is called in the swarm what it was called then.
fn who_am_i(db: &crate::db::WardsonDbClient, seal_path: std::path::PathBuf) -> link::WhoAmI {
    let db = db.clone();
    let kept: std::sync::Arc<std::sync::Mutex<Option<(String, String)>>> = Default::default();
    std::sync::Arc::new(move || {
        let (db, kept, seal_path) = (db.clone(), kept.clone(), seal_path.clone());
        Box::pin(async move {
            let seal = std::fs::read_to_string(&seal_path).ok()?.trim().to_string();
            let soul_sha256 = hex::decode(&seal).ok().filter(|bytes| bytes.len() == 32)?;
            let held = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let instance = match held {
                Some((of_seal, name)) if of_seal == seal => name,
                _ => {
                    let name = instance_name(&crate::config::load_config(&db).await.ok()?.name);
                    *kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((seal, name.clone()));
                    name
                }
            };
            Some(link::Me { instance, soul_sha256 })
        })
    })
}

/// Starts the brain's part of the swarm: its hub, installed for the tools,
/// and the supervised loop that keeps the stream to the swarm service.
pub(crate) fn start(db: &crate::db::WardsonDbClient, addr: Option<&str>) {
    let hub = hub::Hub::new();
    hub::install(hub.clone());
    let env = link::Env::in_force(addr, who_am_i(db, std::path::PathBuf::from(crate::learning::SOUL_HASH_PATH)));
    crate::proactive::supervise("swarm", move || link::keep(hub.clone(), env.clone()));
}

/// What an instance calls itself in the swarm: its intelligence's name,
/// as a name a charter can hold (a letter or a digit, then letters, digits,
/// `_` and `-`, 32 bytes at most). Whatever else the name holds becomes a
/// `-`, and a name with nothing of it left is `embra`. Two instances that
/// call themselves the same are told apart by the charter
/// (`embra_swarm::lobby::name_in_epoch`).
pub(crate) fn instance_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() || (c == '_' && !out.is_empty()) {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= embra_swarm::charter::INSTANCE_MAX_BYTES {
            break;
        }
    }
    let out = out.trim_end_matches(['-', '_']);
    if out.is_empty() { "embra".to_string() } else { out.to_string() }
}

/// An epoch's id as it is shown, and as its session is named: the first
/// twelve hex digits of the charter's sixteen random bytes.
pub(crate) fn epoch_id(id: &[u8]) -> String {
    hex::encode(id).chars().take(12).collect()
}

/// The session of the epoch `id` ([`epoch_id`]).
pub(crate) fn session_name(id: &str) -> String {
    format!("{SESSION_PREFIX}{id}")
}

/// One entry of the epoch's logs as the intelligence and the operator name
/// it: its author's number in the charter and its place in that member's
/// log, `<member>.<place>`. Every member's log has one writer, so the two
/// numbers name one message on every instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct MsgId {
    pub author: u32,
    pub seq: u64,
}

impl MsgId {
    pub(crate) fn of(at: &wire::EntryRef) -> Self {
        MsgId { author: at.author, seq: at.seq }
    }

    pub(crate) fn to_ref(self) -> wire::EntryRef {
        wire::EntryRef { author: self.author, seq: self.seq }
    }

    /// `<member>.<place>`, both decimal with no sign and no leading zero;
    /// a place is 1 or more.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (author, seq) = text.trim().split_once('.')?;
        let plain = |digits: &str| !digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit()) && (digits == "0" || !digits.starts_with('0'));
        if !plain(author) || !plain(seq) {
            return None;
        }
        let id = MsgId { author: author.parse().ok()?, seq: seq.parse().ok()? };
        (id.seq >= 1).then_some(id)
    }
}

impl std::fmt::Display for MsgId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.author, self.seq)
    }
}

/// Why no swarm is on this instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Off {
    /// The operator's switch is off.
    Switched,
    /// `embra.swarm=0` on the kernel line.
    KernelLine,
    /// The service is switched on and does not answer: embrad's sentence
    /// for it, or that the brain's stream to it is not up.
    Away(String),
}

/// Whose pause it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pause {
    /// The leader paused the epoch's work for every member.
    Epoch,
    /// This instance's operator paused it here; the epoch goes on.
    Here,
}

/// Where this instance is in an epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    /// The epoch's id as it is shown ([`epoch_id`]).
    pub epoch: String,
    pub role: Role,
}

impl Place {
    /// The epoch's first session.
    pub(crate) fn session(&self) -> String {
        session_name(&self.epoch)
    }

    /// The epoch's `n`th session. It has one until that one no longer
    /// fits the model's context window, and goes on in the next: the
    /// second is `epoch-<id>-2`.
    pub(crate) fn session_no(&self, n: u32) -> String {
        if n <= 1 { self.session() } else { format!("{}-{n}", self.session()) }
    }

    /// Which of the epoch's sessions `name` is, from one; `None` for a name
    /// the brain gives none of them.
    pub(crate) fn number_of(&self, name: &str) -> Option<u32> {
        let first = self.session();
        let n = if name == first { 1 } else { name.strip_prefix(&first)?.strip_prefix('-')?.parse().ok()? };
        (self.session_no(n) == name).then_some(n)
    }

    /// Whether `name` is a session of this epoch's.
    pub(crate) fn is_session(&self, name: &str) -> bool {
        let first = self.session();
        name == first || name.strip_prefix(&first).and_then(|rest| rest.strip_prefix('-')).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// Where the swarm stands on this instance, as the brain acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Standing {
    Off(Off),
    /// On, and in no epoch.
    Idle,
    /// This instance forms an epoch: machines are called, paired, asked.
    Forming,
    /// Another instance invited this one.
    Invited,
    /// In an epoch whose work goes on here: swarm turns run.
    Running(Place),
    /// In an epoch, and no swarm turn runs here.
    Paused(Place, Pause),
    /// The epoch is over, and its operator has not put it away yet.
    Ended(Place),
}

impl Standing {
    /// The epoch this instance is in, whatever its state.
    pub(crate) fn place(&self) -> Option<&Place> {
        match self {
            Standing::Running(place) | Standing::Paused(place, _) | Standing::Ended(place) => Some(place),
            Standing::Off(_) | Standing::Idle | Standing::Forming | Standing::Invited => None,
        }
    }

    /// The standing in one word, as the status says it.
    pub(crate) fn word(&self) -> &'static str {
        match self {
            Standing::Off(_) => "off",
            Standing::Idle => "idle",
            Standing::Forming => "forming",
            Standing::Invited => "invited",
            Standing::Running(_) => "running",
            Standing::Paused(..) => "paused",
            Standing::Ended(_) => "ended",
        }
    }

    /// The epoch whose work goes on here.
    pub(crate) fn running(&self) -> Option<&Place> {
        match self {
            Standing::Running(place) => Some(place),
            _ => None,
        }
    }
}

/// The standing the service's word and the operator's own pause make.
///
/// `status` is embrad's record of the service (`None` on a machine without
/// embrad, where a service started by hand may still answer). `said` is
/// what the service last said on the brain's stream: its phase, this
/// instance's role and the epoch's id; `None` while the stream is not up.
/// `paused_here` is this operator's own pause, which the brain keeps and
/// tells the service.
pub(crate) fn standing_of(status: Option<&embra_boot::swarm::Status>, said: Option<(wire::Phase, wire::Role, &[u8])>, paused_here: bool) -> Standing {
    use embra_boot::swarm::ServiceState;
    if let Some(status) = status {
        let why = || status.reason.clone().unwrap_or_default();
        match status.state {
            ServiceState::Off => return Standing::Off(Off::Switched),
            ServiceState::Disabled => return Standing::Off(Off::KernelLine),
            ServiceState::Halted | ServiceState::Unavailable => return Standing::Off(Off::Away(why())),
            ServiceState::Starting | ServiceState::Running => {}
        }
    }
    let Some((phase, role, epoch)) = said else {
        return Standing::Off(Off::Away(if status.is_some() { "the swarm service is starting".to_string() } else { "the swarm service does not answer".to_string() }));
    };
    let place = || Place { epoch: epoch_id(epoch), role: if role == wire::Role::Leader { Role::Leader } else { Role::Member } };
    match phase {
        wire::Phase::Starting => Standing::Off(Off::Away("the swarm service is starting".to_string())),
        wire::Phase::Idle => Standing::Idle,
        wire::Phase::Forming => Standing::Forming,
        wire::Phase::Invited => Standing::Invited,
        wire::Phase::Paused => Standing::Paused(place(), Pause::Epoch),
        // The service says "suspended" of an instance whose brain is away
        // or paused. A brain that reads it is not away: it is paused when
        // its operator paused it, and else the service has not heard its
        // report yet.
        wire::Phase::Running | wire::Phase::Suspended if paused_here => Standing::Paused(place(), Pause::Here),
        wire::Phase::Running | wire::Phase::Suspended => Standing::Running(place()),
        wire::Phase::Ended => Standing::Ended(place()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_boot::swarm::{ServiceState, Status};

    /// A message's id is its author's number and its place in that
    /// member's log, and reads back as written. Nothing else is one: a
    /// model that writes an id from memory gets a refusal, never another
    /// message.
    #[test]
    fn a_messages_id_is_its_author_and_its_place() {
        let id = MsgId { author: 2, seq: 17 };
        assert_eq!(id.to_string(), "2.17");
        assert_eq!(MsgId::parse("2.17"), Some(id));
        assert_eq!(MsgId::parse(" 0.1 "), Some(MsgId { author: 0, seq: 1 }));
        assert_eq!(MsgId::of(&id.to_ref()), id);
        for bad in ["", "2", "2.", ".17", "2.0", "2.-1", "+2.17", "2.17.1", "02.17", "2.017", "a.b", "2,17", "2.1e3", "99999999999999999999999.1"] {
            assert_eq!(MsgId::parse(bad), None, "{bad:?}");
        }
    }

    /// Who an instance is to a swarm: nobody while no soul is sealed, and
    /// then its name and its seal. The database is asked for the name once
    /// for a seal, never at every look.
    #[tokio::test]
    async fn an_instance_is_nobody_to_a_swarm_until_its_soul_is_sealed() {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/config.system/docs/config"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": {
                "_id": "config", "name": "Embra Prime", "api_key": "", "timezone": "UTC", "deployment_mode": "phase2", "created_at": "", "version": "test",
                "kg_temporal_window_secs": 1800, "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50, "api_provider": "anthropic"
            }})))
            .mount(&server)
            .await;
        let db = crate::db::WardsonDbClient::from_url(&server.uri());
        let dir = std::env::temp_dir().join(format!("embra-brain-swarm-who-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seal = dir.join("soul.sha256");
        let who = who_am_i(&db, seal.clone());

        assert_eq!(who().await, None, "no seal on STATE");
        std::fs::write(&seal, "not a seal\n").unwrap();
        assert_eq!(who().await, None);
        assert!(server.received_requests().await.unwrap_or_default().is_empty(), "the database is not asked before a soul is sealed");

        std::fs::write(&seal, format!("{}\n", "ab".repeat(32))).unwrap();
        let me = who().await.expect("sealed");
        assert_eq!((me.instance.as_str(), me.soul_sha256.as_slice()), ("Embra-Prime", &[0xab; 32][..]));
        for _ in 0..5 {
            assert_eq!(who().await.as_ref(), Some(&me));
        }
        assert_eq!(server.received_requests().await.unwrap_or_default().len(), 1, "asked once for this seal");
        // The soul is sealed again: asked once more.
        std::fs::write(&seal, format!("{}\n", "cd".repeat(32))).unwrap();
        assert_eq!(who().await.map(|me| me.soul_sha256), Some(vec![0xcd; 32]));
        assert_eq!(server.received_requests().await.unwrap_or_default().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An instance's name in the swarm is its intelligence's name made
    /// into one a charter can hold, whatever the operator called it.
    #[test]
    fn an_instances_name_in_the_swarm_is_one_a_charter_can_hold() {
        let long = "x".repeat(40);
        for (name, swarm) in [
            ("Embra", "Embra"),
            ("  Atlas  ", "Atlas"),
            ("Embra Prime", "Embra-Prime"),
            ("north_wind-2", "north_wind-2"),
            ("Émile's   machine!", "mile-s-machine"),
            ("_under", "under"),
            ("--", "embra"),
            ("", "embra"),
            ("北風", "embra"),
            ("a/b\\c", "a-b-c"),
            (long.as_str(), &long[..32]),
        ] {
            let made = instance_name(name);
            assert_eq!(made, swarm, "{name:?}");
            assert!(embra_swarm::charter::instance_name_ok(&made), "{made}");
        }
    }

    /// An epoch's session is named for the epoch, with a prefix no session
    /// of the operator's has, and the name is a session name.
    #[test]
    fn an_epochs_session_is_named_for_the_epoch() {
        let id = epoch_id(&[0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a]);
        assert_eq!(id, "3f9a1c2e77b0");
        let session = session_name(&id);
        assert_eq!(session, "epoch-3f9a1c2e77b0");
        assert!(session.starts_with(SESSION_PREFIX));
        assert!(crate::sessions::valid_session_name(&session).is_ok());
        assert_eq!(Place { epoch: id, role: Role::Member }.session(), session);
    }

    /// The settings are the operator's: a stored document without them
    /// reads as none set, the tools' policy is then every tool, and each
    /// reads back as written.
    #[test]
    fn the_settings_are_absent_until_the_operator_sets_one() {
        let none: SwarmSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(none, SwarmSettings::default());
        assert_eq!((none.tool_policy(), none.judge.as_deref(), none.bound, none.roll, none.roll_auto, none.enriches()), (ToolPolicy::All, None, None, None, None, true), "a swarm turn is enriched until it is set otherwise");
        assert_eq!(serde_json::to_string(&none).unwrap(), "{}", "an unset field is not written");
        let set = SwarmSettings { tools: Some(ToolPolicy::ReadOnly), judge: Some("anthropic".into()), bound: Some(20), enrich: Some(false), roll: Some(40), roll_auto: None };
        assert!(!set.enriches());
        let text = serde_json::to_string(&set).unwrap();
        assert_eq!(text, r#"{"tools":"read-only","judge":"anthropic","bound":20,"enrich":false,"roll":40}"#);
        assert_eq!(serde_json::from_str::<SwarmSettings>(&text).unwrap(), set);
        // The share of `/swarm roll auto` is a field of its own, written when it is set.
        let auto = SwarmSettings { roll_auto: Some(ROLL_AUTO_DEFAULT), ..Default::default() };
        assert_eq!(serde_json::to_string(&auto).unwrap(), r#"{"roll_auto":80}"#);
        assert_eq!(serde_json::from_str::<SwarmSettings>(r#"{"roll_auto":80}"#).unwrap(), auto);
        assert!(ROLL_AUTO_SHARES.contains(&ROLL_AUTO_DEFAULT) && !ROLL_AUTO_SHARES.contains(&0) && !ROLL_AUTO_SHARES.contains(&101));
        // What the operator types is what is stored.
        for policy in [ToolPolicy::ReadOnly, ToolPolicy::All] {
            let stored = serde_json::to_value(policy).unwrap();
            assert_eq!(ToolPolicy::parse(stored.as_str().unwrap()), Some(policy));
        }
        assert_eq!((ToolPolicy::parse("readonly"), ToolPolicy::parse("some")), (Some(ToolPolicy::ReadOnly), None));
    }

    /// Every tool of the registry is classified for a swarm turn on an
    /// instance whose operator set its tools to read-only: refused, or
    /// run. The refused are written out here, so that whoever adds a tool
    /// puts it on one side or the other: the registry's own mark of a tool
    /// that changes something exists for another purpose and is not
    /// trusted alone ([`ALSO_REFUSED`]). What is left reads: this
    /// machine's files, memory and sessions, its status and logs, GitHub
    /// and GitLab, the native model.
    #[test]
    fn every_tool_is_classified_for_a_swarm_turn() {
        #[rustfmt::skip]
        const REFUSED: &[&str] = &[
            "countdown", "cron_add", "cron_remove", "define", "dir_delete", "draft", "express", "file_append", "file_copy", "file_delete", "file_move",
            "file_offer", "file_patch", "file_rename", "file_symlink", "file_write", "forget", "gh_issue_close", "gh_issue_comment", "gh_issue_create",
            "gh_issue_reopen", "gh_pr_close", "gh_pr_comment", "gh_pr_create", "gh_pr_merge", "git_add", "git_branch", "git_checkout", "git_clone", "git_commit",
            "git_fetch", "git_merge", "git_mv", "git_pull", "git_push", "git_rm", "gl_issue_close", "gl_issue_comment", "gl_issue_create", "gl_issue_reopen",
            "gl_mr_close", "gl_mr_comment", "gl_mr_create", "gl_mr_merge", "guardian_call", "guardian_propose", "image_generate", "knowledge_dump",
            "knowledge_link", "knowledge_merge", "knowledge_promote", "knowledge_restore", "knowledge_sweep_orphans", "knowledge_unlink_edge",
            "knowledge_unlink_node", "knowledge_update", "mkdir", "plan", "plan_delete", "port_scan", "remember", "rmdir", "session_summary_save", "set_name",
            "ssh_remote_admin", "ssh_session_end", "ssh_session_exec", "ssh_session_start", "task_add", "task_delete", "task_done",
        ];
        let read_only = SwarmTurn { read_only: true, closing: false };
        let all: Vec<&crate::tools::registry::ToolDescriptor> = crate::tools::registry::all_descriptors().collect();
        let mut refused: Vec<&str> = all.iter().filter(|tool| refused_in_a_swarm_turn(tool.name, tool.is_side_effectful, read_only).is_some()).map(|tool| tool.name).collect();
        refused.sort_unstable();
        assert_eq!(refused, REFUSED, "the tools a read-only instance's swarm turn does not run");
        assert_eq!(all.len() - refused.len(), 56, "and the ones it runs: a new tool is put on one side by whoever adds it");
        // The epoch's own two that change something are run all the same: how
        // a turn answers, and what it writes into the epoch's record.
        for own in ["swarm_send", "ledger_append"] {
            assert!(all.iter().any(|tool| tool.name == own && tool.is_side_effectful) && !REFUSED.contains(&own), "{own}");
        }
        for also in ALSO_REFUSED {
            let tool = all.iter().find(|tool| tool.name == also).unwrap_or_else(|| panic!("{also} is a tool"));
            assert!(!tool.is_side_effectful && REFUSED.contains(&also), "{also}: refused by this list alone");
        }
        // Where the operator set nothing, or every tool, nothing is refused.
        let every = SwarmTurn { read_only: false, closing: false };
        assert!(all.iter().all(|tool| refused_in_a_swarm_turn(tool.name, tool.is_side_effectful, every).is_none()));
    }

    /// A read-only instance's swarm turn is refused a tool that changes
    /// something, in a sentence that says whose setting it is, and is
    /// never refused `swarm_send`, which is how it answers at all. The one
    /// turn an instance runs when its epoch is over keeps what is worth
    /// keeping: `remember` runs in it, and nothing else that changes
    /// something does.
    #[test]
    fn a_read_only_member_refuses_a_tool_that_changes_something_and_never_swarm_send() {
        let turn = SwarmTurn { read_only: true, closing: false };
        let closing = SwarmTurn { read_only: true, closing: true };
        assert_eq!(
            refused_in_a_swarm_turn("file_write", true, turn).as_deref(),
            Some("refused: file_write changes something, and on this instance a swarm turn runs no tool that does (the operator's setting; /swarm tools shows it). Say in your answer what you would have changed.")
        );
        let send = crate::tools::registry::all_descriptors().find(|tool| tool.name == "swarm_send").expect("swarm_send is a tool");
        assert!(send.is_side_effectful, "it changes something: a message leaves the machine");
        for policy in [turn, closing] {
            assert_eq!(refused_in_a_swarm_turn("swarm_send", send.is_side_effectful, policy), None);
            assert_eq!(refused_in_a_swarm_turn("file_read", false, policy), None);
            assert!(refused_in_a_swarm_turn("countdown", false, policy).is_some(), "refused by the list, though the registry does not mark it");
            assert!(refused_in_a_swarm_turn("git_push", true, policy).is_some());
        }
        assert!(refused_in_a_swarm_turn("remember", true, turn).is_some());
        assert_eq!(refused_in_a_swarm_turn("remember", true, closing), None);
        assert!(refused_in_a_swarm_turn("forget", true, closing).is_some(), "the closing turn keeps; it forgets nothing");
    }

    /// The standing follows what embrad and the service say, and is off
    /// without the service: switched off, disabled on the kernel line, not
    /// answering. In an epoch the operator's own pause is the brain's to
    /// know: the service's "suspended" is said of a brain that is away or
    /// paused, and a brain that reads it is not away.
    #[test]
    fn the_standing_follows_what_the_service_says_and_is_off_without_it() {
        let epoch = [0xab; 16];
        let place = |role| Place { epoch: "abababababab".to_string(), role };
        let running = Status::of(ServiceState::Running);
        let said = |phase, role| Some((phase, role, &epoch[..]));

        assert_eq!(standing_of(Some(&Status::of(ServiceState::Off)), None, false), Standing::Off(Off::Switched));
        assert_eq!(standing_of(Some(&Status::because(ServiceState::Disabled, "the kernel line")), said(wire::Phase::Running, wire::Role::Leader), false), Standing::Off(Off::KernelLine));
        assert_eq!(
            standing_of(Some(&Status::because(ServiceState::Halted, "it ended 3 times")), None, false),
            Standing::Off(Off::Away("it ended 3 times".to_string()))
        );
        assert_eq!(standing_of(Some(&Status::of(ServiceState::Starting)), None, false), Standing::Off(Off::Away("the swarm service is starting".to_string())));
        assert_eq!(standing_of(Some(&running), None, false), Standing::Off(Off::Away("the swarm service is starting".to_string())));
        assert_eq!(standing_of(None, None, false), Standing::Off(Off::Away("the swarm service does not answer".to_string())));
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Starting, wire::Role::None), false), Standing::Off(Off::Away("the swarm service is starting".to_string())));

        assert_eq!(standing_of(Some(&running), said(wire::Phase::Idle, wire::Role::None), false), Standing::Idle);
        assert_eq!(standing_of(None, said(wire::Phase::Idle, wire::Role::None), false), Standing::Idle, "a service started by hand, on a machine without embrad");
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Forming, wire::Role::None), false), Standing::Forming);
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Invited, wire::Role::None), true), Standing::Invited);

        assert_eq!(standing_of(Some(&running), said(wire::Phase::Running, wire::Role::Leader), false), Standing::Running(place(Role::Leader)));
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Running, wire::Role::Member), false), Standing::Running(place(Role::Member)));
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Suspended, wire::Role::Member), false), Standing::Running(place(Role::Member)), "its report has not arrived yet");
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Suspended, wire::Role::Member), true), Standing::Paused(place(Role::Member), Pause::Here));
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Running, wire::Role::Member), true), Standing::Paused(place(Role::Member), Pause::Here));
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Paused, wire::Role::Member), false), Standing::Paused(place(Role::Member), Pause::Epoch));
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Paused, wire::Role::Leader), true), Standing::Paused(place(Role::Leader), Pause::Epoch), "the epoch's pause is said first");
        assert_eq!(standing_of(Some(&running), said(wire::Phase::Ended, wire::Role::Member), true), Standing::Ended(place(Role::Member)));

        let standing = Standing::Running(place(Role::Leader));
        assert_eq!(standing.place().map(Place::session), Some("epoch-abababababab".to_string()));
        assert!(standing.running().is_some() && Standing::Ended(place(Role::Leader)).running().is_none() && Standing::Idle.place().is_none());
    }
}
