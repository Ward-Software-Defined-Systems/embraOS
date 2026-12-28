use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::brain::Message;
use crate::db::WardsonDbClient;

pub(crate) mod away;

pub(crate) mod delete_record;

pub(crate) mod events;
pub(crate) mod interrupted;

pub(crate) mod model_view;
pub(crate) mod open_turn;
pub(crate) mod steps;
/// Session document format version.
///
/// Set to `CURRENT_SESSION_FORMAT` on every session created post-v7
/// migration. Sessions written pre-v7 (pre-NATIVE-TOOLS-01) have an
/// absent or `1` marker — those are frozen read-only. Future bumps
/// for typed-block persistence or other schema changes increment this
/// without requiring a new format_version ladder.
pub const CURRENT_SESSION_FORMAT: u32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(
        "session '{0}' is legacy (format_version < {current}); it is readable but cannot be appended to. Create a new session to continue.",
        current = CURRENT_SESSION_FORMAT
    )]
    LegacyReadOnly(String),
    /// The history with the turn is past the size the database takes for one
    /// document: the session is full, and asking again saves nothing. Said
    /// of the turn that was not saved.
    #[error("with it the history of session '{0}' is past the 16 MiB the database takes for one document")]
    Full(String),
    #[error("session IO: {0}")]
    Io(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum SessionState {
    Active,
    Detached,
    Closed,
    /// Soft-deleted: hidden from operator listings, refused by `/switch`,
    /// docs stamped `deleted_at` and scheduled for WardSONDB TTL reaping
    /// after [`SESSION_DELETE_RETENTION_DAYS`]. Recoverable via
    /// `/sessions restore <name>` until reaped. Serde-additive variant —
    /// pre-existing docs never carry it.
    Deleted,
}

/// Grace period before WardSONDB's TTL worker reaps a soft-deleted
/// session's docs (`deleted_at` field TTL on all three of its collections).
/// Module const, deliberately not a `SystemConfig` field (the v4
/// reminders-TTL precedent; avoids the 10-construction-literal churn).
pub const SESSION_DELETE_RETENTION_DAYS: u64 = 7;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub name: String,
    pub state: SessionState,
    pub created_at: DateTime<Utc>,
    pub last_active: DateTime<Utc>,
    /// Active provider when the session was last written. `None` on
    /// pre-v9 docs; v9 migration backfills with `"anthropic"` for
    /// every existing meta. Sprint 4 adds the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Display model name (e.g. `"opus-5"`, `"gemini-3.1-pro"`).
    /// Same defaulting rule as `provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Message count of the session's history (`SessionHistory.turns.len()`),
    /// stamped by `create` and re-stamped on every successful
    /// `append_turn`. `None` on pre-fix docs; `list_with_counts`
    /// derives those from the history doc and backfills the meta.
    /// Serde-additive — no schema-version bump (anthropic_model precedent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_count: Option<u32>,
    /// RFC3339 stamp set by `soft_delete` (the WardSONDB TTL field — docs
    /// without it never match the reaper's `$lt` filter). `None` = live.
    /// Serde-additive, no schema bump (turn_count precedent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
    /// The operator's stated reason, captured by the guided delete flow.
    /// Lives on the meta doc until TTL reaping so the record survives the
    /// grace period alongside the data it explains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_reason: Option<String>,
    /// Where the next turn's events block starts (`sessions::events`): the
    /// start of the last turn that was saved. `None` until a turn stamps
    /// it, when `last_active` stands in. Serde-additive, no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_seen_at: Option<DateTime<Utc>>,
    /// The turns of this session that have started and are not saved yet
    /// (`open_turn`): one while a turn runs, none between turns. A record
    /// still here when the brain starts is a turn the process did not live
    /// to finish. Serde-additive, absent when empty, no schema bump.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_turns: Vec<open_turn::OpenTurn>,
    /// What makes this the session of an epoch (embraOS-Epoch-Swarm,
    /// experimental): the one fact of an epoch the brain keeps itself. A
    /// field of this struct and not a patch beside it: the meta is
    /// rewritten whole from the struct. Serde-additive, absent on every
    /// other session, no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<EpochTag>,
    /// The last request of the last saved turn whose model's server said
    /// how large it was: what `/swarm roll auto` goes by after a start of
    /// the brain and after a change of model
    /// (`provider::context::fullness_before_a_turn`). Serde-additive, absent
    /// until a turn leaves one, no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_request: Option<crate::provider::context::LastRequest>,
}

/// The session of an epoch: which epoch, what this instance is in it, and
/// where its consoles were before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochTag {
    /// The epoch's id as it is shown (`swarm::epoch_id`).
    pub id: String,
    pub role: crate::swarm::Role,
    /// The session this instance was in when it joined: where its consoles
    /// return to when the epoch is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub came_from: Option<String>,
    /// How the epoch ended for this instance, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// This instance's operator paused its swarm turns. Kept here so that a
    /// brain that starts again does not take up work its operator held.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// The term this instance's turn as the epoch's leader was run for:
    /// the one that sets the work going at the epoch's start, and after a
    /// lead that passed to it. Kept here so that a brain that starts again
    /// does not run it a second time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub led: Option<u64>,
}

/// The provider of a session that records none: every session before
/// Sprint 4 ran on Anthropic, the only provider there was. The v9 migration
/// backfilled most; `read_session_provider` and the listings read a missing
/// field as this.
pub(crate) const LEGACY_SESSION_PROVIDER: &str = "anthropic";

impl SessionMeta {
    /// The provider this session is pinned to, the one
    /// `check_session_provider` compares with the active provider.
    pub(crate) fn recorded_provider(&self) -> &str {
        self.provider.as_deref().unwrap_or(LEGACY_SESSION_PROVIDER)
    }
}

/// `SessionMeta::recorded_provider` for a meta document read raw, as the
/// intelligence's session tools read them. `None` for `learning`: it is
/// never switched to, and its meta (`save_learning_history`) records none.
pub(crate) fn recorded_provider_in<'a>(name: &str, meta: &'a serde_json::Value) -> Option<&'a str> {
    if name == "learning" {
        return None;
    }
    Some(meta.get("provider").and_then(|v| v.as_str()).unwrap_or(LEGACY_SESSION_PROVIDER))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHistory {
    pub session_name: String,
    /// Schema marker. See [`CURRENT_SESSION_FORMAT`].
    #[serde(default = "default_legacy_format_version")]
    pub format_version: u32,
    pub turns: Vec<Message>,
}

fn default_legacy_format_version() -> u32 {
    // Pre-v7 session docs lack this field; serde fills with 1 (legacy)
    // so the read-only guard in append_turn correctly rejects them.
    1
}

/// Single-doc query body (FIX-5): explicit limit + oldest-first sort so the
/// FIRST document is deterministically the canonical doc (both the
/// `sessions.<name>.history` and `sessions.<name>.meta` collections store
/// one doc per session; an empty body would ride the server's default
/// limit and key order).
pub(crate) fn history_query_body() -> serde_json::Value {
    crate::db::client::first_doc_query_body()
}

/// [`history_query_body`] for the ids alone: a history can be 16 MiB, and a
/// boot looks at every session's.
pub(crate) fn doc_ids_query() -> serde_json::Value {
    let mut body = history_query_body();
    body["fields"] = serde_json::json!(["_id"]);
    body
}

/// Operator-facing listing order: most recently active first. Stable
/// sort, so sessions with identical timestamps keep the incoming
/// collection-name (alphabetical) order as the deterministic tie-break.
pub(crate) fn sort_by_last_active_desc(sessions: &mut [SessionMeta]) {
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_active));
}

/// Pure soft-delete transition on a meta doc (unit-tested; the async
/// `soft_delete` persists it). `last_active` is deliberately NOT bumped —
/// a restored session keeps its true recency in the listing order.
pub(crate) fn apply_soft_delete(meta: &mut SessionMeta, reason: &str, stamp: &str) {
    meta.state = SessionState::Deleted;
    meta.deleted_at = Some(stamp.to_string());
    meta.deleted_reason = Some(reason.to_string());
}

/// Pure restore transition — the inverse of `apply_soft_delete`. Restored
/// sessions come back `Detached` (the operator re-attaches explicitly via
/// `/switch`).
pub(crate) fn apply_restore(meta: &mut SessionMeta) {
    meta.state = SessionState::Detached;
    meta.deleted_at = None;
    meta.deleted_reason = None;
}

/// Patch body for the `deleted_at` stamp on a history/summary doc — the
/// WardSONDB TTL field. Restore sends the `None` (null) form: a null stamp
/// never matches the reaper's `$lt` cutoff (string operand, type-bracketed
/// comparison on every server build), so null and absent are equally safe.
pub(crate) fn deleted_at_patch(stamp: Option<&str>) -> serde_json::Value {
    serde_json::json!({ "deleted_at": stamp })
}

