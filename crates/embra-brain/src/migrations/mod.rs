use anyhow::Result;
use chrono::Utc;
use tracing::{error, info, warn};

use crate::db::{WardsonDbClient, WardsonDbError};

mod supersession;

/// The version the ladder in `run_migrations` ends on
/// (`the_ladder_ends_on_the_current_schema_version`).
///
/// A change of on-disk shape raises it by one and adds a step: a new
/// collection, a field whose meaning or type changes, a document that has
/// to be rewritten. A new field that old documents simply lack does not —
/// it is read with a serde default. What has to hold on every boot,
/// whatever the version (indexes, retention, the identity projection, the
/// seed packs), is in the tail below the ladder and has no version.
const CURRENT_SCHEMA_VERSION: u32 = 14;

/// Where the brain leaves its one-line reason when it refuses to start;
/// embrad folds it into the halt reason on STATE and prints it on the
/// console (`supervisor::refusal_of`).
pub const REFUSAL_PATH: &str = "/embra/ephemeral/embra-brain.refusal";

/// The refusal for a knowledge graph a newer release wrote: this build
/// reads schema `mine`, the ledger says `found`. Nothing is changed, and
/// the two ways out are named: boot the newer release, or restore the
/// snapshot that release took before it first ran.
pub fn schema_ahead_refusal(found: i32, mine: u32, version: &str) -> String {
    format!(
        "the knowledge graph on DATA is at schema {found}, written by a newer embraOS than v{version} (which reads schema {mine}). Nothing was changed. Boot the newer release from the boot menu, or choose Backup and restore → Restore and pick the newest pre- snapshot, taken before that release first ran"
    )
}

/// Run all pending migrations. Each migration is idempotent.
pub async fn run_migrations(db: &WardsonDbClient) -> Result<()> {
    // Ensure system.migrations collection exists
    if !db.collection_exists("system.migrations").await.unwrap_or(false) {
        db.create_collection("system.migrations").await?;
    }

    let current_version = get_schema_version(db).await?;
    info!("Current schema version: {}, target: {}", current_version, CURRENT_SCHEMA_VERSION);

    // A ledger ahead of this build: an older release booted onto data a
    // newer one migrated (a rollback). No step of the ladder and nothing of
    // the unversioned tail runs — `ensure_config_version` would patch the
    // stored version down — and the refusal is left where embrad reads it.
    if current_version > CURRENT_SCHEMA_VERSION as i32 {
        let reason = schema_ahead_refusal(current_version, CURRENT_SCHEMA_VERSION, env!("CARGO_PKG_VERSION"));
        if let Err(e) = embra_boot::whole::write(std::path::Path::new(REFUSAL_PATH), reason.as_bytes()) {
            warn!("the refusal could not be written to {REFUSAL_PATH}: {e}");
        }
        anyhow::bail!("embra-brain refused to start: {reason}");
    }

    if current_version < 0 {
        // v0: cleanup phantom data from BUG-001
        run_v0_cleanup(db).await?;
        set_schema_version(db, 0).await?;
    }

    if current_version < 1 {
        // v1: ensure baseline collections exist
        run_v1_baseline(db).await?;
        set_schema_version(db, 1).await?;
    }

    if current_version < 2 {
        // v2: consolidation log collection
        run_v2_consolidation(db).await?;
        set_schema_version(db, 2).await?;
    }

    if current_version < 3 {
        // v3: migrate singleton documents to well-known _id values
        run_v3_singleton_ids(db).await?;
        set_schema_version(db, 3).await?;
    }

    if current_version < 4 {
        // v4: TTL policies for auto-cleanup
        run_v4_ttl_policies(db).await?;
        set_schema_version(db, 4).await?;
    }

    if current_version < 5 {
        // v5: knowledge graph — new collections, indexes, tag array migration, KG config
        run_v5_knowledge_graph(db).await?;
        set_schema_version(db, 5).await?;
    }

    if current_version < 6 {
        // v6: expression panel (EXPR-01) — singleton ui.expression
        run_v6_expression_panel(db).await?;
        set_schema_version(db, 6).await?;
    }

    if current_version < 7 {
        // v7 (NATIVE-TOOLS-01): migrate crons to {command_name, command_args}
        // and stamp format_version: 1 on pre-migration sessions (legacy,
        // read-only post-v7). New sessions created post-migration write
        // format_version: 2.
        run_v7_native_tools(db).await?;
        set_schema_version(db, 7).await?;
    }

    if current_version < 8 {
        // v8: reset tools.turn_trace after the Embra_Debug #44 fix. Pre-fix
        // docs were persisted with `turn_index = history.len()` (message
        // count, incrementing by 2 per logical turn). Post-fix docs use
        // `history.len() / 2` (logical turn count). Mixing both schemes in a
        // single collection means `turn_trace back=1` can return documents
        // from a wrong turn (even-value hit under the new math that actually
        // belongs to a different turn) or empty (odd-value miss). Since
        // these are diagnostic logs with no downstream referents, a one-shot
        // clear is simpler than trying to re-label.
        run_v8_turn_trace_reset(db).await?;
        set_schema_version(db, 8).await?;
    }

    if current_version < 9 {
        // v9 (GEMINI-PROVIDER-01): stamp pluggable-provider defaults on
        // existing config.system + sessions.<name>.meta docs so the
        // post-v9 code paths that read api_provider / meta.provider
        // see consistent values everywhere.
        run_v9_pluggable_provider(db).await?;
        set_schema_version(db, 9).await?;
    }

    if current_version < 10 {
        // v10 (Sprint 4 D2): backfill per-provider API key fields on
        // config.system from the legacy `api_key` + `api_provider`
        // pair. Pre-D2, only one key was stored at a time; switching
        // providers required re-running the wizard. Post-D2, the
        // wizard and /provider --setup populate per-provider fields
        // so /provider <kind> switches can pick the right one
        // without losing the other.
        run_v10_per_provider_keys(db).await?;
        set_schema_version(db, 10).await?;
    }

    if current_version < 11 {
        // v11 (Sprint 5 OPENAI-COMPAT-PROVIDER-01): stamp empty
        // `openai_compat: {ollama_endpoint, ollama_model,
        // lm_studio_endpoint, lm_studio_model}` on existing
        // config.system docs. Pre-v11 docs deserialize fine via
        // #[serde(default)], but stamping the field on disk makes it
        // visible to operators inspecting the doc directly. No
        // session-doc walk needed — pre-v11 sessions are always
        // anthropic / gemini and naturally remain so.
        run_v11_openai_compat(db).await?;
        set_schema_version(db, 11).await?;
    }

    if current_version < 12 {
        // v12 (embra-guardian-v1): dynamic-tool manifest collection.
        run_v12_guardian(db).await?;
        set_schema_version(db, 12).await?;
    }

    if current_version < 13 {
        // v13 (kg-native-identity): identity-graph projection collection.
        // Harmless-empty on legacy instances — graph mode is detected by
        // the sealed soul's format marker, never by collection existence.
        run_v13_identity_graph(db).await?;
        set_schema_version(db, 13).await?;
    }

    if current_version < 14 {
        // v14: a `superseded_by` field becomes a declared `supersedes` edge
        // (`supersession.rs`). Recorded only when every field was handled:
        // a transient error leaves it for the next boot, and a second run
        // changes nothing.
        if supersession::run_v14_supersession(db).await {
            set_schema_version(db, 14).await?;
        } else {
            warn!("Migration v14 did not finish; the next boot runs it again");
        }
    }

    // Hot-path index assertions ride EVERY boot, after the versioned ladder
    // (unversioned on purpose — see ensure_hot_path_indexes).
    ensure_hot_path_indexes(db).await;

    // The plan and task collections — every boot (see
    // ensure_tool_collections); the tools probe for them no more.
    ensure_tool_collections(db).await;

    // Retention policies — every boot as well (see ensure_ttl_policies).
    ensure_ttl_policies(db).await;

    // The stored configuration's version — every boot (see
    // ensure_config_version), and the phase that build belongs to; each
    // patched only when it differs.
    ensure_config_version(db).await;

    // Identity-projection reconcile — also every boot, unversioned (the
    // sealed doc is the source of truth forever; insert-missing-only, so a
    // healthy boot costs two reads + a count). No-op on legacy flat souls.
    crate::identity_graph::project::ensure_identity_projection(db).await;

    // Seed-knowledge reconcile — every boot, unversioned: a missing node
    // is inserted by _id, a node the pack changed is revised in place when
    // the operator never edited it (an edit sticks; `seed.rs::node_revision`),
    // a deleted pack-listed node comes back, an edge the pack no longer
    // lists goes. Writes memory.semantic/procedural + memory.edges only —
    // NEVER identity.graph (its reconcile above counts that collection
    // unfiltered). Warn-don't-fail, no `?`.
    crate::knowledge::seed::ensure_seed_knowledge(db).await;

    // Shadowed-duplicate healing runs BEFORE the reaped-session sweep so a
    // half-deleted duplicate pair (canonical stamped Deleted + shadowed
    // live dup) resolves into a clean single-doc session before any reap
    // reasoning sees it.
    dedupe_session_docs(db).await;

    // A turn that was running when the process ended left a record on its
    // session: it is written into the session as a turn cut by a restart.
    // After the dedupe, which leaves each session its one meta document,
    // and before the brain listens, so every record found is a dead one.
    crate::sessions::open_turn::recover(db).await;

    // Ghost-sweep for TTL-reaped soft-deleted sessions — also every boot.
    sweep_reaped_sessions(db).await;

    info!("Migrations complete. Schema version: {}", CURRENT_SCHEMA_VERSION);
    Ok(())
}

/// In canonical (oldest-first) order, every doc after the first is a
/// shadowed duplicate: no canonical read (`history_query_body` first-doc)
/// ever returns it, so removing it changes nothing observable except
/// un-duplicating the listing (which pushes every meta doc it finds).
fn shadowed_duplicates(docs: &[serde_json::Value]) -> &[serde_json::Value] {
    if docs.len() <= 1 { &[] } else { &docs[1..] }
}

/// Heal duplicate session docs left by the historical unguarded `create`
/// (a `/new` for an existing name appended a second meta + history doc).
/// Keeps the canonical first doc per collection, deletes the shadowed
/// rest. Every boot, warn-don't-fail; loops per collection because the
/// canonical query window is 10 docs (a no-progress pass breaks so a
/// failing delete can't spin).
async fn dedupe_session_docs(db: &WardsonDbClient) {
    let collections = match db.list_collections().await {
        Ok(c) => c,
        Err(e) => {
            warn!("Session-doc dedupe skipped (list_collections failed): {}", e);
            return;
        }
    };
    for coll in collections {
        let is_session_doc_coll = coll.starts_with("sessions.")
            && (coll.ends_with(".meta") || coll.ends_with(".history"));
        if !is_session_doc_coll {
            continue;
        }
        loop {
            let docs = match db.query(&coll, &crate::sessions::doc_ids_query()).await {
                Ok(d) => d,
                Err(_) => break,
            };
            let dups = shadowed_duplicates(&docs);
            if dups.is_empty() {
                break;
            }
            let mut deleted = 0usize;
            for dup in dups {
                let Some(id) = dup.get("_id").or(dup.get("id")).and_then(|v| v.as_str()) else {
                    continue;
                };
                match db.delete(&coll, id).await {
                    Ok(_) => {
                        deleted += 1;
                        info!("Session-doc dedupe: removed shadowed duplicate {} from {}", id, coll);
                    }
                    Err(e) => {
                        warn!("Session-doc dedupe: delete {} from {} failed: {}", id, coll, e);
                    }
                }
            }
            if deleted == 0 {
                break; // no progress — retry next boot rather than spin
            }
        }
    }
}