/// The database half of the session manager: every read and write of the
/// session documents, with the per-session write locks. Cloned out of the
/// manager with `SessionManager::store`, so a handler does its round trips
/// with no lock on the manager held (#59): the manager's `RwLock` is
/// write-preferring, and a writer parked on a database call held every
/// reader, the per-turn history load and the activity feed among them.
/// The runtime state (the active session, the pending flags, the staged
/// attachments, the briefing attempts) stays on the manager behind the
/// lock, written for a blink.
#[derive(Clone)]
pub struct SessionStore {
    db: WardsonDbClient,
    /// One lock per session for every read-modify-write of its documents
    /// (#59). The store has no compare-and-set: two streams persisting a
    /// turn of one session at once would each rewrite the whole history
    /// document from its own read, and the later write would drop the
    /// earlier turn. Runtime only; the map is touched for a blink, the
    /// session's lock is held across the round trips. Shared by every
    /// handle cloned from one manager.
    write_locks: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    >,
}

pub struct SessionManager {
    store: SessionStore,
    pub active_session: Option<String>,
    /// When a resume briefing was last STARTED per session (runtime only,
    /// never serialized). Read/written by the briefing dispatch sites in
    /// grpc_service.rs to enforce `RESUME_BRIEFING_ATTEMPT_COOLDOWN_SECS`.
    /// Suppressed attempts do NOT re-stamp — the semantics are "at most
    /// one briefing start per session per cooldown window".
    briefing_attempts: std::collections::HashMap<String, std::time::Instant>,
    /// Media staged by `/attach` per session, consumed (drained) by the
    /// next REAL operator turn — never by the resume-briefing or
    /// delete-flow synthetic turns. Runtime only; a brain restart drops
    /// the staging (the files stay in the MEDIA store).
    pending_media: std::collections::HashMap<String, Vec<crate::media::MediaMeta>>,
    /// Text files staged by `/attach <path>` per session, drained with the
    /// images by the next operator turn. Runtime only, like the images;
    /// the files stay where they are.
    pending_files: std::collections::HashMap<String, Vec<crate::media::text::TextUpload>>,
    /// The turn a failed model call cut last, kept for `/continue`. One
    /// slot: it holds a whole turn's messages, images among them. Runtime
    /// only; a brain restart drops it, and the history then carries what
    /// is left of the turn.
    cut_turn: Option<CutTurn>,
}

/// A turn that a failed model call cut, as `/continue` needs it: the call
/// that failed, to send again with everything the turn held (the tool
/// results, the model's earlier steps), which the saved form of a cut
/// turn does not keep.
#[derive(Debug, Clone)]
pub struct CutTurn {
    pub session: String,
    /// The messages of the call that failed, as they were sent.
    pub messages: Vec<crate::provider::ir::ApiMessage>,
    /// The system prompt they were sent under. A turn's is built when it
    /// starts, from what is stored then, and the turn itself may change
    /// that (`set_name`). Sent under another, the call is not the one that
    /// failed: a model that ties its thinking blocks to what stands before
    /// them refuses it, and no cache of the conversation matches it.
    pub system: String,
    /// The provider the turn ran on (`api_provider`) and its model as the
    /// operator reads it. The call is the same call only on the same
    /// model: a provider's opaque blocks (thinking signatures) are its own.
    pub provider: String,
    pub model: String,
    /// The tool iterations the turn had used: the cap counts on.
    pub tool_iter: usize,
    /// The turn's start: the events watermark of the turn that continues
    /// it, which shows the model nothing that happened since.
    pub turn_started: DateTime<Utc>,
}

/// A caller holding the manager reads and writes the documents through it.
impl std::ops::Deref for SessionManager {
    type Target = SessionStore;

    fn deref(&self) -> &SessionStore {
        &self.store
    }
}

/// A trigger turn: a reminder or a cron job set with `act=true` fired
/// (`proactive::ActTrigger`). The notification arm of the stream that holds
/// the receiver hands it to the turn it starts (`Handed::Trigger`), never
/// through state another console's message could take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerTurn {
    pub kind: crate::proactive::TriggerKind,
    pub headline: String,
    pub body: String,
}

/// A resume briefing, handed to its own turn (`Handed::Briefing`) by the
/// attach after an absence and by `/switch`. The UserMessage arm then
/// substitutes the `<session_resumption>` wrapper for the brain-facing
/// call; the synthetic message's raw `content` (`[Session resumed]`) is
/// what is saved. It carries since when the operator was away, for the
/// digest of what happened meanwhile (`sessions::away`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeBriefing {
    /// The session's `last_active` as it stood before this attach: the
    /// start of the absence the digest covers. Read before anything bumps
    /// it — `reattach` does (`update_state`). `None` when the meta could not
    /// be read; the briefing then carries no digest.
    pub away_since: Option<DateTime<Utc>>,
}

impl SessionManager {
    pub fn new(db: WardsonDbClient) -> Self {
        Self {
            store: SessionStore {
                db,
                write_locks: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            },
            active_session: None,
            briefing_attempts: std::collections::HashMap::new(),
            pending_media: std::collections::HashMap::new(),
            pending_files: std::collections::HashMap::new(),
            cut_turn: None,
        }
    }

    /// A handle on the documents that needs no lock on the manager: the
    /// handlers take it, drop the manager, and do their round trips on it.
    pub fn store(&self) -> SessionStore {
        self.store.clone()
    }

    /// `name` is no longer the active session, when it was.
    pub fn clear_active(&mut self, name: &str) {
        if self.active_session.as_deref() == Some(name) {
            self.active_session = None;
        }
    }

    /// Drop the runtime state of a session that was deleted: it is no
    /// longer active, and its briefing attempt and its cut turn are
    /// forgotten.
    pub fn forget(&mut self, name: &str) {
        self.clear_active(name);
        self.briefing_attempts.remove(name);
        self.drop_cut_turn(name);
    }

    /// Keep a cut turn for `/continue`, in place of any kept before.
    pub fn keep_cut_turn(&mut self, turn: CutTurn) {
        self.cut_turn = Some(turn);
    }

    /// The cut turn that is kept, if any, whatever its session.
    pub fn cut_turn(&self) -> Option<&CutTurn> {
        self.cut_turn.as_ref()
    }

    /// Take the kept cut turn out, when it is `session`'s.
    pub fn take_cut_turn(&mut self, session: &str) -> Option<CutTurn> {
        if self.cut_turn.as_ref().is_some_and(|cut| cut.session == session) {
            self.cut_turn.take()
        } else {
            None
        }
    }

    /// Forget `session`'s cut turn: the operator went on with a message of
    /// their own, or the session is gone.
    pub fn drop_cut_turn(&mut self, session: &str) {
        if self.cut_turn.as_ref().is_some_and(|cut| cut.session == session) {
            self.cut_turn = None;
        }
    }

    /// Stage an image for `session`'s next operator turn. Returns the new
    /// staged count.
    pub fn stage_media(&mut self, session: &str, meta: crate::media::MediaMeta) -> usize {
        let v = self.pending_media.entry(session.to_string()).or_default();
        v.retain(|m| m.id != meta.id);
        v.push(meta);
        v.len()
    }