/// A session's collections are reap residue exactly when BOTH canonical
/// docs are gone: WardSONDB's TTL worker reaps the `deleted_at`-stamped
/// docs of a soft-deleted session but never drops collections, and the
/// name-pattern session listings would enumerate the empty ghosts forever.
/// Either doc present = live, mid-create, or still in the grace period —
/// never drop.
fn session_is_reaped(meta_doc_present: bool, history_doc_present: bool) -> bool {
    !meta_doc_present && !history_doc_present
}

/// Drop the collection residue of TTL-reaped soft-deleted sessions with the
/// tool calls they left on record (`sessions::removed`), and go through the
/// steps of every deletion whose session is still there once more, wherever
/// it was cut (`SessionStore::schedule_reaping`). Runs
/// on every boot beside `ensure_hot_path_indexes`; warn-don't-fail. Costs
/// one single-doc query per session (only deleted ones pay more). Drop
/// order is summary → history → meta LAST: the loop keys on `.meta`
/// collections, so a crash mid-sweep leaves the meta collection behind
/// and the next boot retries (meta-first would strand the siblings).
///
/// Each collection's TTL policy is deleted BEFORE the collection: the
/// server keeps a dropped collection's policy and refuses to delete it
/// once the collection is gone, and its TTL worker then errors on the
/// ghost every tick (Embra#15: ~130 lines a minute from the policies of
/// reaped sessions). A failed policy delete keeps the collection, and the
/// `.meta` retry key, for the next boot. Guards in `reaped_sweep_tests`.
async fn sweep_reaped_sessions(db: &WardsonDbClient) {
    let collections = match db.list_collections().await {
        Ok(c) => c,
        Err(e) => {
            warn!("Reaped-session sweep skipped (list_collections failed): {}", e);
            return;
        }
    };
    for coll in collections {
        let Some(name) = coll
            .strip_prefix("sessions.")
            .and_then(|r| r.strip_suffix(".meta"))
        else {
            continue;
        };
        let history_coll = format!("sessions.{}.history", name);
        let mark = deletion_mark(db, &coll).await;
        if let Some(Mark::Deleted(stamp)) = &mark {
            let store = crate::sessions::SessionManager::new(db.clone()).store();
            // A release up to v0.38.0 scheduled the record's removal whether
            // its history was marked or not.
            if let Err(e) = store.keep_record(name).await {
                warn!("Reaped-session sweep: the retention of {} could not be taken off: {}", coll, e);
            }
            store.schedule_reaping(name, stamp).await;
        }
        // A query error reads as "present" — conservative: never drop on
        // uncertainty.
        let meta_present = mark != Some(Mark::Gone);
        if meta_present {
            continue;
        }
        let history_present = doc_present(db, &history_coll).await;
        if !session_is_reaped(meta_present, history_present) {
            continue;
        }
        // Its tool calls first: the collections, empty as they are, say that
        // there was a session of this name, and the next boot tries again as
        // long as they stand.
        if let Err(e) = crate::sessions::removed::remove_calls(db, name, None).await {
            warn!("Reaped-session sweep: the tool calls of '{}' could not be removed (retrying next boot): {}", name, e);
            continue;
        }
        let summary_coll = format!("sessions.{}.summary", name);
        let mut all_dropped = true;
        for target in [&summary_coll, &history_coll, &coll] {
            if let Err(e) = db.delete_ttl(target).await {
                warn!(
                    "Reaped-session sweep: TTL policy delete on {} failed (retrying next boot): {}",
                    target, e
                );
                all_dropped = false;
                break; // the collection and its policy stay together
            }
            if let Err(e) = db.drop_collection(target).await {
                warn!("Reaped-session sweep: drop {} failed (retrying next boot): {}", target, e);
                all_dropped = false;
                break; // keep .meta alive as the retry key
            }
        }
        if all_dropped {
            info!("Reaped-session sweep: dropped collections of TTL-reaped session '{}'", name);
        }
    }
}

/// What a session's record says of a deletion.
#[derive(Debug, PartialEq, Eq)]
enum Mark {
    /// There is no such document.
    Gone,
    /// It is there, and no deletion's.
    Unmarked,
    /// Deleted at this time.
    Deleted(String),
}

/// `None` where the document cannot be read.
async fn deletion_mark(db: &WardsonDbClient, collection: &str) -> Option<Mark> {
    let docs = db.query(collection, &crate::sessions::deletion_mark_query()).await.ok()?;
    Some(match docs.first() {
        None => Mark::Gone,
        Some(doc) => doc["deleted_at"].as_str().map_or(Mark::Unmarked, |stamp| Mark::Deleted(stamp.to_string())),
    })
}

/// True when the collection's canonical single doc exists. Errors read as
/// present (see sweep).
async fn doc_present(db: &WardsonDbClient, collection: &str) -> bool {
    match db
        .query(collection, &crate::sessions::doc_ids_query())
        .await
    {
        Ok(docs) => !docs.is_empty(),
        Err(_) => true,
    }
}

/// Hot-path secondary indexes as `(collection, create_index body)`, and
/// the boot-path ones the reconciles need (second and third entries).
///
/// idx_edge_source_id (single-field `source_id`): the traversal source arm
/// queries eq `{source_id, source_collection}` (`traversal.rs`). WardSONDB
/// builds with the F2 planner fix refuse to serve single-field lookups from
/// compound indexes (compounds exclude docs missing any component field),
/// so without a real single-field index every hop's source arm plans as a
/// full memory.edges scan. The target arm already rides the single-field
/// `idx_edge_target` (v5).
fn hot_path_index_specs() -> Vec<(&'static str, serde_json::Value)> {
    // NEVER add a single-field `edge_type` index here (or anywhere).
    // WardSONDB's And-planner tries filter children in ALPHABETICAL key
    // order and `edge_type` sorts before source_id/target_id — with such an
    // index, the partitioned hop arms' `edge_type $in/$nin` would plan as
    // IndexIn over WHOLE type buckets (same_session ≈ 150k+ docs at
    // production scale) with the node id demoted to post-filter, replanning
    // every traversal hop into a bucket scan. The arms only get their
    // indexed id lookup + type post-filter today because no such index
    // exists. Tripwire: `no_single_field_edge_type_index_on_memory_edges`.
    vec![
        (
            "memory.edges",
            serde_json::json!({"name": "idx_edge_source_id", "field": "source_id"}),
        ),
        // Boot path, not hot path: the identity reconcile counts its edges
        // by `metadata.origin`, and the seed reconcile counts and reads each
        // pack's edges by `metadata.origin` + `metadata.pack`, on every boot.
        // Without an index each was a full scan of memory.edges — 431k
        // documents, ~0.9 s each, nine or ten per boot (Embra#15). The
        // planner serves the alphabetically-first indexed key of an AND and
        // `metadata.origin` sorts before `metadata.pack`; no hot-path edge
        // filter carries a `metadata.*` key, so this index cannot take a
        // traversal hop the way an `edge_type` one would. Guard:
        // `the_boot_reconcile_edge_filters_lead_with_the_indexed_key`.
        (
            "memory.edges",
            serde_json::json!({"name": "idx_edge_metadata_origin", "field": "metadata.origin"}),
        ),
        // Every read surface asks for the declared supersessions
        // (`knowledge::supersession`): enrichment on each turn that injects
        // a node, the query, traversal, recall and link-candidate replies.
        // Only `supersedes` edges carry the marker, so the index holds the
        // declarations and nothing else. Looked up by the printed ids
        // instead, through `idx_edge_target`, 1,000 nodes read 176,866
        // edges on the 2026-10-11 backup; this index answers in one hop. No
        // hop or reconcile filter carries the key, so it serves nothing
        // else, and `metadata.origin` still sorts first in the reconcile's.
        (
            "memory.edges",
            serde_json::json!({"name": "idx_edge_supersession", "field": "metadata.supersession"}),
        ),
        // The same reconcile's per-pack node count and revision read filter
        // the node collections by `{origin, pack}`.
        (
            "memory.semantic",
            serde_json::json!({"name": "idx_semantic_origin", "field": "origin"}),
        ),
        (
            "memory.procedural",
            serde_json::json!({"name": "idx_procedural_origin", "field": "origin"}),
        ),
        // The turn-trace reads — `turn_trace`'s `{session, turn_index}` and
        // the session search's `{session}`, both sorted with a limit —
        // scanned the whole collection (E2E 27 after Embra#15: slow-query
        // lines on a tool collection that grows with every tool call).
        // `session` sorts before `turn_index`, so one single-field index
        // serves both. The collection is created on the first dispatch;
        // `ensure_hot_path_indexes` creates it first when it is missing.
        (
            "tools.turn_trace",
            serde_json::json!({"name": "idx_turn_trace_session", "field": "session"}),
        ),
        // The web console's Tools tab reads the record back newest first
        // (`ListToolCalls`, `tool_calls::list_query_body`): sorted by
        // `started_at` under a limit, paged with `started_at $lt`. The
        // index serves every page that is asked for by its time: an older
        // one by its end, the newest among the last days first
        // (`tool_calls::read_page`), as the swarm turn's read is
        // (`tool_calls::lately_query_body`). Only where the last days do not
        // fill the newest page is it asked for with no filter, and a query
        // without one reads the whole collection.
        (
            "tools.turn_trace",
            serde_json::json!({"name": "idx_turn_trace_started_at", "field": "started_at"}),
        ),
        // Every operator turn asks for the cron runs since its watermark
        // (`sessions::events`), sorted by `started_at` with a limit, and
        // `cron_list runs=N` reads per job. The collection is created on
        // the first fire; the boot creates it first when it is missing.
        (
            crate::tools::cron::CRON_RUNS,
            serde_json::json!({"name": "idx_cron_runs_started_at", "field": "started_at"}),
        ),
    ]
}


/// Assert hot-path indexes exist — warn-don't-fail, runs on every boot.
///
/// Deliberately NOT a versioned migration: pre-F2 WardSONDB builds
/// misdetect a single-field create shadowed by a compound index as a
/// duplicate (409, which `create_index` treats as idempotent success), so a
/// one-shot migration would record itself applied with the index never
/// created — and never re-run once a fixed server build arrives.
/// Re-asserting per boot self-heals across server upgrades; on pre-F2
/// builds the missing index is harmless (that planner still serves the
/// lookup from a `source_id`-leading compound).
/// The collections the plan, task and cron tools write: `plans`, `tasks`
/// and `crons`.
pub(crate) const TOOL_COLLECTIONS: [&str; 3] = ["plans", "tasks", "crons"];

/// Create the tool collections when they are missing, on every boot and
/// unversioned like the index assertions: the v1 baseline created `plans`
/// and `tasks` once per instance, and every `plan`, `tasks` and `task_add`
/// call probed for them again (#37). `crons` was in no baseline: the cron
/// tools created it on first use, and the cron tick, which only reads it,
/// warned at every tick on an instance where no cron tool had ever run
/// (found on the rebuild of 2026-10-30). A collection that cannot be
/// ensured is logged; the tool's own write then says what is wrong.
async fn ensure_tool_collections(db: &WardsonDbClient) {
    for name in TOOL_COLLECTIONS {
        if let Err(e) = ensure_collection(db, name).await {
            warn!("collection {name} not ensured at boot: {e}");
        }
    }
}

async fn ensure_hot_path_indexes(db: &WardsonDbClient) {
    for (collection, body) in hot_path_index_specs() {
        let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        // A collection that is created lazily (tools.turn_trace, on the
        // first dispatch) is created here first, so a fresh instance gets
        // its index at boot rather than a warning at every boot until then.
        if !db.collection_exists(collection).await.unwrap_or(true)
            && let Err(e) = db.create_collection(collection).await
        {
            warn!(
                "Hot-path index {} on {}: the collection could not be created (continuing without it): {}",
                name, collection, e
            );
            continue;
        }
        match db.create_index(collection, &body).await {
            Ok(_) => info!("Hot-path index {} on {} ensured", name, collection),
            Err(e) => warn!(
                "Hot-path index {} on {} failed (continuing without it): {}",
                name, collection, e
            ),
        }
    }
}

/// Retention policies asserted on every boot: (collection, days, field).
/// A document is removed once `field` is older than `days`.
fn ttl_policy_specs() -> Vec<(&'static str, u64, &'static str)> {
    vec![
        (
            "reminders",
            crate::tools::REMINDER_RETENTION_DAYS,
            crate::tools::REMINDER_TTL_FIELD,
        ),
        (
            crate::tools::cron::CRON_RUNS,
            crate::tools::cron::CRON_RUN_RETENTION_DAYS,
            crate::tools::cron::CRON_RUN_TTL_FIELD,
        ),
    ]
}

/// Assert the retention policies — warn-don't-fail, runs on every boot.
///
/// Not a versioned migration, for the reason the hot-path indexes are not:
/// a one-shot step that fails quietly records itself applied and never runs
/// again (v4 logged a failed `set_ttl` and went on), and one that fails
/// loudly stops the brain at boot over a cleanup policy. Setting a policy
/// replaces the one stored, so this is idempotent, and the policy it sets
/// is the more lenient one: a reminder is created before it is due, so
/// nothing is removed earlier than v4's policy removed it.
async fn ensure_ttl_policies(db: &WardsonDbClient) {
    for (collection, days, field) in ttl_policy_specs() {
        match db.set_ttl(collection, days, field).await {
            Ok(()) => info!(
                "Retention on {}: {} days after {} — ensured",
                collection, days, field
            ),
            Err(e) => warn!(
                "Retention on {} could not be set (the stored policy stays): {}",
                collection, e
            ),
        }
    }
}

/// The stored configuration's `version` is the build the OS runs under
/// (F-7). A long-lived instance carried its creation-time string across
/// image rebuilds — `0.5.0-phase1` on a `0.19.0-phase1` binary — because
/// nothing at boot wrote the document: `load_config` refreshes the value in
/// memory and `save_config` stamps it on every write, so the document only
/// caught up when an operator next changed a setting. This step brings the
/// document itself current on the first boot of a new build, so a reader
/// of the document never sees a version that disagrees with the binary.
/// `deployment_mode`, the phase that build belongs to
/// (`config::DEPLOYMENT_MODE`), is the second field of the kind: it was a
/// literal, and a document read `phase1` under a Phase 2 build.
///
/// Every boot, unversioned, for the reason the retention policies are: the
/// running build is not a fact a one-shot step can record. Idempotent — a
/// current document is read and left alone, and one patch carries the
/// fields that differ and no other. No document (the first boot, before the
/// wizard) is nothing to refresh; a failure is logged and never stops the
/// boot, since the configuration in memory is right regardless.
async fn ensure_config_version(db: &WardsonDbClient) {
    let doc = match db.read("config.system", "config").await {
        Ok(doc) => doc,
        Err(e) => {
            if matches!(
                e.downcast_ref::<crate::db::WardsonDbError>(),
                Some(crate::db::WardsonDbError::DocumentNotFound { .. })
            ) {
                tracing::debug!("No stored configuration yet; nothing to refresh");
            } else {
                warn!("Config version not checked: {}", e);
            }
            return;
        }
    };
    let mut patch = serde_json::Map::new();
    let mut moved = Vec::new();
    for (field, running) in [("version", env!("CARGO_PKG_VERSION")), ("deployment_mode", crate::config::DEPLOYMENT_MODE)] {
        let stored = doc.get(field).and_then(|v| v.as_str()).unwrap_or("");
        if stored != running {
            patch.insert(field.to_string(), serde_json::json!(running));
            moved.push(format!("{field} {stored} → {running}"));
        }
    }
    if patch.is_empty() {
        return;
    }
    let moved = moved.join(", ");
    match db.patch_document("config.system", "config", &serde_json::Value::Object(patch)).await {
        Ok(()) => info!("Config refreshed to the running build: {}", moved),
        Err(e) => warn!("Config not refreshed to the running build (the document keeps what it had: {}): {}", moved, e),
    }
}

#[cfg(test)]
mod config_version_tests {
    use super::ensure_config_version;
    use crate::config::DEPLOYMENT_MODE;
    use crate::db::WardsonDbClient;
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The phase every stored document carried, whatever build ran.
    const STALE_PHASE: &str = "phase1";

    fn stored(version: &str, phase: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "meta": {},
            "data": {"_id": "config", "name": "Embra", "version": version, "deployment_mode": phase}
        }))
    }

    /// One boot of the step against a stored document, with the one patch
    /// it must send; `None` for a document that must be left alone.
    async fn run_against(answer: ResponseTemplate, patch: Option<serde_json::Value>) {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(answer).mount(&server).await;
        match patch {
            Some(body) => {
                Mock::given(method("PATCH"))
                    .and(path("/config.system/docs/config"))
                    .and(body_json(body))
                    .respond_with(done())
                    .expect(1)
                    .mount(&server)
                    .await;
            }
            None => {
                Mock::given(method("PATCH"))
                    .and(path("/config.system/docs/config"))
                    .respond_with(done())
                    .expect(0)
                    .mount(&server)
                    .await;
            }
        }
        ensure_config_version(&WardsonDbClient::from_url(&server.uri())).await;
        // A patch with any other body matches no mock: the step logs the
        // 404 and the expectation of one matching request fails here.
        server.verify().await;
    }

    fn done() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": {}, "meta": {}}))
    }

    /// F-7: a document carrying another build's string is patched to the
    /// running build — the one field, exactly once.
    #[tokio::test]
    async fn a_stale_version_is_patched_to_the_running_build() {
        run_against(stored("0.5.0-phase1", DEPLOYMENT_MODE), Some(json!({"version": env!("CARGO_PKG_VERSION")}))).await;
    }

    /// The phase is patched the same way: a document that says `phase1`
    /// under this build gets the build's, and the version it already has
    /// is not sent again.
    #[tokio::test]
    async fn a_stale_deployment_mode_is_patched_to_the_builds_phase() {
        assert_ne!(DEPLOYMENT_MODE, STALE_PHASE, "the stored value has to differ from the build's for this to prove anything");
        run_against(stored(env!("CARGO_PKG_VERSION"), STALE_PHASE), Some(json!({"deployment_mode": DEPLOYMENT_MODE}))).await;
    }

    /// The document of an instance updated from an earlier release is
    /// behind in both: one patch carries both fields.
    #[tokio::test]
    async fn a_document_behind_in_both_fields_is_patched_once_with_both() {
        run_against(
            stored("0.23.0-phase1", STALE_PHASE),
            Some(json!({"version": env!("CARGO_PKG_VERSION"), "deployment_mode": DEPLOYMENT_MODE})),
        )
        .await;
    }

    /// A current document is left alone, and so is a first boot with none.
    #[tokio::test]
    async fn a_current_or_absent_document_is_not_written() {
        for answer in [stored(env!("CARGO_PKG_VERSION"), DEPLOYMENT_MODE), ResponseTemplate::new(404)] {
            run_against(answer, None).await;
        }
    }
}

#[cfg(test)]
mod schema_ahead_tests {
    use super::{CURRENT_SCHEMA_VERSION, run_migrations, schema_ahead_refusal};
    use crate::db::WardsonDbClient;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn the_refusal_names_both_schemas_the_release_and_the_restore_entry() {
        let r = schema_ahead_refusal(15, 14, "0.23.0-phase1");
        assert!(r.contains("schema 15"));
        assert!(r.contains("reads schema 14"));
        assert!(r.contains("v0.23.0-phase1"));
        assert!(r.contains("Backup and restore"));
        assert!(r.contains("pre- snapshot"));
        assert!(r.contains("Nothing was changed"));
    }

    /// A ledger ahead of this build stops `run_migrations` at once: no
    /// write follows the read of the ledger.
    #[tokio::test]
    async fn a_schema_ahead_of_this_release_stops_the_boot_before_the_ladder() {
        let server = MockServer::start().await;
        let ahead = CURRENT_SCHEMA_VERSION + 1;
        Mock::given(method("GET"))
            .and(path("/system.migrations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "meta": {}, "data": {"name": "system.migrations"}})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/system.migrations/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "meta": {},
                "data": [{"_id": "m", "schema_version": ahead, "applied_at": "2026-11-05T00:00:00Z", "embraos_version": "9.9.9"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH")).respond_with(ResponseTemplate::new(200)).expect(0).mount(&server).await;
        Mock::given(method("PUT")).respond_with(ResponseTemplate::new(200)).expect(0).mount(&server).await;
        let err = run_migrations(&WardsonDbClient::from_url(&server.uri())).await.unwrap_err().to_string();
        assert!(err.contains(&format!("schema {ahead}")), "{err}");
        assert!(err.contains("refused to start"), "{err}");
        server.verify().await;
    }
}

#[cfg(test)]
mod ladder_tests {
    use super::CURRENT_SCHEMA_VERSION;

    /// The constant is what the log calls the target; the steps carry their
    /// number as a literal. A step added without the constant, or the
    /// constant raised without a step, shows here.
    #[test]
    fn the_ladder_ends_on_the_current_schema_version() {
        let source = include_str!("mod.rs");
        // Spelled in two pieces so this test does not read itself.
        let call = ["set_schema_version(db", ", "].concat();
        let steps: Vec<u32> = source
            .match_indices(&call)
            .filter_map(|(at, _)| {
                let rest = &source[at + call.len()..];
                rest[..rest.find(')')?].trim().parse().ok()
            })
            .collect();
        assert_eq!(steps.iter().max(), Some(&CURRENT_SCHEMA_VERSION), "{steps:?}");
        // One step per version, none skipped, none twice.
        let expected: Vec<u32> = (0..=CURRENT_SCHEMA_VERSION).collect();
        assert_eq!(steps, expected);
    }
}

#[cfg(test)]
mod ttl_policy_tests {
    use super::ttl_policy_specs;

    /// The policy that lost reminders counted from `created_at`. The field
    /// must be the one a reminder is DUE at, and must be one it carries
    /// (`tools::reminder_tests::a_reminder_outlives_its_own_wait`).
    #[test]
    fn reminders_are_kept_until_after_they_are_due() {
        let specs = ttl_policy_specs();
        let reminders: Vec<_> = specs.iter().filter(|(c, _, _)| *c == "reminders").collect();
        assert_eq!(reminders.len(), 1, "one policy per collection");
        let (_, days, field) = reminders[0];
        assert_eq!(*field, "trigger_at");
        assert_ne!(*field, "created_at");
        // The database refuses a retention of zero days.
        assert!(*days >= 1);
        assert_eq!(*days, 7);
    }

    #[test]
    fn cron_runs_are_kept_thirty_days_after_they_started() {
        let specs = ttl_policy_specs();
        let runs: Vec<_> = specs.iter().filter(|(c, _, _)| *c == "cron_runs").collect();
        assert_eq!(runs.len(), 1, "one policy per collection");
        let (_, days, field) = runs[0];
        assert_eq!(*field, "started_at");
        assert_eq!(*days, 30);
    }
}

#[cfg(test)]
mod dedupe_tests {
    use super::shadowed_duplicates;
    use serde_json::json;

    /// Canonical-first survives; everything after it is shadowed. Empty
    /// and single-doc collections are untouched.
    #[test]
    fn keeps_canonical_first_only() {
        assert!(shadowed_duplicates(&[]).is_empty());
        let one = vec![json!({"_id": "a"})];
        assert!(shadowed_duplicates(&one).is_empty());
        let three = vec![json!({"_id": "a"}), json!({"_id": "b"}), json!({"_id": "c"})];
        let dups = shadowed_duplicates(&three);
        assert_eq!(dups.len(), 2);
        assert_eq!(dups[0]["_id"], json!("b"));
        assert_eq!(dups[1]["_id"], json!("c"));
    }
}

#[cfg(test)]
mod reaped_sweep_tests {
    use super::{session_is_reaped, sweep_reaped_sessions};
    use crate::db::WardsonDbClient;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn collections(names: &[&str]) -> serde_json::Value {
        let data: Vec<serde_json::Value> =
            names.iter().map(|n| json!({"name": n, "doc_count": 0})).collect();
        json!({"ok": true, "data": data, "meta": {}})
    }

    fn no_docs() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": [], "meta": {}}))
    }

    fn done() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": {}, "meta": {}}))
    }

    /// A stub server holding one reaped session `x` (both canonical docs
    /// gone, no summary collection); `history_ttl` answers the history
    /// policy delete.
    async fn reaped_session_server(history_ttl: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/_collections"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(collections(&["sessions.x.meta", "sessions.x.history"])),
            )
            .mount(&server)
            .await;
        for coll in ["/sessions.x.meta/query", "/sessions.x.history/query"] {
            Mock::given(method("POST")).and(path(coll)).respond_with(no_docs()).mount(&server).await;
        }
        // The summary never existed: both of its calls answer 404.
        for gone in ["/sessions.x.summary/ttl", "/sessions.x.summary"] {
            Mock::given(method("DELETE"))
                .and(path(gone))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
        }
        Mock::given(method("DELETE"))
            .and(path("/sessions.x.history/ttl"))
            .respond_with(history_ttl)
            .mount(&server)
            .await;
        for ok in ["/sessions.x.history", "/sessions.x.meta/ttl", "/sessions.x.meta"] {
            Mock::given(method("DELETE")).and(path(ok)).respond_with(done()).mount(&server).await;
        }
        server
    }

    /// The DELETE requests the server saw, in order, as "METHOD /path".
    async fn deletes_seen(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method == "DELETE")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    /// Both looks a boot takes at every session's documents ask for ids: a
    /// history can be 16 MiB, and each boot read every one of them whole.
    #[tokio::test]
    async fn a_boot_reads_the_ids_of_the_session_documents_and_no_history() {
        let server = reaped_session_server(done()).await;
        let db = WardsonDbClient::from_url(&server.uri());
        super::dedupe_session_docs(&db).await;
        sweep_reaped_sessions(&db).await;
        let asked: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().ends_with(".history/query"))
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(asked.len(), 2);
        assert!(asked.iter().all(|body| body["fields"] == json!(["_id"]) && body["limit"] == json!(10)), "{asked:?}");
    }