    pub fn staged_media(&self, session: &str) -> &[crate::media::MediaMeta] {
        self.pending_media.get(session).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Drain the staging for `session`.
    pub fn take_staged_media(&mut self, session: &str) -> Vec<crate::media::MediaMeta> {
        self.pending_media.remove(session).unwrap_or_default()
    }

    /// Stage a text file for `session`'s next operator turn, once per
    /// path. Returns the new staged count.
    pub fn stage_file(&mut self, session: &str, upload: crate::media::text::TextUpload) -> usize {
        let v = self.pending_files.entry(session.to_string()).or_default();
        v.retain(|u| u.path != upload.path);
        v.push(upload);
        v.len()
    }

    pub fn staged_files(&self, session: &str) -> &[crate::media::text::TextUpload] {
        self.pending_files.get(session).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Drain the staged files for `session`.
    pub fn take_staged_files(&mut self, session: &str) -> Vec<crate::media::text::TextUpload> {
        self.pending_files.remove(session).unwrap_or_default()
    }

    /// True when a resume briefing was started for `name` less than
    /// `cooldown` ago. `Instant` is monotonic, so wall-clock jumps can't
    /// spoof the window.
    pub fn briefing_attempt_recent(&self, name: &str, cooldown: std::time::Duration) -> bool {
        self.briefing_attempts
            .get(name)
            .is_some_and(|t| t.elapsed() < cooldown)
    }

    /// Record that a resume briefing is starting for `name` now.
    pub fn record_briefing_attempt(&mut self, name: &str) {
        self.briefing_attempts
            .insert(name.to_string(), std::time::Instant::now());
    }

}

impl SessionStore {
    /// The lock every read-modify-write of `name`'s documents is held
    /// under: `append_turn` and `rewrite_meta` take it; a test may hold it
    /// to prove they wait.
    pub(crate) fn write_lock(&self, name: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.write_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(name.to_string()).or_default().clone()
    }

    pub async fn session_exists(&self, name: &str) -> Result<bool> {
        let meta = format!("sessions.{}.meta", name);
        self.db.collection_exists(&meta).await
    }

    /// Create the session's two documents. Runtime state is the caller's:
    /// a session is made active on the manager. A name that begins as an
    /// epoch's session does is refused here, for every way an operator
    /// makes a session: that prefix is the brain's own
    /// ([`Self::create_for_epoch`]).
    pub async fn create(&self, name: &str) -> Result<SessionMeta> {
        valid_session_name(name).map_err(|e| anyhow::anyhow!(e))?;
        if name.starts_with(crate::swarm::SESSION_PREFIX) {
            anyhow::bail!(reserved_for_an_epoch(name));
        }
        self.create_tagged(name, None).await
    }

    /// The session of an epoch: the name `swarm::session_name` gives its
    /// id, with the tag that says so.
    pub(crate) async fn create_for_epoch(&self, tag: EpochTag) -> Result<SessionMeta> {
        let name = crate::swarm::session_name(&tag.id);
        valid_session_name(&name).map_err(|e| anyhow::anyhow!(e))?;
        self.create_tagged(&name, Some(tag)).await
    }

    /// One more session of an epoch that has one: `name` is the next of
    /// the epoch `tag` names (`swarm::Place::session_no`).
    pub(crate) async fn create_next_for_epoch(&self, name: &str, tag: EpochTag) -> Result<SessionMeta> {
        valid_session_name(name).map_err(|e| anyhow::anyhow!(e))?;
        let first = crate::swarm::session_name(&tag.id);
        if name.strip_prefix(&first).and_then(|rest| rest.strip_prefix('-')).is_none() {
            anyhow::bail!("'{name}' is no session of epoch {}", tag.id);
        }
        self.create_tagged(name, Some(tag)).await
    }

    /// Changes what an epoch's session says of its epoch, in the session's
    /// one meta document and under its write lock. `false`: the session is
    /// no epoch's, or has no meta document; nothing was written. A session
    /// whose collection is not there is an error, as for every read of it.
    pub(crate) async fn retag_epoch(&self, name: &str, change: impl FnOnce(&mut EpochTag)) -> Result<bool> {
        let mut tagged = false;
        let found = self
            .rewrite_meta(name, |meta| {
                if let Some(tag) = meta.epoch.as_mut() {
                    change(tag);
                    tagged = true;
                }
            })
            .await?;
        Ok(found && tagged)
    }

    async fn create_tagged(&self, name: &str, epoch: Option<EpochTag>) -> Result<SessionMeta> {
        let meta_collection = format!("sessions.{}.meta", name);
        let history_collection = format!("sessions.{}.history", name);

        // Duplicate guard — DOC-level, deliberately not collection-level.
        // One-doc-per-collection is load-bearing everywhere (canonical-
        // first reads, turn_count stamping, soft-delete stamping): a
        // second create for a live name would append shadowed duplicate
        // docs that only ever surface as listing ghosts and soft-delete
        // survivors. TTL-reaped residue collections (docs gone, awaiting
        // the boot sweep) are legitimately reusable, so an existing but
        // empty meta collection passes. Best-effort read: a query error
        // here must not block creation — a genuinely down DB fails the
        // writes below anyway.
        let meta_coll_exists = self.db.collection_exists(&meta_collection).await?;
        if meta_coll_exists && self.get_meta(name).await.ok().flatten().is_some() {
            anyhow::bail!("session '{}' already exists", name);
        }

        // Create collections
        if !meta_coll_exists {
            self.db.create_collection(&meta_collection).await?;
        }
        if !self.db.collection_exists(&history_collection).await? {
            self.db.create_collection(&history_collection).await?;
        }

        // Stamp the active provider on the new session so cross-provider
        // attach checks on subsequent boots have a real value to match
        // against (Sprint 4: previously left as None, which read_session_provider
        // defaulted to "anthropic" — incorrect for sessions created under
        // a Gemini-configured brain).
        let (provider, model) = match crate::config::load_config(&self.db).await {
            Ok(cfg) => {
                let (provider, model) = recorded_of(&cfg);
                (Some(provider), Some(model))
            }
            Err(_) => (None, None),
        };

        let now = Utc::now();
        let meta = SessionMeta {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            state: SessionState::Active,
            created_at: now,
            last_active: now,
            provider,
            model,
            turn_count: Some(0),
            deleted_at: None,
            deleted_reason: None,
            // An epoch's session has its events watermark from the start. A
            // swarm turn is shown no events and moves none, and without a
            // watermark the next turn's block would begin at the session's
            // last save, which every swarm turn moves: the operator's next
            // turn there carries what happened since the epoch's work began.
            events_seen_at: epoch.as_ref().map(|_| now),
            open_turns: Vec::new(),
            epoch,
            last_request: None,
        };

        let history = SessionHistory {
            session_name: name.to_string(),
            format_version: CURRENT_SESSION_FORMAT,
            turns: Vec::new(),
        };

        self.db
            .write(&meta_collection, &serde_json::to_value(&meta)?)
            .await?;
        self.db
            .write(&history_collection, &serde_json::to_value(&history)?)
            .await?;
        Ok(meta)
    }

    pub async fn load_history(&self, name: &str) -> Result<Vec<Message>> {
        let collection = format!("sessions.{}.history", name);
        let results = self.db.query(&collection, &history_query_body()).await?;
        if let Some(doc) = results.into_iter().next() {
            let history: SessionHistory = serde_json::from_value(doc)?;
            Ok(history.turns)
        } else {
            Ok(Vec::new())
        }
    }

    /// Persist one turn: `messages` in order (the operator's message, then
    /// the reply when the model answered) in ONE write of the history
    /// document, then one write of the meta document (`last_active`,
    /// `turn_count`, and the events watermark when the caller passes the
    /// turn's start, so what happened during the turn is shown next time
    /// only once the turn is on record). Held under the session's write
    /// lock, so two streams of one session never rewrite the history from
    /// stale reads (#59). A history that cannot be written leaves the meta
    /// as it was, and the caller says the turn was not saved; one that is
    /// too large with the turn is [`SessionError::Full`].
    ///
    /// `closes` names the record the turn left when it started
    /// (`open_turn`): the meta write removes it, so a turn is on record as
    /// open or as saved and never as both.
    ///
    /// `led_by` names the model that led the turn, as its provider is asked
    /// for it, and when this run of the turn began (a continued turn's own
    /// beginning, not the cut one's): the last request it read of the
    /// session in the run goes on the meta with the same write
    /// (`last_request`). A turn whose model counted none leaves what is
    /// there.
    ///
    /// Returns how many messages the history holds with the turn, which
    /// the consoles are told (`send_history_length`); `None` when no
    /// history document was there to take it.
    pub async fn append_turn(
        &self,
        name: &str,
        messages: &[Message],
        events_seen_at: Option<DateTime<Utc>>,
        closes: Option<&str>,
        led_by: Option<(&str, DateTime<Utc>)>,
    ) -> Result<Option<usize>, SessionError> {
        let lock = self.write_lock(name);
        let _held = lock.lock().await;

        let collection = format!("sessions.{}.history", name);
        let results = self
            .db
            .query(&collection, &history_query_body())
            .await
            .map_err(SessionError::Io)?;

        // Stamped after a successful push so the meta write below can
        // mirror the history length; stays None when no history doc
        // exists (the meta write still runs for last_active).
        let mut appended_turn_count: Option<u32> = None;

        if let Some(doc) = results.into_iter().next() {
            let history: SessionHistory = serde_json::from_value(doc.clone())
                .map_err(|e| SessionError::Io(e.into()))?;

            // Legacy session freeze (NATIVE-TOOLS-01 Stage 8). Sessions
            // created before v7 migration have format_version = 1 (either
            // stamped by run_v7_native_tools or defaulted via serde).
            // Their content may contain [TOOL:...] strings from the
            // legacy dispatcher; appending new turns would interleave
            // incompatible formats. Read-only is the locked policy.
            if history.format_version < CURRENT_SESSION_FORMAT {
                return Err(SessionError::LegacyReadOnly(name.to_string()));
            }

            let mut history = history;
            history.turns.extend(messages.iter().cloned());
            appended_turn_count = Some(history.turns.len() as u32);

            if let Some(id) = doc.get("_id").or(doc.get("id")).and_then(|v| v.as_str()) {
                self.db
                    .update(&collection, id, &serde_json::to_value(&history)
                        .map_err(|e| SessionError::Io(e.into()))?)
                    .await
                    .map_err(|e| if crate::db::error::is_too_large(&e) { SessionError::Full(name.to_string()) } else { SessionError::Io(e) })?;
            }
        }

        // last_active, the turn-count mirror and the watermark, in one
        // write. The history write is the source of truth for the turn.
        self.rewrite_meta_locked(name, |meta| {
            meta.last_active = Utc::now();
            if let Some(n) = appended_turn_count {
                meta.turn_count = Some(n);
            }
            if let Some(at) = events_seen_at {
                meta.events_seen_at = Some(at);
            }
            if let Some(id) = closes {
                meta.open_turns.retain(|open| open.id != id);
            }
            if let Some(request) = led_by.and_then(|(model, began)| crate::provider::context::last_request(name, model, began)) {
                meta.last_request = Some(request);
            }
        })
        .await
        .map_err(SessionError::Io)?;

        // The turn is saved once a power cut cannot take it (`durable`).
        crate::durable::sync_data().await;
        Ok(appended_turn_count.map(|n| n as usize))
    }

    /// Put a turn on record before its first model call: the operator's
    /// message, on the session's meta document. The id names the record for
    /// the writes that follow. A record that cannot be written is said in
    /// the log and nothing else: the turn runs, and is saved at its end as
    /// it always was.
    pub async fn open_turn(&self, name: &str, message: &Message, base_len: usize) -> Option<String> {
        let record = open_turn::OpenTurn::new(message.clone(), base_len);
        let id = record.id.clone();
        match self.rewrite_meta(name, |meta| meta.open_turns.push(record)).await {
            Ok(true) => {
                // On record means on the disk: the operator's message is
                // what a power cut in the next seconds must not take.
                crate::durable::sync_data().await;
                Some(id)
            }
            Ok(false) => None,
            Err(e) => {
                tracing::warn!(target: "sessions", session = %name, "the turn was not put on record at its start: {e}");
                None
            }
        }
    }

    /// A model call of the open turn `id` completed: its record takes the
    /// reply so far.
    pub async fn progress_open_turn(&self, name: &str, id: &str, text: &str) {
        let written = self
            .rewrite_meta(name, |meta| {
                if let Some(open) = meta.open_turns.iter_mut().find(|open| open.id == id) {
                    open.text = text.to_string();
                    open.calls = open.calls.saturating_add(1);
                    open.updated_at = Utc::now();
                }
            })
            .await;
        match written {
            Ok(_) => crate::durable::sync_data().await,
            Err(e) => {
                tracing::warn!(target: "sessions", session = %name, "the open turn's record was not brought up to date: {e}");
            }
        }
    }

    /// Remove the record of the open turn `id`: the turn ended and nothing
    /// was saved of it by the write that would have removed it.
    pub async fn close_open_turn(&self, name: &str, id: &str) {
        if let Err(e) = self.rewrite_meta(name, |meta| meta.open_turns.retain(|open| open.id != id)).await {
            tracing::warn!(target: "sessions", session = %name, "the open turn's record was not removed: {e}");
        }
    }

    /// Mark the session detached. The manager's active session is the
    /// caller's to clear (`SessionManager::clear_active`).
    pub async fn detach(&self, name: &str) -> Result<()> {
        self.update_state(name, SessionState::Detached).await
    }

    /// Mark an existing session active in the store and load its history.
    /// The manager's `active_session` is the caller's to set, once this
    /// returned the history (#59: no lock on the manager across the round
    /// trips, and nothing to undo when the load fails).
    ///
    /// A soft-deleted session is refused here, whatever the caller checked:
    /// made active, it would keep its `deleted_at` stamps and its TTL, and
    /// would be reaped while in use. `/sessions restore` is the way back.
    pub async fn reattach(&self, name: &str) -> Result<Vec<Message>> {
        if let Some(meta) = self.get_meta(name).await?
            && let Some(refusal) = reattach_refusal(name, &meta)
        {
            anyhow::bail!(refusal);
        }
        self.update_state(name, SessionState::Active).await?;
        self.load_history(name).await
    }

    /// Mark the session closed. The manager's active session is the
    /// caller's to clear (`SessionManager::clear_active`).
    pub async fn close(&self, name: &str) -> Result<()> {
        self.update_state(name, SessionState::Closed).await
    }

    /// Soft-delete a session: stamp `deleted_at` (+ the operator's reason
    /// on the meta doc), schedule WardSONDB TTL reaping
    /// ([`SESSION_DELETE_RETENTION_DAYS`]) on all three of its collections,
    /// and detach it from the active world. Recoverable via [`Self::restore`]
    /// until the TTL worker reaps the docs; the boot-time
    /// `migrations::sweep_reaped_sessions` drops the emptied collections
    /// afterwards (TTL reaps docs, never collections).
    /// The manager's runtime state of the session is the caller's to drop
    /// (`SessionManager::forget`).
    pub async fn soft_delete(&self, name: &str, reason: &str) -> Result<()> {
        let stamp = Utc::now().to_rfc3339();
        let found = self
            .rewrite_meta(name, |m| apply_soft_delete(m, reason, &stamp))
            .await?;
        if !found {
            anyhow::bail!("session '{}' has no meta doc to delete", name);
        }

        // Best-effort per step from here (warn, don't fail): the meta
        // rewrite above is the authoritative Deleted marker — a partially
        // stamped session still hides correctly and reaps whatever was
        // stamped; the ghost sweep only drops collections whose meta AND
        // history docs are both gone.
        let meta_coll = format!("sessions.{}.meta", name);
        let history_coll = format!("sessions.{}.history", name);
        let summary_coll = format!("sessions.{}.summary", name);

        self.patch_deleted_at(&history_coll, Some(&stamp)).await;
        let mut ttl_colls = vec![meta_coll, history_coll];
        if self.db.collection_exists(&summary_coll).await.unwrap_or(false) {
            self.patch_deleted_at(&summary_coll, Some(&stamp)).await;
            ttl_colls.push(summary_coll);
        }
        for coll in &ttl_colls {
            if let Err(e) = self
                .db
                .set_ttl(coll, SESSION_DELETE_RETENTION_DAYS, "deleted_at")
                .await
            {
                tracing::warn!(target: "sessions", collection = %coll, error = %e,
                    "TTL scheduling failed — session stays hidden but won't auto-reap");
            }
        }
        Ok(())
    }

    /// Undo a soft delete during the grace period: clear the stamps and
    /// return the session `Detached`. Errors if the meta doc is already
    /// gone (TTL-reaped — nothing left to restore). The TTL config is
    /// deliberately left in place: docs without a `deleted_at` stamp never
    /// match the reaper's cutoff, and a future delete of the same name
    /// reuses it.
    pub async fn restore(&self, name: &str) -> Result<()> {
        let found = self.rewrite_meta(name, apply_restore).await?;
        if !found {
            anyhow::bail!(
                "session '{}' has no meta doc — already reaped, nothing to restore",
                name
            );
        }
        let history_coll = format!("sessions.{}.history", name);
        let summary_coll = format!("sessions.{}.summary", name);
        self.patch_deleted_at(&history_coll, None).await;
        if self.db.collection_exists(&summary_coll).await.unwrap_or(false) {
            self.patch_deleted_at(&summary_coll, None).await;
        }
        Ok(())
    }

    /// Stamp (or clear, with `None`) `deleted_at` on a collection's
    /// canonical single doc. Best-effort: an absent collection/doc is fine
    /// (a session may have no summary), and the meta doc remains the
    /// authoritative deletion marker either way.
    async fn patch_deleted_at(&self, collection: &str, stamp: Option<&str>) {
        let doc = match self.db.query(collection, &history_query_body()).await {
            Ok(docs) => docs.into_iter().next(),
            Err(e) => {
                tracing::debug!(target: "sessions", collection = %collection, error = %e,
                    "deleted_at patch skipped (query failed)");
                return;
            }
        };
        let Some(doc) = doc else { return };
        let Some(id) = doc.get("_id").or(doc.get("id")).and_then(|v| v.as_str()) else {
            return;
        };
        if let Err(e) = self
            .db
            .patch_document(collection, id, &deleted_at_patch(stamp))
            .await
        {
            tracing::warn!(target: "sessions", collection = %collection, error = %e,
                "deleted_at patch failed");
        }
    }

    /// Every session's meta, and nothing of its history: one read per
    /// session. Attach and [`Self::get_most_recent_active`] run on every
    /// connection and stay on this; the turn counts that
    /// `list_with_counts` adds cost a history fetch per session.
    pub async fn list(&self) -> Result<Vec<SessionMeta>> {
        Ok(self.list_docs().await?.into_iter().map(|(_, _, m)| m).collect())
    }

    /// `list()` plus the stored-doc address per meta, so callers that
    /// write back (the `list_with_counts` backfill) can target the
    /// WardSONDB document. The doc id is the server-assigned `_id`
    /// (falling back to `id` per the append_turn pattern) — NOT
    /// `SessionMeta.id`, which is an internal uuid.
    async fn list_docs(&self) -> Result<Vec<(String, Option<String>, SessionMeta)>> {
        let collections = self.db.list_collections().await?;
        let mut sessions = Vec::new();

        for col in collections {
            if col.starts_with("sessions.") && col.ends_with(".meta") {
                let results = self.db.query(&col, &history_query_body()).await?;
                for doc in results {
                    let doc_id = doc
                        .get("_id")
                        .or(doc.get("id"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    if let Ok(meta) = serde_json::from_value::<SessionMeta>(doc) {
                        sessions.push((col.clone(), doc_id, meta));
                    }
                }
            }
        }

        Ok(sessions)
    }

    /// `list()` with `turn_count` guaranteed `Some` on every returned meta,
    /// sorted most-recently-active first (the operator-facing listing
    /// order — both the `/sessions` slash output and the chat-mobile
    /// sessions sheet render this vec as-is). Metas already stamped
    /// (created or appended-to post-fix) pass through; unstamped pre-fix
    /// metas get the count derived from their history doc, and the derived
    /// value is backfilled onto the stored meta fire-and-forget
    /// (spawn_access_touches precedent; `patch_document` so a concurrent
    /// `append_turn` full-doc update can't be clobbered on other
    /// fields). A failed derivation displays as 0 but is NOT backfilled —
    /// never persist a guess.
    pub async fn list_with_counts(&self) -> Result<Vec<SessionMeta>> {
        let mut out = Vec::new();
        for (meta_collection, doc_id, mut meta) in self.list_docs().await? {
            if meta.turn_count.is_none() {
                match self.fetch_turn_count(&meta.name).await {
                    Ok(n) => {
                        meta.turn_count = Some(n);
                        if let Some(id) = doc_id {
                            Self::spawn_turn_count_backfill(
                                self.db.clone(),
                                meta_collection,
                                id,
                                n,
                            );
                        }
                    }
                    Err(_) => meta.turn_count = Some(0),
                }
            }
            out.push(meta);
        }
        sort_by_last_active_desc(&mut out);
        Ok(out)
    }

    /// Count the turns in a session's canonical history doc (raw JSON
    /// `turns` array length — robust to legacy format_version 1 shapes
    /// that `SessionHistory` deserialization would reject).
    async fn fetch_turn_count(&self, name: &str) -> Result<u32> {
        let collection = format!("sessions.{}.history", name);
        let results = self.db.query(&collection, &history_query_body()).await?;
        Ok(results
            .into_iter()
            .next()
            .and_then(|doc| doc.get("turns").and_then(|t| t.as_array()).map(|a| a.len()))
            .unwrap_or(0) as u32)
    }

    /// Fire-and-forget: persist a derived turn count onto a pre-fix meta
    /// doc so subsequent listings skip the history fetch.
    fn spawn_turn_count_backfill(
        db: WardsonDbClient,
        meta_collection: String,
        doc_id: String,
        count: u32,
    ) {
        tokio::spawn(async move {
            let patch = serde_json::json!({ "turn_count": count });
            if let Err(e) = db.patch_document(&meta_collection, &doc_id, &patch).await {
                tracing::debug!(
                    target: "sessions",
                    collection = %meta_collection,
                    error = %e,
                    "turn_count backfill patch failed (will retry on next listing)"
                );
            }
        });
    }

    /// Read one session's meta doc. `Ok(None)` when the collection is
    /// missing/empty or the doc doesn't deserialize (same tolerance as
    /// `list`). Query body = `history_query_body()` — meta collections
    /// follow the same one-doc-per-session model.
    pub async fn get_meta(&self, name: &str) -> Result<Option<SessionMeta>> {
        let meta_collection = format!("sessions.{}.meta", name);
        let results = self.db.query(&meta_collection, &history_query_body()).await?;
        Ok(results
            .into_iter()
            .next()
            .and_then(|doc| serde_json::from_value::<SessionMeta>(doc).ok()))
    }

    pub async fn get_most_recent_active(&self) -> Result<Option<SessionMeta>> {
        // `list()`, not `list_with_counts()`: see there.
        let sessions = self.list().await?;
        Ok(sessions
            .into_iter()
            .filter(|s| s.state == SessionState::Active || s.state == SessionState::Detached)
            .max_by_key(|s| s.last_active))
    }

    async fn update_state(&self, name: &str, state: SessionState) -> Result<()> {
        self.rewrite_meta(name, |meta| {
            meta.state = state;
            meta.last_active = Utc::now();
        })
        .await?;
        Ok(())
    }

    /// Read-modify-write one session's meta doc. Returns whether a doc was
    /// found and rewritten (`false` = collection empty/missing — e.g. a
    /// TTL-reaped soft-deleted session). Shared by the state flips and the
    /// soft-delete/restore transitions.
    async fn rewrite_meta(
        &self,
        name: &str,
        f: impl FnOnce(&mut SessionMeta),
    ) -> Result<bool> {
        let lock = self.write_lock(name);
        let _held = lock.lock().await;
        self.rewrite_meta_locked(name, f).await
    }

    /// The meta read-modify-write itself; the caller holds the session's
    /// write lock (`rewrite_meta`, `append_turn`).
    async fn rewrite_meta_locked(
        &self,
        name: &str,
        f: impl FnOnce(&mut SessionMeta),
    ) -> Result<bool> {
        let meta_collection = format!("sessions.{}.meta", name);
        let results = self
            .db
            .query(&meta_collection, &history_query_body())
            .await?;
        if let Some(doc) = results.into_iter().next() {
            let id = doc
                .get("_id")
                .or(doc.get("id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if let Some(id) = id {
                let mut meta: SessionMeta = serde_json::from_value(doc)?;
                f(&mut meta);
                self.db
                    .update(&meta_collection, &id, &serde_json::to_value(&meta)?)
                    .await?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Why a session cannot be made the active one, when it cannot.
pub(crate) fn reattach_refusal(name: &str, meta: &SessionMeta) -> Option<String> {
    (meta.state == SessionState::Deleted).then(|| {
        format!(
            "Session '{name}' is deleted and in its grace period. \
             Restore it with /sessions restore {name}."
        )
    })
}

#[cfg(test)]
mod append_turn_tests {
    //! #59: a turn is one history write and one meta write, under the
    //! session's lock.
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn data(v: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "meta": {}, "data": v}))
    }

    /// A store holding session `s` with one earlier message, answering
    /// every PUT.
    async fn session_store() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/sessions.s.history/query"))
            .respond_with(data(json!([{
                "_id": "h1", "session_name": "s", "format_version": 2,
                "turns": [{"role": "user", "content": "earlier"}]
            }])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/sessions.s.meta/query"))
            .respond_with(data(json!([{
                "_id": "m1", "id": "m1", "name": "s", "state": "Active",
                "created_at": "2026-10-01T00:00:00Z", "last_active": "2026-10-01T00:00:00Z"
            }])))
            .mount(&server)
            .await;
        Mock::given(method("PUT")).respond_with(data(json!({}))).mount(&server).await;
        server
    }

    async fn puts(server: &MockServer) -> Vec<(String, serde_json::Value)> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| {
                (
                    format!("PUT {}", r.url.path()),
                    serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn a_turn_is_one_history_write_and_one_meta_write() {
        let server = session_store().await;
        let mgr = SessionManager::new(WardsonDbClient::from_url(&server.uri()));
        let at = DateTime::parse_from_rfc3339("2026-10-29T10:00:00Z").unwrap().with_timezone(&Utc);

        let held = mgr
            .append_turn("s", &[Message::user("q"), Message::assistant("a")], Some(at), None, None)
            .await
            .expect("saved");
        assert_eq!(held, Some(3), "the history's length with the turn: the earlier message and the two");

        let writes = puts(&server).await;
        let paths: Vec<&str> = writes.iter().map(|w| w.0.as_str()).collect();
        assert_eq!(paths, ["PUT /sessions.s.history/docs/h1", "PUT /sessions.s.meta/docs/m1"]);
        let turns = writes[0].1["turns"].as_array().expect("turns");
        let rows: Vec<(&str, &str)> = turns
            .iter()
            .map(|t| (t["role"].as_str().unwrap(), t["content"].as_str().unwrap()))
            .collect();
        assert_eq!(rows, [("user", "earlier"), ("user", "q"), ("assistant", "a")]);
        assert_eq!(writes[1].1["turn_count"], json!(3));
        assert_eq!(writes[1].1["events_seen_at"], json!("2026-10-29T10:00:00Z"));
        assert_eq!(writes[1].1["state"], json!("Active"));
    }

    /// A saved turn leaves the last request its model read on the session's
    /// one record, in the write that stamps the turn: how large it was and
    /// whose count that is. A model that counted nothing, and a turn that
    /// names none, leave what is there; a session without one has no such
    /// field.
    #[tokio::test]
    async fn a_saved_turn_keeps_the_last_request_its_model_read() {
        use crate::provider::context::{self, LastRequest};
        const SESSION: &str = "sessions-test-last-request";
        const MODEL: &str = "sessions-test-model-that-counts";
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let store = SessionManager::new(db).store();
        store.create(SESSION).await.unwrap();
        let turn = [Message::user("q"), Message::assistant("a")];
        let record = || mem.docs(&format!("sessions.{SESSION}.meta"))[0].get("last_request").cloned();

        let began = Utc::now();
        store.append_turn(SESSION, &turn, None, None, Some((MODEL, began))).await.unwrap();
        assert_eq!(record(), None, "its server counted nothing yet");
        context::note(SESSION, MODEL, 1_200);
        store.append_turn(SESSION, &turn, None, None, Some((MODEL, began))).await.unwrap();
        assert_eq!(record(), Some(json!({"tokens": 1_200, "model": MODEL})));
        assert_eq!(store.get_meta(SESSION).await.unwrap().unwrap().last_request, Some(LastRequest { tokens: 1_200, model: MODEL.to_string(), window: None, refused: false }));

        context::note(SESSION, MODEL, 4_800);
        for led_by in [None, Some(("sessions-test-model-that-counts-nothing", began))] {
            store.append_turn(SESSION, &turn, None, None, led_by).await.unwrap();
            assert_eq!(record(), Some(json!({"tokens": 1_200, "model": MODEL})), "{led_by:?}");
        }
        store.append_turn(SESSION, &turn, None, None, Some((MODEL, began))).await.unwrap();
        assert_eq!(record(), Some(json!({"tokens": 4_800, "model": MODEL})), "the last request, not the first");
        assert_eq!(store.get_meta(SESSION).await.unwrap().unwrap().turn_count, Some(10), "beside what a turn stamps");

        // Another model took the session further, and the first one leads
        // again: a turn whose call it answered nothing to leaves the later
        // count, and does not put its own of long ago back.
        const FURTHER: &str = "sessions-test-model-that-took-it-further";
        context::note(SESSION, FURTHER, 9_600);
        store.append_turn(SESSION, &turn, None, None, Some((FURTHER, began))).await.unwrap();
        let again = Utc::now();
        store.append_turn(SESSION, &turn, None, None, Some((MODEL, again))).await.unwrap();
        assert_eq!(record(), Some(json!({"tokens": 9_600, "model": FURTHER})));
        context::note(SESSION, MODEL, 9_100);
        store.append_turn(SESSION, &turn, None, None, Some((MODEL, again))).await.unwrap();
        assert_eq!(record(), Some(json!({"tokens": 9_100, "model": MODEL})), "its next count is the last one, smaller or not");

        // A record from before the field reads as one without it.
        let before: SessionMeta = serde_json::from_value(json!({"id": "m1", "name": "s", "state": "Active", "created_at": "2026-10-01T00:00:00Z", "last_active": "2026-10-01T00:00:00Z"})).unwrap();
        assert_eq!(before.last_request, None);
        assert!(serde_json::to_value(&before).unwrap().get("last_request").is_none(), "absent, not null");
    }

    #[tokio::test]
    async fn a_history_that_cannot_be_written_leaves_the_meta_alone() {
        let server = session_store().await;
        Mock::given(method("PUT"))
            .and(path("/sessions.s.history/docs/h1"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(1)
            .mount(&server)
            .await;
        let mgr = SessionManager::new(WardsonDbClient::from_url(&server.uri()));

        let err = mgr
            .append_turn("s", &[Message::user("q"), Message::assistant("a")], Some(Utc::now()), None, None)
            .await
            .expect_err("the history write failed");
        assert!(matches!(err, SessionError::Io(_)), "{err}");
        let paths: Vec<String> = puts(&server).await.into_iter().map(|w| w.0).collect();
        assert_eq!(paths, ["PUT /sessions.s.history/docs/h1"], "no meta write after a failed history write");
    }

    /// A document of 16 MiB is the largest the database takes, and a history
    /// is one: that refusal says the session is full, and not that the
    /// database failed.
    #[tokio::test]
    async fn a_history_too_large_for_the_database_says_that_the_session_is_full() {
        let server = session_store().await;
        Mock::given(method("PUT"))
            .and(path("/sessions.s.history/docs/h1"))
            .respond_with(ResponseTemplate::new(413))
            .with_priority(1)
            .mount(&server)
            .await;
        let mgr = SessionManager::new(WardsonDbClient::from_url(&server.uri()));

        let err = mgr.append_turn("s", &[Message::user("q"), Message::assistant("a")], None, None, None).await.expect_err("too large");
        assert!(matches!(&err, SessionError::Full(name) if name == "s"), "{err}");
        assert_eq!(puts(&server).await.len(), 1, "no meta write after it");
    }

    #[tokio::test]
    async fn an_append_waits_for_the_sessions_lock() {
        let server = session_store().await;
        let mgr = Arc::new(SessionManager::new(WardsonDbClient::from_url(&server.uri())));
        let lock = mgr.write_lock("s");
        let held = lock.lock().await;

        let writer = Arc::clone(&mgr);
        let task = tokio::spawn(async move { writer.append_turn("s", &[Message::user("q")], None, None, None).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            server.received_requests().await.unwrap_or_default().is_empty(),
            "nothing reaches the store while another writer holds the session"
        );

        drop(held);
        task.await.unwrap().expect("saved once the lock is free");
        assert_eq!(puts(&server).await.len(), 2);
    }

    /// The session of an epoch is the brain's to make: its name begins
    /// with a prefix no session of the operator's has, so every way an
    /// operator makes a session (`/new`, an attach that creates one, the
    /// `CreateSession` RPC: all through `create`) refuses such a name
    /// before the database is asked anything. The brain's own call makes
    /// it, with the tag that says which epoch it is of; an ordinary
    /// session's document has no such field, and one from before the field
    /// reads as none.
    #[tokio::test]
    async fn a_session_named_like_an_epochs_is_refused_to_the_operator() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
        Mock::given(method("POST")).respond_with(data(json!({"_id": "new"}))).mount(&server).await;
        let store = SessionManager::new(WardsonDbClient::from_url(&server.uri())).store();

        for name in ["epoch-3f9a1c2e77b0", "epoch-", "epoch-mine"] {
            let err = store.create(name).await.expect_err("an epoch's name is not the operator's").to_string();
            assert_eq!(err, format!("'{name}' is not a name for a session of yours: a name that begins with 'epoch-' is the session of an epoch"));
        }
        assert!(server.received_requests().await.unwrap_or_default().is_empty(), "refused before the database is asked");
        // A name that only holds the word is an ordinary one.
        for name in ["epochs", "my-epoch-1", "Epoch-1"] {
            store.create(name).await.unwrap_or_else(|e| panic!("{name}: {e}"));
        }

        let tag = EpochTag { id: "3f9a1c2e77b0".into(), role: crate::swarm::Role::Member, came_from: Some("main".into()), ended: None, paused: false, led: None };
        let meta = store.create_for_epoch(tag.clone()).await.expect("the brain makes an epoch's session");
        assert_eq!((meta.name.as_str(), meta.epoch.as_ref()), ("epoch-3f9a1c2e77b0", Some(&tag)));

        let written: Vec<(String, serde_json::Value)> = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with(".meta/docs"))
            .map(|r| (r.url.path().to_string(), serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null)))
            .collect();
        let of = |name: &str| written.iter().find(|(path, _)| path == &format!("/sessions.{name}.meta/docs")).map(|(_, doc)| doc.clone()).unwrap_or_else(|| panic!("{name}'s meta was written: {written:?}"));
        assert_eq!(of("epoch-3f9a1c2e77b0")["epoch"], json!({"id": "3f9a1c2e77b0", "role": "member", "came_from": "main"}), "what is unset is not written");
        assert!(of("epochs").get("epoch").is_none(), "an ordinary session has no tag");

        // The tag reads back, and a document from before it reads as an ordinary session.
        let read: SessionMeta = serde_json::from_value(of("epoch-3f9a1c2e77b0")).unwrap();
        assert_eq!(read.epoch, Some(tag));
        let paused = EpochTag { id: "a".into(), role: crate::swarm::Role::Leader, came_from: None, ended: Some("voided".into()), paused: true, led: None };
        assert_eq!(serde_json::to_value(&paused).unwrap(), json!({"id": "a", "role": "leader", "ended": "voided", "paused": true}));
        assert_eq!(serde_json::from_value::<EpochTag>(json!({"id": "a", "role": "leader", "ended": "voided", "paused": true})).unwrap(), paused);
        let before: SessionMeta = serde_json::from_value(json!({"id": "m1", "name": "s", "state": "Active", "created_at": "2026-10-01T00:00:00Z", "last_active": "2026-10-01T00:00:00Z"})).unwrap();
        assert!(before.epoch.is_none());
    }

    /// What an epoch's session says of its epoch is changed in place: the
    /// session keeps its one meta document, and everything else of it
    /// stands. An ordinary session has nothing to change and is left as it
    /// is, and so says the answer; a session that is not there is an error.
    #[tokio::test]
    async fn an_epochs_tag_is_changed_in_the_sessions_one_document() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let store = SessionManager::new(db).store();
        store.create("main").await.unwrap();
        let tag = EpochTag { id: "3f9a1c2e77b0".into(), role: crate::swarm::Role::Member, came_from: Some("main".into()), ended: None, paused: false, led: None };
        let made = store.create_for_epoch(tag.clone()).await.unwrap();

        assert!(store.retag_epoch("epoch-3f9a1c2e77b0", |tag| tag.paused = true).await.unwrap());
        let meta = store.get_meta("epoch-3f9a1c2e77b0").await.unwrap().expect("the session's meta");
        assert_eq!(meta.epoch, Some(EpochTag { paused: true, ..tag.clone() }));
        assert_eq!((meta.id, meta.state, meta.turn_count, meta.provider), (made.id, SessionState::Active, Some(0), made.provider));
        assert_eq!(mem.docs("sessions.epoch-3f9a1c2e77b0.meta").len(), 1, "one document, rewritten");
        assert!(store.retag_epoch("epoch-3f9a1c2e77b0", |tag| tag.came_from = None).await.unwrap());
        assert_eq!(store.get_meta("epoch-3f9a1c2e77b0").await.unwrap().unwrap().epoch, Some(EpochTag { paused: true, came_from: None, ..tag }));

        let before = mem.docs("sessions.main.meta");
        assert!(!store.retag_epoch("main", |tag| tag.paused = true).await.unwrap(), "an ordinary session has no tag to change");
        assert_eq!(mem.docs("sessions.main.meta"), before, "and stands as it was");
        assert!(store.retag_epoch("epoch-0000", |tag| tag.paused = true).await.is_err());
    }

    /// #59: the handlers do their round trips on `store()`, so a session
    /// is created, read and written while another task holds the
    /// manager's write lock, which is held for in-memory state alone.
    #[tokio::test]
    async fn a_store_handle_works_while_the_manager_is_write_locked() {
        let server = session_store().await;
        Mock::given(method("GET"))
            .and(path("/sessions.s.meta"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/sessions.s.history"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST")).respond_with(data(json!({"_id": "new"}))).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/config.system/docs/config"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let mgr = Arc::new(tokio::sync::RwLock::new(SessionManager::new(WardsonDbClient::from_url(
            &server.uri(),
        ))));
        let store = mgr.read().await.store();
        let writer = mgr.write().await;

        let created = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            store.session_exists("s").await.expect("checked");
            store.create("s").await.expect("created");
            store.append_turn("s", &[Message::user("q")], None, None, None).await.expect("written")
        })
        .await;
        assert!(created.is_ok(), "the store handle waited for the manager's lock");
        drop(writer);
    }
}

#[cfg(test)]
mod format_version_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pre_v7_doc_without_format_version_defaults_to_legacy_marker() {
        let raw = json!({
            "session_name": "old-session",
            "turns": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
            ],
        });
        let h: SessionHistory = serde_json::from_value(raw).unwrap();
        assert_eq!(
            h.format_version, 1,
            "legacy docs (no format_version field) must deserialize to 1"
        );
        assert!(
            h.format_version < CURRENT_SESSION_FORMAT,
            "legacy marker must be strictly below CURRENT_SESSION_FORMAT"
        );
    }