    /// A deletion that is cut anywhere behind the session's record (a call
    /// that failed, a reboot in between) schedules nothing further, or the
    /// database would remove the record and leave a history whose name no
    /// session could take again. The next boot goes through its steps; a
    /// session that was restored it leaves alone.
    #[tokio::test]
    async fn a_boot_finishes_a_deletion_wherever_it_was_cut() {
        let (server, mem, db) = crate::db::mem::MemDb::start().await;
        let store = crate::sessions::SessionManager::new(db.clone()).store();
        // The calls that change something, as "METHOD /path".
        let changes = async |from: usize| -> Vec<String> {
            let all = server.received_requests().await.unwrap_or_default();
            all[from..].iter().filter(|r| ["PUT", "PATCH", "DELETE"].contains(&r.method.as_str())).map(|r| format!("{} {}", r.method, r.url.path())).collect()
        };
        let calls = async || server.received_requests().await.unwrap_or_default().len();
        for name in ["unmarked", "unscheduled", "back"] {
            store.create(name).await.unwrap();
        }
        store.soft_delete("back", "done with it").await.unwrap();
        store.restore("back").await.unwrap();

        let before = calls().await;
        mem.fail_writes("sessions.unmarked.history", true);
        // Its history is found and marked, and gets no retention.
        mem.fail_calls("sessions.unscheduled.history", 2, 1);
        for name in ["unmarked", "unscheduled"] {
            store.soft_delete(name, "done with it").await.expect("its record says so, and it is hidden");
        }
        mem.fail_writes("sessions.unmarked.history", false);
        assert_eq!(mem.refused(), 2, "one call of each failed");
        let cut = changes(before).await;
        assert!(!cut.iter().any(|call| call.starts_with("PUT ") && call.ends_with(".meta/ttl")), "no record is removed before its history can be: {cut:?}");

        // Each boot until the documents are gone.
        for _ in 0..2 {
            let before = calls().await;
            sweep_reaped_sessions(&db).await;
            let steps = changes(before).await;
            for name in ["unmarked", "unscheduled"] {
                let marks = ["meta", "history"].map(|of| mem.docs(&format!("sessions.{name}.{of}"))[0]["deleted_at"].clone());
                assert!(marks[0].is_string() && marks[0] == marks[1], "{name}: marked as its record is: {marks:?}");
                let its: Vec<String> = steps.iter().filter(|call| call.contains(&format!("/sessions.{name}."))).cloned().collect();
                assert_eq!(its[0], format!("DELETE /sessions.{name}.meta/ttl"), "its record waits for the others");
                assert!(its[1].starts_with(&format!("PATCH /sessions.{name}.history/docs/")), "{steps:?}");
                // The record's last; a summary there never was is no failure.
                assert_eq!(its[2..], ["history", "summary", "meta"].map(|of| format!("PUT /sessions.{name}.{of}/ttl")));
            }
            assert_eq!(steps.len(), 10, "a restored session is left alone: {steps:?}");
        }
    }

    /// A release up to v0.38.0 scheduled the record's removal whether the
    /// history was marked or not. A boot takes that back before it goes
    /// through the deletion's steps, so a mark that fails once more leaves
    /// a record that waits for the next boot, and none that goes alone.
    #[tokio::test]
    async fn a_boot_takes_back_a_removal_that_would_take_the_record_alone() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let store = crate::sessions::SessionManager::new(db.clone()).store();
        store.create("x").await.unwrap();
        let mut record = mem.docs("sessions.x.meta").remove(0);
        record["state"] = json!("Deleted");
        record["deleted_at"] = json!("2026-10-02T00:00:00Z");
        mem.put("sessions.x.meta", record);
        db.set_ttl("sessions.x.meta", 7, "deleted_at").await.unwrap();
        let due = || ["meta", "history"].map(|of| mem.is_due(&format!("sessions.x.{of}")));
        assert_eq!(due(), [true, false], "as it was left");

        mem.fail_writes("sessions.x.history", true);
        sweep_reaped_sessions(&db).await;
        assert_eq!(due(), [false, false], "the mark failed: nothing is removed");
        mem.fail_writes("sessions.x.history", false);
        sweep_reaped_sessions(&db).await;
        assert_eq!(due(), [true, true], "the next boot: both");
    }

    /// The tool calls of a session go before its collections, which are all
    /// that still says there was a session of the name. Calls that could not
    /// be removed keep them for the next boot, and the other sessions are
    /// swept all the same.
    #[tokio::test]
    async fn a_reaped_sessions_tool_calls_go_before_its_collections_do() {
        use crate::sessions::removed::CALLS;
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let store = crate::sessions::SessionManager::new(db.clone()).store();
        for name in ["first", "kept", "second"] {
            store.create(name).await.unwrap();
            mem.put(CALLS, json!({"session": name, "tool_name": "file_read", "started_at": "2026-12-01T10:00:00+00:00"}));
        }
        for name in ["first", "second"] {
            store.soft_delete(name, "done with it").await.unwrap();
            for of in ["meta", "history"] {
                mem.clear(&format!("sessions.{name}.{of}"));
            }
        }
        let left = || {
            let calls: Vec<String> = mem.docs(CALLS).iter().map(|doc| doc["session"].as_str().unwrap().to_string()).collect();
            let sessions: Vec<&str> = ["first", "kept", "second"].into_iter().filter(|name| mem.has(&format!("sessions.{name}.meta"))).collect();
            (calls, sessions)
        };

        // The question is answered, and the delete behind it fails.
        mem.fail_calls(CALLS, 1, 1);
        sweep_reaped_sessions(&db).await;
        assert_eq!(left(), (vec!["first".to_string(), "kept".to_string()], vec!["first", "kept"]));
        sweep_reaped_sessions(&db).await;
        assert_eq!(left(), (vec!["kept".to_string()], vec!["kept"]), "the next boot");
    }

    /// Every collection's policy goes before the collection, summary first
    /// and meta last; a 404 on either call of a summary that never existed
    /// is not a failure.
    #[tokio::test]
    async fn a_reaped_session_loses_its_ttl_policies_before_its_collections_are_dropped() {
        let server = reaped_session_server(done()).await;
        sweep_reaped_sessions(&WardsonDbClient::from_url(&server.uri())).await;
        assert_eq!(
            deletes_seen(&server).await,
            [
                "DELETE /sessions.x.summary/ttl",
                "DELETE /sessions.x.summary",
                "DELETE /sessions.x.history/ttl",
                "DELETE /sessions.x.history",
                "DELETE /sessions.x.meta/ttl",
                "DELETE /sessions.x.meta",
            ]
        );
    }

    /// A policy delete that fails stops the sweep there: the collection is
    /// not dropped with its policy still registered, and `.meta` stays as
    /// the retry key for the next boot.
    #[tokio::test]
    async fn a_failed_ttl_delete_keeps_the_collections_for_the_next_boot() {
        let server = reaped_session_server(ResponseTemplate::new(500)).await;
        sweep_reaped_sessions(&WardsonDbClient::from_url(&server.uri())).await;
        assert_eq!(
            deletes_seen(&server).await,
            [
                "DELETE /sessions.x.summary/ttl",
                "DELETE /sessions.x.summary",
                "DELETE /sessions.x.history/ttl",
            ]
        );
    }


    /// Only the both-gone state is reap residue; either doc present means
    /// live / mid-create / grace period — never droppable.
    #[test]
    fn only_both_docs_gone_is_reaped() {
        assert!(session_is_reaped(false, false));
        assert!(!session_is_reaped(true, false));
        assert!(!session_is_reaped(false, true));
        assert!(!session_is_reaped(true, true));
    }

    /// Dotted session names round-trip the meta-collection parse verbatim
    /// (dots are legal in names — never parse them).
    #[test]
    fn dotted_names_strip_verbatim() {
        let name = "sessions.foo.bar.meta"
            .strip_prefix("sessions.")
            .and_then(|r| r.strip_suffix(".meta"));
        assert_eq!(name, Some("foo.bar"));
    }
}

#[cfg(test)]
mod tool_collection_tests {
    use super::{ensure_tool_collections, TOOL_COLLECTIONS};
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// #37: `plans`, `tasks` and `crons` exist after every boot, so the
    /// tools and the cron tick need no probe of their own; one that exists
    /// is left alone.
    #[tokio::test]
    async fn the_tool_collections_are_ensured_every_boot() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/plans")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
        Mock::given(method("GET")).and(path("/tasks")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("GET")).and(path("/crons")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/_collections"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"ok": true, "data": {}, "meta": {}})))
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        ensure_tool_collections(&db).await;
        let created: Vec<String> = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .filter_map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).ok())
            .filter_map(|body| body["name"].as_str().map(str::to_string))
            .collect();
        assert_eq!(created, ["plans", "crons"], "the missing ones are created, the present one left alone");
        assert_eq!(TOOL_COLLECTIONS, ["plans", "tasks", "crons"]);
    }
}