    #[test]
    fn post_v7_doc_round_trips_format_version() {
        let h = SessionHistory {
            session_name: "new-session".into(),
            format_version: CURRENT_SESSION_FORMAT,
            turns: vec![],
        };
        let serialized = serde_json::to_value(&h).unwrap();
        assert_eq!(serialized["format_version"], CURRENT_SESSION_FORMAT);
        let restored: SessionHistory = serde_json::from_value(serialized).unwrap();
        assert_eq!(restored.format_version, CURRENT_SESSION_FORMAT);
    }

    #[test]
    fn explicitly_stamped_legacy_format_version_deserializes() {
        // Matches what run_v7_native_tools writes when stamping
        // pre-migration sessions.
        let raw = json!({
            "session_name": "stamped",
            "format_version": 1,
            "turns": [],
        });
        let h: SessionHistory = serde_json::from_value(raw).unwrap();
        assert_eq!(h.format_version, 1);
    }
}

#[cfg(test)]
mod history_query_tests {
    // Relocated from tools/sessions.rs with its builder (session-ux-fixes
    // wave); the assertions are unchanged — the body shape is load-bearing
    // for the FIX-5 canonical-first-doc guarantee.
    use super::history_query_body;
    use serde_json::json;

    #[test]
    fn history_body_limit_10_oldest_first() {
        let body = history_query_body();
        assert_eq!(body["limit"], json!(10));
        assert_eq!(body["sort"], json!([{"_created_at": "asc"}]));
    }
}