#[cfg(test)]
mod hot_path_index_tests {
    use super::hot_path_index_specs;

    /// The traversal source arm depends on this exact spec: a SINGLE-FIELD
    /// index (`field`, not `fields`) on memory.edges.source_id. A compound
    /// here would be refused for single-field lookups by post-F2 WardSONDB
    /// planners and the arm would silently fall back to a full scan.
    #[test]
    fn the_cron_runs_index_is_single_field_on_started_at() {
        let specs = hot_path_index_specs();
        let (collection, body) = specs
            .iter()
            .find(|(_, b)| b["name"] == "idx_cron_runs_started_at")
            .expect("idx_cron_runs_started_at spec present");
        assert_eq!(*collection, "cron_runs");
        assert_eq!(body["field"], "started_at");
        assert!(body.get("fields").is_none());
    }

    #[test]
    fn source_id_index_is_single_field_on_edges() {
        let specs = hot_path_index_specs();
        let (collection, body) = specs
            .iter()
            .find(|(_, b)| b["name"] == "idx_edge_source_id")
            .expect("idx_edge_source_id spec present");
        assert_eq!(*collection, "memory.edges");
        assert_eq!(body["field"], "source_id");
        assert!(
            body.get("fields").is_none(),
            "must stay single-field — compound form regresses the arm to full scan"
        );
    }

    /// Same shape for the boot-reconcile index: single-field, on the
    /// dotted path the reconcile filters carry.
    #[test]
    fn metadata_origin_index_is_single_field_on_edges() {
        let specs = hot_path_index_specs();
        let (collection, body) = specs
            .iter()
            .find(|(_, b)| b["name"] == "idx_edge_metadata_origin")
            .expect("idx_edge_metadata_origin spec present");
        assert_eq!(*collection, "memory.edges");
        assert_eq!(body["field"], "metadata.origin");
        assert!(body.get("fields").is_none(), "must stay single-field");
    }

    /// The read surfaces find every declared supersession through a
    /// single-field index on the marker their query filters by.
    #[test]
    fn the_supersession_index_serves_the_declarations_query() {
        let specs = hot_path_index_specs();
        let (collection, body) = specs
            .iter()
            .find(|(_, b)| b["name"] == "idx_edge_supersession")
            .expect("idx_edge_supersession spec present");
        assert_eq!(*collection, "memory.edges");
        assert_eq!(body["field"], crate::knowledge::types::SUPERSESSION_FIELD);
        assert!(body.get("fields").is_none(), "must stay single-field");
        let query = crate::knowledge::supersession::supersessions_query_body();
        let keys: Vec<&String> = query["filter"].as_object().expect("an object").keys().collect();
        assert_eq!(keys, vec![crate::knowledge::types::SUPERSESSION_FIELD]);
    }

    /// WardSONDB serves an AND from the single-field index of its
    /// alphabetically-first indexed key. The boot reconciles' edge and node
    /// filters must lead with a key this list indexes, or every boot pays a
    /// full scan per filter again.
    #[test]
    fn the_boot_reconcile_edge_filters_lead_with_the_indexed_key() {
        fn first_key(filter: &serde_json::Value) -> String {
            let mut keys: Vec<&String> = filter.as_object().expect("an object").keys().collect();
            keys.sort();
            (*keys.first().expect("a key")).clone()
        }
        fn indexed(collection: &str, field: &str) -> bool {
            hot_path_index_specs()
                .iter()
                .any(|(c, b)| *c == collection && b["field"] == field && b.get("fields").is_none())
        }
        for filter in [
            crate::knowledge::seed::seed_edge_count_filter("a-pack"),
            crate::identity_graph::project::identity_edge_count_filter("identity_import"),
        ] {
            let key = first_key(&filter);
            assert_eq!(key, "metadata.origin", "{filter}");
            assert!(indexed("memory.edges", &key), "{filter} leads with an unindexed key");
        }
        let key = first_key(&crate::knowledge::seed::seed_node_count_filter("a-pack"));
        assert_eq!(key, "origin");
        assert!(indexed("memory.semantic", &key) && indexed("memory.procedural", &key));
    }

    /// Both turn-trace reads lead with `session`, the key the list indexes.
    #[test]
    fn the_turn_trace_reads_lead_with_the_indexed_key() {
        fn first_key(filter: &serde_json::Value) -> String {
            let mut keys: Vec<&String> = filter.as_object().expect("an object").keys().collect();
            keys.sort();
            (*keys.first().expect("a key")).clone()
        }
        let indexed = hot_path_index_specs()
            .iter()
            .any(|(c, b)| *c == "tools.turn_trace" && b["field"] == "session" && b.get("fields").is_none());
        assert!(indexed, "a single-field session index on tools.turn_trace");
        let search = crate::tools::sessions::trace_search_body("x");
        assert_eq!(first_key(&search["filter"]), "session");
        // The `turn_trace` tool's filter, mirrored from its call site.
        let tool_filter = serde_json::json!({"session": "x", "turn_index": 0usize});
        assert_eq!(first_key(&tool_filter), "session");
    }

    /// The alphabetical-planner tripwire (see the comment on
    /// `hot_path_index_specs`): a single-field edge_type index would make
    /// WardSONDB serve every partitioned hop arm from WHOLE type buckets
    /// instead of the node-id index.
    #[test]
    fn no_single_field_edge_type_index_on_memory_edges() {
        for (collection, body) in hot_path_index_specs() {
            if collection != "memory.edges" {
                continue;
            }
            assert_ne!(
                body.get("field").and_then(|v| v.as_str()),
                Some("edge_type"),
                "single-field edge_type index would replan every hop into a type-bucket scan"
            );
            if let Some(fields) = body.get("fields").and_then(|v| v.as_array()) {
                assert!(
                    !(fields.len() == 1 && fields[0] == "edge_type"),
                    "single-field edge_type index (compound form) is equally forbidden"
                );
            }
        }
    }
}

/// The highest recorded schema version, or -1 for a ledger that was read
/// and is empty. A ledger that cannot be read is an error and the boot
/// stops: -1 would run the whole ladder again, and v0 deletes reminders by
/// age (#61).
async fn get_schema_version(db: &WardsonDbClient) -> Result<i32> {
    use anyhow::Context as _;
    let docs = db.fetch_collection("system.migrations").await.context(
        "the migration ledger (system.migrations) could not be read; the boot stops rather than run the ladder again",
    )?;

    Ok(docs
        .iter()
        .filter_map(|doc| doc.get("schema_version").and_then(|v| v.as_i64()))
        .max()
        .map(|v| v as i32)
        .unwrap_or(-1))
}

async fn set_schema_version(db: &WardsonDbClient, version: u32) -> Result<()> {
    let doc = serde_json::json!({
        "schema_version": version,
        "applied_at": Utc::now().to_rfc3339(),
        "embraos_version": env!("CARGO_PKG_VERSION"),
    });
    db.write("system.migrations", &doc).await?;
    Ok(())
}

/// Migration v0: Clean up BUG-001 phantom data.
/// Deletes all unfired reminders older than 24 hours (stale phantoms from runaway loop).
async fn run_v0_cleanup(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v0: BUG-001 phantom data cleanup");

    if !db.collection_exists("reminders").await.unwrap_or(false) {
        info!("No reminders collection — skipping v0 cleanup");
        return Ok(());
    }

    let cutoff = (Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
    let filter = serde_json::json!({
        "$and": [
            {"fired": false},
            {"created_at": {"$lt": cutoff}}
        ]
    });

    let deleted = db
        .delete_by_query("reminders", &filter)
        .await
        .unwrap_or(0);

    info!("Migration v0: deleted {} stale phantom reminders", deleted);
    Ok(())
}

/// Migration v1: Ensure all expected collections exist.
async fn run_v1_baseline(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v1: schema baseline");

    let required_collections = [
        "memory.entries",
        "reminders",
        "knowledge.definitions",
        "drafts",
        "system.migrations",
        "plans",
        "tasks",
    ];

    for collection in &required_collections {
        ensure_collection(db, collection).await?;
    }

    info!("Migration v1: baseline collections ensured");
    Ok(())
}

/// Migration v2: Create consolidation log collection for session/memory consolidation tools.
async fn run_v2_consolidation(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v2: consolidation log");

    ensure_collection(db, "system.consolidation_log").await?;

    info!("Migration v2: consolidation log collection ensured");
    Ok(())
}

/// Migration v12 (embra-guardian-v1): create the `guardian.tools`
/// collection that persists dynamic-tool manifests (one doc per tool,
/// `_id == name`). Idempotent — brand-new feature, no data walk.
async fn run_v12_guardian(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v12: guardian.tools collection");
    ensure_collection(db, "guardian.tools").await?;
    info!("Migration v12: guardian.tools collection ensured");
    Ok(())
}

/// Migration v13 (kg-native-identity): the identity-graph projection
/// collection. Collection-create only — the projection DATA is derived
/// from the sealed doc by `ensure_identity_projection` (every boot,
/// unversioned), never by the versioned ladder. Idempotent, no data walk.
async fn run_v13_identity_graph(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v13: identity.graph collection");
    let coll = crate::identity_graph::IDENTITY_COLLECTION;
    ensure_collection(db, coll).await?;
    info!("Migration v13: identity.graph collection ensured");
    Ok(())
}

/// Migration v3: Migrate singleton documents to well-known `_id` values.
/// Enables direct GET by ID instead of query-then-take-first.
///
/// Handles crash recovery (State D: two docs after partial migration) and
/// performs soul integrity verification after copying `soul.invariant`.
async fn run_v3_singleton_ids(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v3: singleton document IDs");

    // Process soul.invariant last — most critical document
    let singletons: &[(&str, &str)] = &[
        ("config.system", "config"),
        ("memory.identity", "identity"),
        ("memory.user", "user"),
        ("soul.invariant", "soul"),
    ];

    for (collection, well_known_id) in singletons {
        if !db.collection_exists(collection).await.unwrap_or(false) {
            info!("Migration v3: {} does not exist, skipping", collection);
            continue;
        }

        // Step 1: Query all documents (limit 10 — should be 0, 1, or 2)
        let docs = db
            .query(collection, &serde_json::json!({"limit": 10}))
            .await
            .unwrap_or_default();

        // Step 2: Classify the state
        let has_wellknown = docs.iter().any(|d| {
            d.get("_id")
                .or_else(|| d.get("id"))
                .and_then(|v| v.as_str())
                == Some(well_known_id)
        });
        let uuid_docs: Vec<&serde_json::Value> = docs
            .iter()
            .filter(|d| {
                d.get("_id")
                    .or_else(|| d.get("id"))
                    .and_then(|v| v.as_str())
                    != Some(well_known_id)
            })
            .collect();

        match (docs.len(), has_wellknown, uuid_docs.len()) {
            // State A: empty collection
            (0, _, _) => {
                info!("Migration v3: {} is empty, skipping", collection);
            }
            // State B: already migrated
            (1, true, 0) => {
                info!(
                    "Migration v3: {} already has well-known _id, skipping",
                    collection
                );
            }
            // State C: normal migration needed
            (1, false, 1) => {
                let original = uuid_docs[0];
                let original_id = original
                    .get("_id")
                    .or_else(|| original.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");

                // Step 3: Copy with well-known _id, stripping system fields
                let mut new_doc = original.clone();
                if let Some(obj) = new_doc.as_object_mut() {
                    for key in &[
                        "_id",
                        "_rev",
                        "_created_at",
                        "_updated_at",
                        "_received_at",
                        "id",
                    ] {
                        obj.remove(*key);
                    }
                    obj.insert("_id".into(), serde_json::json!(well_known_id));
                }

                let insert_ok = match db.write(collection, &new_doc).await {
                    Ok(_) => true,
                    Err(e) => {
                        // Check if it's a 409 conflict (well-known doc created by another process)
                        if let Some(db_err) = e.downcast_ref::<WardsonDbError>() {
                            if db_err.is_conflict() {
                                info!(
                                    "Migration v3: {} well-known doc already exists (409), proceeding to cleanup",
                                    collection
                                );
                                true
                            } else {
                                error!(
                                    "Migration v3: failed to insert {}/{}: {}",
                                    collection, well_known_id, e
                                );
                                false
                            }
                        } else {
                            error!(
                                "Migration v3: failed to insert {}/{}: {}",
                                collection, well_known_id, e
                            );
                            false
                        }
                    }
                };

                if !insert_ok {
                    continue; // Leave original intact
                }

                // Step 4: Verify the copy
                let copied = match db.read(collection, well_known_id).await {
                    Ok(doc) => doc,
                    Err(e) => {
                        error!(
                            "Migration v3: failed to read back {}/{} after insert: {}",
                            collection, well_known_id, e
                        );
                        continue; // Leave original intact
                    }
                };

                // Soul-specific integrity check
                if *collection == "soul.invariant" {
                    if let (Some(soul_obj), Some(stored_hash)) = (
                        copied.get("soul"),
                        copied.get("sha256").and_then(|v| v.as_str()),
                    ) {
                        match crate::learning::compute_soul_hash(soul_obj) {
                            Ok(computed) if computed == stored_hash => {
                                info!("Migration v3: soul integrity check passed");
                            }
                            Ok(computed) => {
                                error!(
                                    "Migration v3: SOUL INTEGRITY CHECK FAILED after copy. \
                                     Computed={}, Stored={}. Rolling back.",
                                    computed, stored_hash
                                );
                                let _ = db.delete(collection, well_known_id).await;
                                continue; // Leave original intact
                            }
                            Err(e) => {
                                error!(
                                    "Migration v3: soul hash computation failed: {}. Rolling back.",
                                    e
                                );
                                let _ = db.delete(collection, well_known_id).await;
                                continue;
                            }
                        }
                    } else {
                        error!(
                            "Migration v3: soul document missing 'soul' or 'sha256' field. Rolling back."
                        );
                        let _ = db.delete(collection, well_known_id).await;
                        continue;
                    }
                }

                // Step 5: Delete old UUID document
                match db.delete(collection, original_id).await {
                    Ok(_) => {
                        info!(
                            "Migration v3: {} migrated _id={} → _id={}",
                            collection, original_id, well_known_id
                        );
                    }
                    Err(e) => {
                        warn!(
                            "Migration v3: {} copied but failed to delete old doc {}: {}. \
                             Will retry on next startup (State D recovery).",
                            collection, original_id, e
                        );
                    }
                }
            }
            // State D: crash recovery — well-known exists + UUID leftover
            (2, true, 1) => {
                let stale_id = uuid_docs[0]
                    .get("_id")
                    .or_else(|| uuid_docs[0].get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                match db.delete(collection, stale_id).await {
                    Ok(_) => {
                        info!(
                            "Migration v3: {} crash recovery — deleted stale doc _id={}",
                            collection, stale_id
                        );
                    }
                    Err(e) => {
                        warn!(
                            "Migration v3: {} crash recovery delete failed for {}: {}",
                            collection, stale_id, e
                        );
                    }
                }
            }
            // State E/F: unexpected document count
            _ => {
                error!(
                    "Migration v3: {} has unexpected document count={} \
                     (well_known={}, uuid={}). Skipping — manual inspection required.",
                    collection,
                    docs.len(),
                    has_wellknown,
                    uuid_docs.len()
                );
            }
        }
    }

    info!("Migration v3: singleton IDs migration complete");
    Ok(())
}

/// Migration v4: Set TTL policies for auto-cleanup of ephemeral collections.
///
/// The reminders policy below is what v4 set on every existing instance and
/// is kept as it ran. It is SUPERSEDED: counted from `created_at`, a reminder
/// for more than seven days ahead was removed before it was due.
/// `ensure_ttl_policies` re-keys it on every boot.
async fn run_v4_ttl_policies(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v4: TTL policies");

    // 7-day retention on reminders (fired reminders cleaned up automatically)
    if db.collection_exists("reminders").await.unwrap_or(false) {
        match db.set_ttl("reminders", 7, "created_at").await {
            Ok(_) => info!("Migration v4: set 7-day TTL on reminders"),
            Err(e) => info!("Migration v4: TTL on reminders skipped: {}", e),
        }
    }

    // 90-day retention on consolidation log
    if db
        .collection_exists("system.consolidation_log")
        .await
        .unwrap_or(false)
    {
        match db
            .set_ttl("system.consolidation_log", 90, "timestamp")
            .await
        {
            Ok(_) => info!("Migration v4: set 90-day TTL on system.consolidation_log"),
            Err(e) => info!("Migration v4: TTL on consolidation_log skipped: {}", e),
        }
    }

    info!("Migration v4: TTL policies complete");
    Ok(())
}

/// Migration v5: Knowledge graph setup.
/// - Creates 3 new collections: memory.semantic, memory.procedural, memory.edges
/// - Creates 7 indexes
/// - Migrates memory.entries `tags` field from comma-separated strings to JSON arrays
/// - PATCHes config.system with KG configuration fields
async fn run_v5_knowledge_graph(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v5: knowledge graph");

    // Step 1: Create new collections (idempotent)
    for collection in &["memory.semantic", "memory.procedural", "memory.edges"] {
        ensure_collection(db, collection).await?;
    }

    // Step 2: Create indexes (idempotent — create_index treats 409 as success)
    // (collection, index_name, body)
    let indexes: &[(&str, &str, serde_json::Value)] = &[
        (
            "memory.edges",
            "idx_edge_source",
            serde_json::json!({"name": "idx_edge_source", "fields": ["source_id", "edge_type"]}),
        ),
        (
            "memory.edges",
            "idx_edge_target",
            serde_json::json!({"name": "idx_edge_target", "field": "target_id"}),
        ),
        (
            "memory.edges",
            "idx_edge_source_target",
            serde_json::json!({"name": "idx_edge_source_target", "fields": ["source_id", "target_id"]}),
        ),
        (
            "memory.semantic",
            "idx_semantic_category",
            serde_json::json!({"name": "idx_semantic_category", "field": "category"}),
        ),
        (
            "memory.semantic",
            "idx_semantic_source",
            serde_json::json!({"name": "idx_semantic_source", "field": "source_entry_id"}),
        ),
        (
            "memory.procedural",
            "idx_procedural_source",
            serde_json::json!({"name": "idx_procedural_source", "field": "source_entry_id"}),
        ),
        (
            "memory.entries",
            "idx_entries_session",
            serde_json::json!({"name": "idx_entries_session", "field": "session"}),
        ),
    ];

    for (collection, idx_name, body) in indexes {
        match db.create_index(collection, body).await {
            Ok(_) => info!("Migration v5: index {} on {} ensured", idx_name, collection),
            Err(e) => warn!("Migration v5: index {} on {} failed: {}", idx_name, collection, e),
        }
    }

    // Step 3: Tag array migration — convert comma-separated strings to JSON arrays
    if db.collection_exists("memory.entries").await.unwrap_or(false) {
        let all_entries = db
            .query(
                "memory.entries",
                &serde_json::json!({ "filter": {}, "limit": 10000 }),
            )
            .await
            .unwrap_or_default();

        let mut migrated = 0usize;
        let mut skipped = 0usize;
        for doc in all_entries {
            let id = match doc.get("_id").and_then(|v| v.as_str()) {
                Some(id) => id.to_string(),
                None => continue,
            };

            let tags_val = doc.get("tags");
            let new_tags: Vec<String> = match tags_val {
                Some(v) if v.is_array() => {
                    skipped += 1;
                    continue;
                }
                Some(v) if v.is_string() => v
                    .as_str()
                    .unwrap_or("")
                    .split(", ")
                    .map(|t| t.trim().trim_start_matches('#').trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect(),
                _ => Vec::new(),
            };

            let patch = serde_json::json!({ "tags": new_tags });
            match db.patch_document("memory.entries", &id, &patch).await {
                Ok(_) => migrated += 1,
                Err(e) => warn!("Migration v5: failed to patch tags on {}: {}", id, e),
            }
        }
        info!(
            "Migration v5: tag array migration — {} migrated, {} already array",
            migrated, skipped
        );
    }

    // Step 4: PATCH config.system with KG configuration fields
    let kg_config_patch = serde_json::json!({
        "kg_temporal_window_secs": 1800,
        "kg_max_traversal_depth": 3,
        "kg_traversal_depth_ceiling": 5,
        "kg_edge_candidate_limit": 50,
    });
    match db
        .patch_document("config.system", "config", &kg_config_patch)
        .await
    {
        Ok(_) => info!("Migration v5: KG config fields added to config.system"),
        Err(e) => warn!("Migration v5: failed to PATCH config.system: {}", e),
    }

    info!("Migration v5: knowledge graph complete");
    Ok(())
}

/// Create a collection unless it exists: the one idiom behind seven
/// migration steps that each wrote their own, three ways (#45). A 409 is
/// the collection existing (idempotent success); any other failure to
/// create is returned, where four of the steps used to swallow it. A
/// probe that fails reads as absent, so the create decides.
async fn ensure_collection(db: &WardsonDbClient, name: &str) -> Result<()> {
    if db.collection_exists(name).await.unwrap_or(false) {
        return Ok(());
    }
    info!("Creating collection: {name}");
    if let Err(e) = db.create_collection(name).await
        && !crate::db::error::is_conflict(&e)
    {
        error!("Failed to create collection {name}: {e}");
        return Err(e);
    }
    Ok(())
}

/// Migration v6: Expression panel (EXPR-01).
/// - Creates `ui` collection (idempotent).
/// - Seeds singleton `ui.expression` with `content = ""`, `version = 0` if absent.
async fn run_v6_expression_panel(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v6: expression panel");

    ensure_collection(db, "ui").await?;

    // Seed singleton — only if it does not already exist.
    let existing = db.read("ui", "expression").await.ok();
    if existing.is_none() {
        let seed = serde_json::json!({
            "_id": "expression",
            "content": "",
            "version": 0u64,
            "updated_at": Utc::now().to_rfc3339(),
        });
        // EXPR-01 diagnostic: log the migration write under the same target
        // the express tool uses, so journalctl --grep 'ui.expression' captures
        // every authorized writer.
        info!(
            target: "ui.expression",
            actor = "migration_v6",
            new_bytes = 0,
            empty = true,
            "seeding ui.expression singleton"
        );
        match db.write("ui", &seed).await {
            Ok(_) => info!("Migration v6: seeded ui.expression singleton"),
            Err(e) if crate::db::error::is_conflict(&e) => {
                info!("Migration v6: ui.expression already exists (409)");
            }
            Err(e) => {
                error!("Migration v6: failed to seed ui.expression: {}", e);
                return Err(e);
            }
        }
    }

    info!("Migration v6: expression panel complete");
    Ok(())
}

/// Migration v7 (NATIVE-TOOLS-01): two steps.
///
/// 1. `crons` collection: every doc with a legacy `command` string field
///    gets `command_name` + `command_args` fields. Naked tool names
///    ("system_status") map to `command_args: {}`. Legacy strings with
///    args ("recall alerts") are parsed as name + space-joined rest and
///    stored as `command_args: {"_legacy_raw": "<rest>"}`;
///    `cron_dispatch_plan` reads it at each fire — a JSON object is
///    passed, any other text is not and the job's report says so.
///    Already-migrated docs (command_name present) are skipped.
///
/// 2. `sessions.*.history` collections: every doc without a
///    `format_version` field gets stamped with `format_version: 1`. This
///    is the legacy marker — post-migration SessionManager rejects writes
///    to any session whose format_version is < 2.
async fn run_v7_native_tools(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v7: native tool-use");

    // Step 1: crons schema migration.
    if db.collection_exists("crons").await.unwrap_or(false) {
        let docs = db
            .fetch_collection("crons")
            .await
            .unwrap_or_default();
        let mut migrated = 0usize;
        let mut legacy_raw = 0usize;
        for doc in docs {
            if doc.get("command_name").is_some() {
                continue; // already migrated
            }
            let Some(id) = doc.get("_id").and_then(|v| v.as_str()) else {
                warn!("Migration v7: cron doc without _id, skipping");
                continue;
            };
            let command = doc
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let (name, args) = match command.split_once(' ') {
                None => (command.clone(), serde_json::json!({})),
                Some((n, rest)) => (
                    n.to_string(),
                    serde_json::json!({ "_legacy_raw": rest.trim() }),
                ),
            };
            if args.get("_legacy_raw").is_some() {
                legacy_raw += 1;
            }
            let patch = serde_json::json!({
                "command_name": name,
                "command_args": args,
            });
            if let Err(e) = db.patch_document("crons", id, &patch).await {
                warn!("Migration v7: failed to patch cron {}: {}", id, e);
                continue;
            }
            migrated += 1;
        }
        info!(
            "Migration v7: crons migrated (patched={}, legacy_raw={})",
            migrated, legacy_raw
        );
    }

    // Step 2: session format_version stamping.
    let collections = db.list_collections().await.unwrap_or_default();
    let mut stamped = 0usize;
    for col in collections {
        if !col.starts_with("sessions.") || !col.ends_with(".history") {
            continue;
        }
        let docs = db.fetch_collection(&col).await.unwrap_or_default();
        for doc in docs {
            if doc.get("format_version").is_some() {
                continue;
            }
            let Some(id) = doc.get("_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let patch = serde_json::json!({ "format_version": 1 });
            if let Err(e) = db.patch_document(&col, id, &patch).await {
                warn!("Migration v7: failed to stamp {}/{}: {}", col, id, e);
                continue;
            }
            stamped += 1;
        }
    }
    info!("Migration v7: stamped {} legacy session(s) with format_version=1", stamped);

    info!("Migration v7: native tool-use complete");
    Ok(())
}

/// Migration v8: clear `tools.turn_trace` after the Embra_Debug #44 fix.
///
/// Pre-fix docs were keyed by `turn_index = history.len()` (message count,
/// step 2/turn). Post-fix docs use `history.len() / 2` (logical turn count,
/// step 1/turn). A session that spans the upgrade ends up with both schemes
/// mingled in the same collection — `turn_trace back=N` then lands on
/// documents from the wrong logical turn (an even-index hit under the new
/// math that was actually written for a different turn under the old math)
/// or on nothing at all (odd-index miss). Both failure modes look like
/// "turn_trace is broken" to the operator.
///
/// These docs are purely diagnostic — no downstream referents, no history
/// replay depends on them — so a one-shot clear is the cheapest resolution.
/// New traces written after this migration are all logical-turn-indexed and
/// agree with the read path.
async fn run_v8_turn_trace_reset(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v8: tools.turn_trace reset (Embra_Debug #44 follow-up)");

    if !db.collection_exists("tools.turn_trace").await.unwrap_or(false) {
        info!("Migration v8: tools.turn_trace does not exist — nothing to reset");
        return Ok(());
    }

    // The one empty filter in the crate: every document of this diagnostic
    // collection goes. Not a pattern to copy — any other delete names what
    // it removes.
    match db
        .delete_by_query("tools.turn_trace", &serde_json::json!({}))
        .await
    {
        Ok(n) => {
            info!(
                "Migration v8: cleared {} pre-fix turn_trace document(s)",
                n
            );
        }
        Err(e) => {
            warn!(
                "Migration v8: delete_by_query on tools.turn_trace failed: {} \
                 (continuing — stale docs will cause wrong-turn hits until resolved manually)",
                e
            );
        }
    }
    Ok(())
}

/// Migration v9 (GEMINI-PROVIDER-01): pluggable provider scaffolding.
///
/// Two idempotent passes:
/// 1. Stamp `config.system:config` with `api_provider = "anthropic"`
///    if the field is missing. Pre-v9 configs had no provider field;
///    every existing install becomes Anthropic-by-default.
/// 2. Iterate every `sessions.<name>.meta` doc; if `provider` or
///    `model` is missing, patch with the Anthropic defaults.
///
/// Both tolerate already-applied state — re-running v9 after a clean
/// run is a no-op.
///
/// The step made a collection `provider.gemini_cache` as well while the
/// brain kept an explicit cache at Google (`provider::gemini`). An
/// instance from that time still has it, with one document at most;
/// nothing reads it.
async fn run_v9_pluggable_provider(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v9: pluggable provider scaffolding");

    // 1. Stamp config.system:config with api_provider if missing.
    if let Ok(mut cfg_doc) = db.read("config.system", "config").await {
        let needs_patch = cfg_doc.get("api_provider").and_then(|v| v.as_str()).is_none();
        if needs_patch {
            if let Some(obj) = cfg_doc.as_object_mut() {
                obj.insert(
                    "api_provider".into(),
                    serde_json::Value::String("anthropic".to_string()),
                );
            }
            match db.update("config.system", "config", &cfg_doc).await {
                Ok(_) => info!("Migration v9: stamped config.system api_provider=anthropic"),
                Err(e) => warn!("Migration v9: config.system update failed: {e}"),
            }
        }
    }

    // 2. Iterate sessions.<name>.meta. WardSONDB exposes
    //    list_collections to enumerate; meta collections are named
    //    `sessions.<name>.meta`.
    if let Ok(collections) = db.list_collections().await {
        let meta_collections: Vec<&String> = collections
            .iter()
            .filter(|c| c.starts_with("sessions.") && c.ends_with(".meta"))
            .collect();
        info!(
            "Migration v9: found {} session meta collection(s) to inspect",
            meta_collections.len()
        );
        for collection in meta_collections {
            // Session-meta docs are written without an explicit `_id`,
            // so WardSONDB auto-generates one — `db.read(_, session_name)`
            // would 404. Query the collection for its single doc and
            // update by the discovered `_id` (matches the pattern in
            // `SessionManager::update_state` / `::reattach`).
            let results = match db.query(collection, &crate::sessions::history_query_body()).await {
                Ok(r) => r,
                Err(_) => continue,
            };
            let mut meta_doc = match results.into_iter().next() {
                Some(d) => d,
                None => continue,
            };
            let id = meta_doc
                .get("_id")
                .or_else(|| meta_doc.get("id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let id = match id {
                Some(i) => i,
                None => continue,
            };
            let mut mutated = false;
            if let Some(obj) = meta_doc.as_object_mut() {
                if obj.get("provider").and_then(|v| v.as_str()).is_none() {
                    obj.insert(
                        "provider".into(),
                        serde_json::Value::String("anthropic".to_string()),
                    );
                    mutated = true;
                }
                if obj.get("model").and_then(|v| v.as_str()).is_none() {
                    obj.insert(
                        "model".into(),
                        serde_json::Value::String("opus-4.7".to_string()),
                    );
                    mutated = true;
                }
            }
            if mutated && let Err(e) = db.update(collection, &id, &meta_doc).await {
                warn!(
                    "Migration v9: failed to update {}: {}",
                    collection, e
                );
            }
        }
    } else {
        warn!("Migration v9: list_collections failed; skipping session meta backfill");
    }

    Ok(())
}

/// Migration v10 (Sprint 4 D2): backfill per-provider API key fields
/// on `config.system:config`. Reads the existing `api_key` +
/// `api_provider` and writes into the matching `<provider>_api_key`
/// field. Idempotent — re-running on a post-v10 doc is a no-op
/// because the per-provider field is already populated.
async fn run_v10_per_provider_keys(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v10: backfill per-provider API keys");

    let mut cfg_doc = match db.read("config.system", "config").await {
        Ok(doc) => doc,
        Err(_) => {
            info!("Migration v10: no config.system:config — nothing to backfill");
            return Ok(());
        }
    };

    let api_key = cfg_doc
        .get("api_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let api_provider = cfg_doc
        .get("api_provider")
        .and_then(|v| v.as_str())
        .unwrap_or("anthropic")
        .to_string();

    if api_key.is_empty() {
        info!("Migration v10: api_key is empty; skipping per-provider backfill");
        return Ok(());
    }

    let target_field = match api_provider.as_str() {
        "gemini" => "gemini_api_key",
        _ => "anthropic_api_key",
    };

    let already_set = cfg_doc
        .get(target_field)
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if already_set {
        info!(
            "Migration v10: {} already populated — no-op",
            target_field
        );
        return Ok(());
    }

    if let Some(obj) = cfg_doc.as_object_mut() {
        obj.insert(
            target_field.to_string(),
            serde_json::Value::String(api_key),
        );
    }

    if let Err(e) = db.update("config.system", "config", &cfg_doc).await {
        warn!("Migration v10: config.system update failed: {e}");
    } else {
        info!(
            "Migration v10: backfilled {} from legacy api_key + api_provider",
            target_field
        );
    }

    Ok(())
}

#[cfg(test)]
mod v10_tests {
    use serde_json::json;

    /// Pure-fn test of the backfill transform applied to a JSON doc.
    /// Mirrors what `run_v10_per_provider_keys` does in-memory before
    /// writing.
    fn backfill(cfg_doc: &mut serde_json::Value) -> bool {
        let api_key = cfg_doc
            .get("api_key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let api_provider = cfg_doc
            .get("api_provider")
            .and_then(|v| v.as_str())
            .unwrap_or("anthropic")
            .to_string();
        if api_key.is_empty() {
            return false;
        }
        let target_field = match api_provider.as_str() {
            "gemini" => "gemini_api_key",
            _ => "anthropic_api_key",
        };
        let already_set = cfg_doc
            .get(target_field)
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if already_set {
            return false;
        }
        if let Some(obj) = cfg_doc.as_object_mut() {
            obj.insert(
                target_field.to_string(),
                serde_json::Value::String(api_key),
            );
        }
        true
    }

    #[test]
    fn v10_backfills_anthropic_key_when_provider_is_anthropic() {
        let mut doc = json!({
            "api_key": "sk-test-key",
            "api_provider": "anthropic"
        });
        assert!(backfill(&mut doc));
        assert_eq!(doc["anthropic_api_key"], "sk-test-key");
        assert!(doc.get("gemini_api_key").is_none());
    }

    #[test]
    fn v10_backfills_gemini_key_when_provider_is_gemini() {
        let mut doc = json!({
            "api_key": "AIza-test-key",
            "api_provider": "gemini"
        });
        assert!(backfill(&mut doc));
        assert_eq!(doc["gemini_api_key"], "AIza-test-key");
        assert!(doc.get("anthropic_api_key").is_none());
    }

    #[test]
    fn v10_defaults_to_anthropic_when_provider_missing() {
        let mut doc = json!({
            "api_key": "sk-legacy-key"
        });
        assert!(backfill(&mut doc));
        assert_eq!(doc["anthropic_api_key"], "sk-legacy-key");
    }

    #[test]
    fn v10_skip_when_target_already_populated() {
        let mut doc = json!({
            "api_key": "sk-active",
            "api_provider": "anthropic",
            "anthropic_api_key": "sk-existing"
        });
        assert!(!backfill(&mut doc));
        // Existing value preserved.
        assert_eq!(doc["anthropic_api_key"], "sk-existing");
    }

    #[test]
    fn v10_skip_when_api_key_empty() {
        let mut doc = json!({
            "api_key": "",
            "api_provider": "anthropic"
        });
        assert!(!backfill(&mut doc));
        assert!(doc.get("anthropic_api_key").is_none());
    }

    #[test]
    fn v10_is_idempotent() {
        let mut doc = json!({
            "api_key": "sk-active",
            "api_provider": "anthropic"
        });
        assert!(backfill(&mut doc));
        // Second run is a no-op — target is already populated.
        assert!(!backfill(&mut doc));
    }
}

#[cfg(test)]
mod v9_tests {
    use serde_json::json;

    /// Pure-fn tests covering the v9 transform shape on an isolated
    /// JSON document. Integration with WardSONDB lives in Stage 11
    /// QEMU smoke (the migration runs once at brain startup against
    /// real state).
    fn patch_meta_doc(meta: &mut serde_json::Value) -> bool {
        let mut mutated = false;
        if let Some(obj) = meta.as_object_mut() {
            if obj.get("provider").and_then(|v| v.as_str()).is_none() {
                obj.insert("provider".into(), json!("anthropic"));
                mutated = true;
            }
            if obj.get("model").and_then(|v| v.as_str()).is_none() {
                obj.insert("model".into(), json!("opus-4.7"));
                mutated = true;
            }
        }
        mutated
    }

    #[test]
    fn v9_meta_patch_stamps_defaults_on_legacy_doc() {
        let mut doc = json!({
            "id": "abc",
            "name": "main",
            "state": "Active",
            "created_at": "2026-04-01T00:00:00Z",
            "last_active": "2026-04-01T00:00:00Z"
        });
        assert!(patch_meta_doc(&mut doc));
        assert_eq!(doc["provider"], "anthropic");
        assert_eq!(doc["model"], "opus-4.7");
    }

    #[test]
    fn v9_meta_patch_preserves_existing_provider() {
        let mut doc = json!({
            "id": "abc",
            "name": "main",
            "provider": "gemini",
            "model": "gemini-3.1-pro"
        });
        assert!(!patch_meta_doc(&mut doc));
        assert_eq!(doc["provider"], "gemini");
        assert_eq!(doc["model"], "gemini-3.1-pro");
    }

    #[test]
    fn v9_meta_patch_partial_only_fills_missing() {
        let mut doc = json!({
            "id": "abc",
            "name": "main",
            "provider": "gemini"
        });
        assert!(patch_meta_doc(&mut doc));
        assert_eq!(doc["provider"], "gemini"); // preserved
        assert_eq!(doc["model"], "opus-4.7"); // added
    }

    #[test]
    fn v9_meta_patch_is_idempotent() {
        let mut doc = json!({
            "id": "abc",
            "name": "main",
        });
        assert!(patch_meta_doc(&mut doc));
        // Second run is a no-op.
        assert!(!patch_meta_doc(&mut doc));
    }
}

#[cfg(test)]
mod v7_tests {
    use serde_json::{json, Value};

    fn split_legacy_command(command: &str) -> (String, Value) {
        match command.split_once(' ') {
            None => (command.to_string(), json!({})),
            Some((n, rest)) => (
                n.to_string(),
                json!({ "_legacy_raw": rest.trim() }),
            ),
        }
    }

    #[test]
    fn naked_command_no_legacy_args() {
        let (name, args) = split_legacy_command("system_status");
        assert_eq!(name, "system_status");
        assert_eq!(args, json!({}));
    }

    #[test]
    fn command_with_arg_preserves_raw() {
        let (name, args) = split_legacy_command("recall alerts");
        assert_eq!(name, "recall");
        assert_eq!(args["_legacy_raw"], "alerts");
    }

    #[test]
    fn command_with_multiple_args_preserves_trailing() {
        let (name, args) = split_legacy_command("port_scan localhost web");
        assert_eq!(name, "port_scan");
        assert_eq!(args["_legacy_raw"], "localhost web");
    }
}

/// Migration v11 (Sprint 5 OPENAI-COMPAT-PROVIDER-01): stamp the empty
/// `openai_compat` sub-document on `config.system:config` so
/// post-migration reads see the field with all four leaf strings
/// (Ollama / LM Studio endpoint + model). Pre-v11 docs deserialize via
/// `#[serde(default)]`, but stamping makes the schema visible to
/// operators inspecting the doc directly.
///
/// Idempotent: re-running on a doc that already carries the field
/// (or any subset of its leaves) is a no-op.
async fn run_v11_openai_compat(db: &WardsonDbClient) -> Result<()> {
    info!("Running migration v11: stamp openai_compat on config.system");

    let mut cfg_doc = match db.read("config.system", "config").await {
        Ok(doc) => doc,
        Err(_) => {
            info!("Migration v11: no config.system:config — nothing to stamp");
            return Ok(());
        }
    };

    let changed = stamp_openai_compat(&mut cfg_doc);
    if !changed {
        info!("Migration v11: openai_compat already complete — no-op");
        return Ok(());
    }

    if let Err(e) = db.update("config.system", "config", &cfg_doc).await {
        warn!("Migration v11: config.system update failed: {e}");
    } else {
        info!("Migration v11: stamped empty openai_compat on config.system");
    }
    Ok(())
}

/// Pure transform behind `run_v11_openai_compat`. Inserts any of the
/// four leaf string fields that are missing under `openai_compat`,
/// creating the parent object if absent. Returns true when the doc
/// was modified, false when it was already complete (idempotent).
fn stamp_openai_compat(cfg_doc: &mut serde_json::Value) -> bool {
    let Some(obj) = cfg_doc.as_object_mut() else {
        return false;
    };
    // Ensure parent exists.
    let parent_was_missing = !obj.contains_key("openai_compat");
    let parent = obj
        .entry("openai_compat".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(parent_obj) = parent.as_object_mut() else {
        // Parent exists but isn't an object — overwrite with a fresh
        // empty object. This shouldn't happen in practice; defensive.
        *parent = serde_json::Value::Object(serde_json::Map::new());
        // Re-borrow.
        let parent_obj = parent.as_object_mut().expect("just inserted");
        parent_obj.insert("ollama_endpoint".into(), serde_json::Value::String(String::new()));
        parent_obj.insert("ollama_model".into(), serde_json::Value::String(String::new()));
        parent_obj.insert("lm_studio_endpoint".into(), serde_json::Value::String(String::new()));
        parent_obj.insert("lm_studio_model".into(), serde_json::Value::String(String::new()));
        return true;
    };

    let mut changed = parent_was_missing;
    for key in [
        "ollama_endpoint",
        "ollama_model",
        "lm_studio_endpoint",
        "lm_studio_model",
    ] {
        if !parent_obj.contains_key(key) {
            parent_obj.insert(key.into(), serde_json::Value::String(String::new()));
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod v11_tests {
    use super::stamp_openai_compat;
    use serde_json::json;

    #[test]
    fn missing_field_gets_full_stamp() {
        let mut doc = json!({"name": "Embra", "api_provider": "anthropic"});
        let changed = stamp_openai_compat(&mut doc);
        assert!(changed);
        let oc = &doc["openai_compat"];
        assert_eq!(oc["ollama_endpoint"], "");
        assert_eq!(oc["ollama_model"], "");
        assert_eq!(oc["lm_studio_endpoint"], "");
        assert_eq!(oc["lm_studio_model"], "");
    }

    #[test]
    fn partial_field_only_fills_missing_leaves() {
        let mut doc = json!({
            "openai_compat": {
                "ollama_endpoint": "http://localhost:11434",
                "ollama_model": "gpt-oss:20b",
            }
        });
        let changed = stamp_openai_compat(&mut doc);
        assert!(changed);
        let oc = &doc["openai_compat"];
        // Existing values preserved.
        assert_eq!(oc["ollama_endpoint"], "http://localhost:11434");
        assert_eq!(oc["ollama_model"], "gpt-oss:20b");
        // Missing leaves stamped with empty string.
        assert_eq!(oc["lm_studio_endpoint"], "");
        assert_eq!(oc["lm_studio_model"], "");
    }

    #[test]
    fn full_field_is_idempotent_no_op() {
        let mut doc = json!({
            "openai_compat": {
                "ollama_endpoint": "http://localhost:11434",
                "ollama_model": "gpt-oss:20b",
                "lm_studio_endpoint": "http://localhost:1234",
                "lm_studio_model": "qwen3.6:35b",
            }
        });
        let before = doc.clone();
        let changed = stamp_openai_compat(&mut doc);
        assert!(!changed, "full doc should be no-op");
        assert_eq!(doc, before, "no-op must not mutate");
    }

    #[test]
    fn second_invocation_after_first_is_idempotent() {
        let mut doc = json!({"name": "Embra"});
        let changed1 = stamp_openai_compat(&mut doc);
        assert!(changed1);
        let after_first = doc.clone();
        let changed2 = stamp_openai_compat(&mut doc);
        assert!(!changed2, "second pass must be no-op");
        assert_eq!(doc, after_first);
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::get_schema_version;
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn ledger(answer: ResponseTemplate) -> anyhow::Result<i32> {
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(path("/system.migrations/query")).respond_with(answer).mount(&server).await;
        get_schema_version(&WardsonDbClient::from_url(&server.uri())).await
    }

    /// A ledger that was read and is empty is -1; a ledger that cannot be
    /// read is an error, never -1 (#61: -1 runs the destructive v0 again).
    #[tokio::test]
    async fn an_unreadable_ledger_is_an_error_and_an_empty_one_is_minus_one() {
        let err = ledger(ResponseTemplate::new(500)).await.unwrap_err();
        assert!(err.to_string().contains("migration ledger"), "{err}");
        let empty = ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": [], "meta": {}}));
        assert_eq!(ledger(empty).await.unwrap(), -1);
        let recorded = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "data": [{"schema_version": 3}, {"schema_version": 7}, {"schema_version": 5}], "meta": {}
        }));
        assert_eq!(ledger(recorded).await.unwrap(), 7);
    }
}

#[cfg(test)]
mod ensure_collection_tests {
    use super::ensure_collection;
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn run(exists: u16, create: Option<(u16, u64)>) -> (anyhow::Result<()>, MockServer) {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/things")).respond_with(ResponseTemplate::new(exists)).mount(&server).await;
        if let Some((status, expected)) = create {
            Mock::given(method("POST"))
                .and(path("/_collections"))
                .respond_with(ResponseTemplate::new(status).set_body_json(serde_json::json!({"ok": status < 400})))
                .expect(expected)
                .mount(&server)
                .await;
        }
        let out = ensure_collection(&WardsonDbClient::from_url(&server.uri()), "things").await;
        (out, server)
    }

    /// Present: no create. Absent: created, and a 409 is the collection
    /// existing after all; any other failure is returned (#45).
    #[tokio::test]
    async fn a_collection_is_created_once_a_conflict_is_fine_and_a_failure_is_returned() {
        let (out, server) = run(200, Some((201, 0))).await;
        out.unwrap();
        server.verify().await;
        let (out, server) = run(404, Some((201, 1))).await;
        out.unwrap();
        server.verify().await;
        let (out, _) = run(404, Some((409, 1))).await;
        out.unwrap();
        let (out, _) = run(404, Some((500, 1))).await;
        assert!(out.is_err());
    }
}