/// What a new session records of the stored configuration: the active
/// provider, and the model that provider is configured with. Display
/// metadata only: the resolvers of the turn path own the request-time id.
/// (Until 2026-11-22 a session created under Ollama, LM Studio or a native
/// model recorded Anthropic's model here: only Gemini's was its own.)
fn recorded_of(cfg: &crate::config::SystemConfig) -> (String, String) {
    (cfg.api_provider.clone(), crate::config::stored_model_display(&cfg.api_provider, cfg))
}

#[cfg(test)]
mod recorded_model_tests {
    use super::*;
    use crate::config::SystemConfig;
    use crate::provider::ProviderKind;

    /// A new session records the provider it is created under and that
    /// provider's own model: a session on a local model does not carry the
    /// name of a hosted one the operator chose some other day.
    #[test]
    fn a_new_session_records_the_model_of_the_provider_it_is_created_under() {
        let mut cfg = SystemConfig::boot_fallback(String::new(), "UTC".to_string());
        cfg.anthropic_model = Some("fable-5".to_string());
        cfg.gemini_model = Some("gemini-4-carbon".to_string());
        cfg.openai_model = Some("gpt-6.3-astra".to_string());
        cfg.openai_compat.ollama_model = "qwen3.8:27b".to_string();
        cfg.openai_compat.lm_studio_model = "qwen/qwen3.8-27b".to_string();
        cfg.openai_compat.native_model = "qwen3.8-27b".to_string();
        for kind in ProviderKind::ALL {
            let its_own = match kind {
                ProviderKind::Anthropic => "fable-5",
                ProviderKind::Gemini => "gemini-4-carbon",
                ProviderKind::OpenAi => "gpt-6.3-astra",
                ProviderKind::Ollama => "qwen3.8:27b",
                ProviderKind::LmStudio => "qwen/qwen3.8-27b",
                ProviderKind::Native => "qwen3.8-27b",
            };
            cfg.api_provider = kind.as_str().to_string();
            assert_eq!(recorded_of(&cfg), (kind.as_str().to_string(), its_own.to_string()), "{kind:?}");
        }
        // No model chosen yet on a preset: the preset's name, never
        // another provider's model.
        cfg.openai_compat.ollama_model.clear();
        cfg.api_provider = ProviderKind::Ollama.as_str().to_string();
        assert_eq!(recorded_of(&cfg).1, "ollama");
    }
}

#[cfg(test)]
mod turn_count_meta_tests {
    //! Serde shape of the additive `SessionMeta.turn_count` field. The
    //! stamp-on-append and derive-and-backfill paths need a live
    //! WardSONDB, so they are QEMU-verified rather than unit-tested.
    use super::*;
    use serde_json::json;

    fn pre_fix_meta_json() -> serde_json::Value {
        json!({
            "id": "0e0f9c1a-aaaa-bbbb-cccc-000000000001",
            "name": "main",
            "state": "Active",
            "created_at": "2026-05-01T00:00:00Z",
            "last_active": "2026-07-01T00:00:00Z",
            "provider": "anthropic",
        })
    }

    #[test]
    fn pre_fix_meta_without_turn_count_deserializes_to_none() {
        let meta: SessionMeta = serde_json::from_value(pre_fix_meta_json()).unwrap();
        assert_eq!(
            meta.turn_count, None,
            "missing turn_count must read as None so list_with_counts knows to derive it"
        );
    }

    #[test]
    fn stamped_turn_count_round_trips() {
        let mut meta: SessionMeta = serde_json::from_value(pre_fix_meta_json()).unwrap();
        meta.turn_count = Some(42);
        let serialized = serde_json::to_value(&meta).unwrap();
        assert_eq!(serialized["turn_count"], json!(42));
        let restored: SessionMeta = serde_json::from_value(serialized).unwrap();
        assert_eq!(restored.turn_count, Some(42));
    }

    #[test]
    fn none_turn_count_is_absent_from_serialized_meta() {
        // skip_serializing_if keeps pre-fix doc shapes byte-stable when a
        // meta is round-tripped without ever being stamped (e.g.
        // update_state on a legacy session).
        let meta: SessionMeta = serde_json::from_value(pre_fix_meta_json()).unwrap();
        let serialized = serde_json::to_value(&meta).unwrap();
        assert!(
            serialized.get("turn_count").is_none(),
            "None must serialize to an absent field, not null"
        );
    }
}

#[cfg(test)]
mod list_order_tests {
    //! Ordering contract of the operator-facing session listing
    //! (list_with_counts sorts through this helper; the /sessions
    //! output and the chat-mobile sheet render the vec as-is).
    use super::*;
    use serde_json::json;

    fn meta(name: &str, last_active: &str) -> SessionMeta {
        serde_json::from_value(json!({
            "id": format!("uuid-{name}"),
            "name": name,
            "state": "Detached",
            "created_at": "2026-05-01T00:00:00Z",
            "last_active": last_active,
        }))
        .unwrap()
    }

    #[test]
    fn most_recently_active_sorts_first() {
        // Incoming order is collection-name alphabetical — the exact
        // shape list_docs produces.
        let mut sessions = vec![
            meta("alpha", "2026-07-01T00:00:00Z"),
            meta("beta", "2026-07-11T09:00:00Z"),
            meta("main", "2026-07-10T12:00:00Z"),
        ];
        sort_by_last_active_desc(&mut sessions);
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["beta", "main", "alpha"]);
    }

    #[test]
    fn equal_timestamps_keep_alphabetical_tie_break() {
        // Stable sort: identical last_active preserves the incoming
        // (alphabetical) order, so the listing stays deterministic.
        let mut sessions = vec![
            meta("apple", "2026-07-11T09:00:00Z"),
            meta("banana", "2026-07-11T09:00:00Z"),
            meta("cherry", "2026-07-12T09:00:00Z"),
        ];
        sort_by_last_active_desc(&mut sessions);
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["cherry", "apple", "banana"]);
    }
}

#[cfg(test)]
mod staged_file_tests {
    use super::*;

    fn upload(path: &str) -> crate::media::text::TextUpload {
        crate::media::text::TextUpload {
            name: path.rsplit('/').next().unwrap().to_string(),
            path: std::path::PathBuf::from(path),
            bytes: 3,
            media_type: "text/plain".into(),
        }
    }

    #[test]
    fn a_staged_file_is_listed_once_and_drained_once() {
        let mut mgr = SessionManager::new(WardsonDbClient::from_url("http://127.0.0.1:1"));
        assert_eq!(mgr.stage_file("s", upload("/embra/workspace/uploads/a.txt")), 1);
        assert_eq!(mgr.stage_file("s", upload("/embra/workspace/uploads/b.txt")), 2);
        // The same path again replaces its entry instead of adding one.
        assert_eq!(mgr.stage_file("s", upload("/embra/workspace/uploads/a.txt")), 2);
        assert_eq!(mgr.staged_files("s").len(), 2);
        assert!(mgr.staged_files("other").is_empty());
        let taken = mgr.take_staged_files("s");
        assert_eq!(taken.len(), 2);
        assert!(mgr.staged_files("s").is_empty());
        assert!(mgr.take_staged_files("s").is_empty());
    }
}

#[cfg(test)]
mod briefing_attempt_cooldown_tests {
    //! Verifies the runtime `briefing_attempts` map that backs the
    //! resume-briefing attempt cooldown (session-ux-fixes). The full
    //! gate (idle check + cooldown + synthetic dispatch) depends on a
    //! live WardSONDB and LLM provider, so it is QEMU-verified.
    use super::*;
    use std::time::Duration;

    fn mgr() -> SessionManager {
        // Dummy client — never connected; these tests don't touch the DB.
        SessionManager::new(WardsonDbClient::from_url("http://127.0.0.1:1"))
    }

    #[test]
    fn unknown_session_is_never_recent() {
        let m = mgr();
        assert!(
            !m.briefing_attempt_recent("main", Duration::from_secs(3600)),
            "a session with no recorded attempt must not be suppressed"
        );
    }

    #[test]
    fn recorded_attempt_is_recent_within_a_large_window() {
        let mut m = mgr();
        m.record_briefing_attempt("main");
        assert!(
            m.briefing_attempt_recent("main", Duration::from_secs(3600)),
            "an attempt recorded just now must be inside a 1h window"
        );
    }

    #[test]
    fn recorded_attempt_is_stale_under_a_zero_window() {
        let mut m = mgr();
        m.record_briefing_attempt("main");
        assert!(
            !m.briefing_attempt_recent("main", Duration::ZERO),
            "elapsed() >= 0 must never be < a zero cooldown — the window boundary is exclusive"
        );
    }

    #[test]
    fn attempts_are_per_session() {
        let mut m = mgr();
        m.record_briefing_attempt("a");
        assert!(m.briefing_attempt_recent("a", Duration::from_secs(3600)));
        assert!(
            !m.briefing_attempt_recent("b", Duration::from_secs(3600)),
            "recording session 'a' must not suppress session 'b'"
        );
    }
}

#[cfg(test)]
mod soft_delete_tests {
    //! Pure-transition + shape guards for the TTL soft-delete (no DB mock
    //! in this crate — contracts enforced at the pure-fn level, the
    //! turn_count/list_order pattern).
    use super::*;
    use serde_json::json;

    fn live_meta() -> SessionMeta {
        serde_json::from_value(json!({
            "id": "uuid-x",
            "name": "proj",
            "state": "Active",
            "created_at": "2026-05-01T00:00:00Z",
            "last_active": "2026-07-10T00:00:00Z",
            "turn_count": 4,
        }))
        .unwrap()
    }

    #[test]
    fn deleted_fields_default_none_on_pre_fix_docs() {
        let m = live_meta();
        assert_eq!(m.deleted_at, None);
        assert_eq!(m.deleted_reason, None);
        // And they stay off the wire while None (byte-stability for live
        // session docs — the turn_count skip_serializing precedent).
        let v = serde_json::to_value(&m).unwrap();
        assert!(v.get("deleted_at").is_none());
        assert!(v.get("deleted_reason").is_none());
    }

    #[test]
    fn a_deleted_session_is_not_made_active_and_a_restored_one_is() {
        let mut m = live_meta();
        assert_eq!(reattach_refusal("proj", &m), None);

        apply_soft_delete(&mut m, "superseded by v2", "2026-07-16T12:00:00+00:00");
        let refusal = reattach_refusal("proj", &m).expect("a deleted session is refused");
        assert!(refusal.contains("/sessions restore proj"), "{refusal}");

        apply_restore(&mut m);
        assert_eq!(reattach_refusal("proj", &m), None);
    }

    #[test]
    fn soft_delete_transition_stamps_and_hides() {
        let mut m = live_meta();
        let before = m.last_active;
        apply_soft_delete(&mut m, "superseded by v2", "2026-07-16T12:00:00+00:00");
        assert_eq!(m.state, SessionState::Deleted);
        assert_eq!(m.deleted_at.as_deref(), Some("2026-07-16T12:00:00+00:00"));
        assert_eq!(m.deleted_reason.as_deref(), Some("superseded by v2"));
        // last_active deliberately untouched — restore keeps true recency.
        assert_eq!(m.last_active, before);
    }

    #[test]
    fn restore_is_the_exact_inverse_to_detached() {
        let mut m = live_meta();
        apply_soft_delete(&mut m, "why", "2026-07-16T12:00:00+00:00");
        apply_restore(&mut m);
        assert_eq!(m.state, SessionState::Detached);
        assert_eq!(m.deleted_at, None);
        assert_eq!(m.deleted_reason, None);
    }

    #[test]
    fn deleted_at_patch_shapes() {
        // Stamp form — the TTL field the reaper cuts on.
        assert_eq!(
            deleted_at_patch(Some("2026-07-16T12:00:00+00:00")),
            json!({ "deleted_at": "2026-07-16T12:00:00+00:00" })
        );
        // Null form (restore) — never matches the type-bracketed $lt
        // string cutoff, so it is as safe as an absent field.
        assert_eq!(deleted_at_patch(None), json!({ "deleted_at": null }));
    }

    #[test]
    fn deleted_state_roundtrips_and_is_excluded_from_most_recent_active() {
        let mut m = live_meta();
        apply_soft_delete(&mut m, "r", "2026-07-16T12:00:00+00:00");
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["state"], json!("Deleted"));
        let back: SessionMeta = serde_json::from_value(v).unwrap();
        assert_eq!(back.state, SessionState::Deleted);
        // The get_most_recent_active filter shape: Deleted is neither
        // Active nor Detached.
        assert!(back.state != SessionState::Active && back.state != SessionState::Detached);
    }
}

#[cfg(test)]
mod staged_media_tests {
    use super::*;
    use crate::media::{MediaMeta, MediaOrigin};

    fn meta(id: &str) -> MediaMeta {
        MediaMeta {
            id: id.into(),
            file: format!("{id}.png"),
            media_type: "image/png".into(),
            width: 2,
            height: 2,
            byte_size: 70,
            name: "a.png".into(),
            origin: MediaOrigin::Attached,
            session: "s".into(),
            created_at: String::new(),
            sha256: String::new(),
            provider: None,
            model: None,
        }
    }

    #[test]
    fn staged_media_is_per_session_deduped_and_drained_once() {
        let mut mgr = SessionManager::new(WardsonDbClient::from_url("http://localhost:1"));
        assert_eq!(mgr.stage_media("alpha", meta("att-20260820T153012Z-00000001")), 1);
        assert_eq!(mgr.stage_media("alpha", meta("att-20260820T153012Z-00000002")), 2);
        // Re-staging the same id replaces, never duplicates.
        assert_eq!(mgr.stage_media("alpha", meta("att-20260820T153012Z-00000001")), 2);
        assert_eq!(mgr.stage_media("beta", meta("att-20260820T153012Z-00000003")), 1);
        assert_eq!(mgr.staged_media("alpha").len(), 2);
        assert_eq!(mgr.staged_media("beta").len(), 1);
        assert!(mgr.staged_media("gamma").is_empty());
        // Switching sessions keeps the staging keyed to its own session.
        let taken = mgr.take_staged_media("alpha");
        assert_eq!(taken.len(), 2);
        assert!(mgr.staged_media("alpha").is_empty());
        assert_eq!(mgr.staged_media("beta").len(), 1);
        assert!(mgr.take_staged_media("alpha").is_empty(), "drained once");
    }
}

/// Why a name of the operator's is refused that begins as an epoch's
/// session does.
pub(crate) fn reserved_for_an_epoch(name: &str) -> String {
    format!("'{name}' is not a name for a session of yours: a name that begins with '{}' is the session of an epoch", crate::swarm::SESSION_PREFIX)
}

/// A session name becomes a collection name and a URL path segment:
/// `[A-Za-z0-9][A-Za-z0-9_-]{0,63}`. Checked once, when the session is
/// created; a name that already exists in the database is read as it is.
pub fn valid_session_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "'{name}' is not a session name: letters, digits, '_' and '-', starting with a letter or a digit, at most 64 characters"
        ))
    }
}

#[cfg(test)]
mod name_tests {
    use super::valid_session_name;

    #[test]
    fn a_session_name_is_a_collection_segment() {
        for ok in ["main", "learning", "test", "cron", "ops", "new-session", "research", "monitoring", "code-review-debug_v11", "a", "A1"] {
            assert!(valid_session_name(ok).is_ok(), "{ok}");
        }
        let long = "x".repeat(65);
        for bad in ["", "a b", "a/b", "..", "-x", "_x", "a.b", "a#b", "état", long.as_str()] {
            assert!(valid_session_name(bad).is_err(), "{bad:?}");
        }
    }
}
