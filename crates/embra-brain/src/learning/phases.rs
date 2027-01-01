use std::borrow::Cow;

use anyhow::Result;

use crate::brain::prompts;
use crate::config::SystemConfig;
use crate::db::WardsonDbClient;
use crate::identity_graph::transform;

use super::{Agreement, LearningPhase, LearningState};

pub fn phase_kickoff(phase: &LearningPhase) -> String {
    match phase {
        LearningPhase::UserConfiguration => {
            "Hello! I'm here and ready to begin the setup process. Let's get started.".into()
        }
        LearningPhase::IdentityFormation => {
            "User profile confirmed. Let's move on to defining your identity.".into()
        }
        LearningPhase::SoulDefinition => {
            "Identity confirmed. Now let's define your soul — your immutable core values.".into()
        }
        LearningPhase::InitialToolset => String::new(),
        LearningPhase::Confirmation => {
            "Tools configured. Let's do a final review of everything.".into()
        }
        LearningPhase::Complete => String::new(),
    }
}

/// A collected document pretty-printed for a phase prompt, or nothing.
fn pretty(v: &Option<serde_json::Value>) -> String {
    v.as_ref()
        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
        .unwrap_or_default()
}

/// The operator's name as the profile records it, `User` until then.
fn user_name(state: &LearningState) -> &str {
    state
        .user_profile
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("User")
}

pub fn system_prompt_for_phase(state: &LearningState, config: &SystemConfig) -> String {
    match state.phase {
        LearningPhase::UserConfiguration => {
            prompts::learning_user_configuration(&config.name)
        }
        LearningPhase::IdentityFormation => {
            prompts::learning_identity_formation(&config.name, user_name(state), &pretty(&state.user_profile))
        }
        LearningPhase::SoulDefinition => {
            prompts::learning_soul_definition(&config.name, &pretty(&state.user_profile), &pretty(&state.identity))
        }
        LearningPhase::InitialToolset => String::new(),
        LearningPhase::Confirmation => {
            let user_profile = pretty(&state.user_profile);
            let user_name = user_name(state);
            let tools = pretty(&state.tools_config);
            // Import path: `state.soul` is the already-sealed IDENTITY+SOUL
            // graph and `state.identity` is deliberately None — the flat
            // template would show an empty "Your identity:" section (the
            // model then reports identity as unpopulated) and re-warn about
            // a seal that already happened. Keyed on shape, not path: the
            // conversational flow keeps `state.soul` FLAT for this display.
            if let Some(graph) = state
                .soul
                .as_ref()
                .filter(|v| crate::identity_graph::is_graph_soul(v))
            {
                let graph_prose = crate::brain::render_sealed_graph(graph);
                prompts::learning_confirmation_graph(
                    &config.name,
                    user_name,
                    &user_profile,
                    &graph_prose,
                    &tools,
                )
            } else {
                let identity = pretty(&state.identity);
                let soul = pretty(&state.soul);
                prompts::learning_confirmation(
                    &config.name,
                    user_name,
                    &user_profile,
                    &identity,
                    &soul,
                    &tools,
                )
            }
        }
        LearningPhase::Complete => String::new(),
    }
}

pub fn phase_label(phase: &LearningPhase) -> &'static str {
    match phase {
        LearningPhase::UserConfiguration => "User Configuration",
        LearningPhase::IdentityFormation => "Identity Formation",
        LearningPhase::SoulDefinition => "Soul Definition",
        LearningPhase::InitialToolset => "Initial Toolset",
        LearningPhase::Confirmation => "Final Confirmation",
        LearningPhase::Complete => "Complete",
    }
}

// Single source of truth for Phase 4 tool category counts.
// (json_key, display_label, count). The counts sum to the descriptor count
// in `tools::registry::REGISTRY` (guarded by
// `category_counts_sum_matches_registry` below). Aliases (`memory_search`,
// `search_memory`, `file_rename`, `rmdir`) are folded into their target's
// category so the displayed total matches what the model sees in the tools
// manifest. Keep in sync with `tools::registry::REGISTRY.len()` when tools
// are added or removed.
//
// Engineering went 28 → 33 across Sprint 3 post-merge passes:
//   pass #1 added `plan_delete` + `task_delete` (+2),
//   pass #2 added `gh_issue_view` + `gh_pr_view` + `git_merge` (+3).
// Sprint 4 (GEMINI-PROVIDER-01) did not add or remove any tools.
// Guardian went 2 → 3 with `guardian_propose` (brain self-authoring, soul-
// gated): the static meta-tools are now list/call/propose; intelligence-
// authored *dynamic* tools are still never added to the snapshot.
// Knowledge Graph went 9 → 10 with `knowledge_dump` (JSONL export of the
// graph to /embra/workspace/KG_DUMPS), then 10 → 12 with `knowledge_audit`
// + `knowledge_merge` (read-only hygiene detection + node consolidation,
// the 2026-07-30 KG hygiene wave).
// System went 3 → 4 with `system_logs` (read-only service-log tail from
// the ephemeral tmpfs — self-diagnostics, 2026-07-31).
// Self-Awareness went 4 → 5 with `set_name` (intelligence-initiated,
// operator-agreed display-name change; sealed soul untouched).
// Engineering went 33 → 37 with the gl_* GitLab set (2026-08-06:
// gl_issues/gl_mrs/gl_issue_create/gl_mr_create — self-hosted instances,
// per-host /git-token auth, operator-CA-aware client).
// Filesystem went 10 → 11 with `file_patch` (exact-string batch in-place
// editing — atomic all-or-nothing transaction; the surgical alternative to
// full file_write rewrites, from the Intelligence's own consumer spec,
// 2026-08-14).
// Filesystem went 11 → 12 with `file_copy` (host-side file/tree copying —
// atomic per file, all-or-nothing per tree, source unrestricted like
// file_read, destination jailed; the only way a generated image in MEDIA
// reaches a repo without passing through the conversation, 2026-08-21).
// Media & Vision is new with `image_view` (2026-08-20, the media wave:
// the image itself returned to the model as an image block — the first
// tool whose result is not text), then 1 → 2 with `image_generate` (Wave 2,
// same day: Gemini image models via the Interactions API, default
// gemini-3-pro-image, full-res file in MEDIA + a normalized copy back to
// the model).
// System went 4 → 3 when `check_update` was removed (2026-09-27): it asked
// GitHub whether upstream WardSONDB had a release other than a hardcoded
// "0.1.0", for a database that is vendored into an immutable rootfs. The
// first tool ever REMOVED — the count fell, 116 → 115. `file_offer`
// (2026-10-08) hands the operator a workspace file as a download: 116;
// `reminder_list` the same day: 117. `knowledge_restore` (2026-10-30), the
// dump and the removal records back into the graph: 119. System went 3 → 4
// with `update_check` (2026-11-15): the OS has an updater now, and the tool
// runs its check, the signed manifest at the update source against the
// running release; it applies nothing: 120. System went 4 → 5 with
// `native_ask` (2026-11-22, experimental): one question to the model that
// runs on the machine, from a session another provider leads; the calls it
// asks for are reported and never run: 121. Filesystem went 13 → 14 with
// `document_read` (2026-11-29): the text of a PDF, Word, Excel, PowerPoint or
// OpenDocument file as Markdown, read by confined readers: 122. A
// fourteenth category, Swarm, with `swarm_status`, `swarm_send` and
// `swarm_await` (2026-12-10, embraOS-Epoch-Swarm, experimental): the epoch
// this instance is in, one message to its members, a wait for their
// answers: 125. Swarm went 3 → 5 with `ledger_append` and `ledger_query`
// (2026-12-18, the epoch's ledger): a record written into what the epoch
// keeps, and that record read: 127.
const CATEGORY_COUNTS: &[(&str, &str, usize)] = &[
    ("system", "System", 5),
    ("memory_knowledge", "Memory & Knowledge", 7),
    ("self_awareness", "Self-Awareness", 5),
    ("time_context", "Time & Context", 3),
    ("utility", "Utility", 2),
    ("security", "Security", 6),
    ("engineering", "Engineering", 48),
    ("filesystem", "Filesystem", 14),
    ("scheduling", "Scheduling", 4),
    ("sessions", "Sessions", 10),
    ("knowledge_graph", "Knowledge Graph", 13),
    ("guardian", "Guardian (dynamic tools)", 3),
    ("media", "Media & Vision", 2),
    ("swarm", "Swarm (experimental)", 5),
];

pub fn default_tools_registry_doc() -> serde_json::Value {
    let categories: serde_json::Map<String, serde_json::Value> = CATEGORY_COUNTS
        .iter()
        .map(|(key, _, count)| ((*key).to_string(), serde_json::json!(count)))
        .collect();
    let total: usize = CATEGORY_COUNTS.iter().map(|(_, _, c)| c).sum();
    serde_json::json!({
        "policy": "all_enabled",
        "sealed_at": chrono::Utc::now().to_rfc3339(),
        "categories": categories,
        "tool_count": total,
    })
}

pub fn tool_summary_message(name: &str) -> String {
    let total: usize = CATEGORY_COUNTS.iter().map(|(_, _, c)| c).sum();
    let categories_list = CATEGORY_COUNTS
        .iter()
        .map(|(_, label, count)| format!("  - {label} ({count})"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "=== Phase 4: Initial Toolset ===\n\
         All {total} built-in tools are enabled by default for {name}.\n\
         \n\
         {categories_list}\n\
         \n\
         Safety:\n\
         \x20 - Filesystem and git writes are restricted to /embra/workspace.\n\
         \x20 - SSH and port scans are restricted to RFC 1918 / loopback addresses.\n\
         \n\
         \u{2192} Advancing to Final Confirmation..."
    )
}

/// The model called a phase complete, and its replies in that phase hold no
/// document of it, or a newest one that is not whole. Nothing was stored and
/// the phase is where it was. A phase used to end all the same, on the last
/// JSON of the whole conversation: a soul phase that ended in prose sealed the
/// identity document as the soul, and one with no JSON before it sealed
/// nothing and said that it had.
#[derive(Debug, thiserror::Error)]
pub enum NoDocument {
    #[error("none of its replies in this phase holds {0}")]
    Unwritten(&'static str),
    #[error("the newest version of {0} in this phase is not whole: it was cut, it is no JSON, or it stands in no code block of its own")]
    NotWhole(&'static str),
    /// A change can be written as the part that changed.
    #[error("the newest version of {0} in this phase lacks what the one before it had: {1}")]
    Shortened(&'static str, String),
}

impl NoDocument {
    /// What the model reads in front of the operator's next message after it:
    /// the operator need not know the document's shape.
    pub fn note(&self) -> String {
        let (why, what_to_do) = match self {
            NoDocument::Unwritten(_) => ("none of your replies in it holds its document".to_string(), "Write the whole document"),
            NoDocument::NotWhole(_) => ("the newest version of its document is not whole: it was cut, it is no JSON, or it stands in no code block".to_string(), "Write the whole document again"),
            NoDocument::Shortened(_, parts) => (format!("the newest version of its document lacks what the one before it had: {parts}"), "Write the whole document again, a part that is to go as an empty one,"),
        };
        format!(
            "[This phase is still open. You called it complete, and {why}. \
{what_to_do} in one ```json code block, in the shape your instructions give, and ask for confirmation. Only then call the phase complete.]"
        )
    }
}

/// What the operator types at the question before the seal to go back to the
/// identity, which is sealed with the soul.
pub const BACK_TO_THE_IDENTITY: &str = "back to identity";

/// What an operator types to seal `canonical`, a soul of the conversation or an
/// imported one. The number comes from what would be sealed, so that an answer
/// to another version, or to an identity that has changed since, is none to
/// this one (one in ten thousand fits by chance).
pub fn words_that_seal(canonical: &serde_json::Value) -> Result<String> {
    let hash = super::compute_soul_hash(canonical)?;
    Ok(format!("seal {:04}", u32::from_str_radix(&hash[..8], 16)? % 10_000))
}

/// What the model reads in front of the operator's words where these were not
/// the ones that seal. They can be the answer to its own question: a version
/// that it only proposed is asked about too, at a console that comes back.
pub const NOT_AGREED: &str = "[This phase is still open, and nothing is sealed. embraOS has shown the operator your identity and the newest soul you wrote, and seals them once they confirm them to embraOS itself. Their message below is meant for you, and can have been sent before they saw that. \
If they want something changed, settle it with them and write the whole soul document again in one ```json code block. Once they are content with the newest version, call the phase complete, and embraOS asks them again. Your identity was settled in the phase before this one: to change it, they answer that question with \"back to identity\".]";

/// What the identity phase opens on where the operator went back to it. The
/// document stands in it: where a console attached anew since that phase,
/// nothing else of the conversation has it.
pub fn back_to_the_identity(identity: &Option<serde_json::Value>) -> String {
    let parts: serde_json::Map<String, serde_json::Value> = IDENTITY
        .parts
        .iter()
        .filter_map(|part| Some((part.to_string(), identity.as_ref()?.get(part)?.clone())))
        .collect();
    format!(
        "Nothing is sealed yet. Let's go back to your identity first, there is something in it that I want to change. This is how it stands:\n\n```json\n{}\n```\n\nAsk me what is to change, and write the whole document again.",
        pretty(&Some(parts.into()))
    )
}

/// The operator goes back to the identity: its phase is open again. The stored
/// document is marked and stays until another takes its place, so that a
/// console that comes later, or the next start, goes on in that phase too and
/// has the identity as it stood.
pub async fn reopen_the_identity(state: &mut LearningState, db: &WardsonDbClient) -> Result<()> {
    // What is stored by now is what it goes back to: another console can have
    // put it there.
    if let Some(stored) = stored_identity(db).await? {
        db.patch_document("memory.identity", "identity", &serde_json::json!({"reopened": true})).await?;
        state.identity = Some(stored);
    }
    if let Agreement::Asked { soul, .. } = std::mem::take(&mut state.agreement) {
        state.soul_before = Some(soul);
    }
    state.reopened = true;
    state.asked = false;
    state.phase = LearningPhase::IdentityFormation;
    Ok(())
}

/// What a soul is sealed as: one graph with the identity of the phase before
/// it. What the operator is shown and what is sealed both come from here.
pub fn graph_to_seal(state: &LearningState, soul: &serde_json::Value, name: &str) -> crate::identity_graph::format::IdentityGraph {
    transform::flat_to_graph(state.identity.as_ref().unwrap_or(&serde_json::json!({})), soul, name)
}

/// The identity that is stored, if one is.
async fn stored_identity(db: &WardsonDbClient) -> Result<Option<serde_json::Value>> {
    match db.read("memory.identity", "identity").await {
        Ok(stored) => Ok(Some(stored)),
        Err(e) if crate::db::error::is_not_found(&e) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("the stored identity could not be read: {e}")),
    }
}

/// Takes up the identity that is stored by now: another console can have gone
/// back to it and put another in its place. The name that it gives, where the
/// configuration has another one still: the power can have gone between the
/// two.
async fn take_the_stored_identity(state: &mut LearningState, db: &WardsonDbClient, config: &SystemConfig) -> Result<Option<String>> {
    let Some(stored) = stored_identity(db).await? else { return Ok(None) };
    let has_the_name = stored["name"].as_str().is_some_and(|name| name.trim() == config.name);
    let renamed_to = if has_the_name { None } else { sync_name_from_identity(db, config, &stored).await };
    state.identity = Some(stored);
    Ok(renamed_to)
}

/// Ends an identity phase that was open again: `identity` takes the place of
/// the one its operator went back from. Where another console has ended the
/// phase first, what it stored is kept and adopted, as in every phase.
async fn replace_the_reopened(db: &WardsonDbClient, identity: serde_json::Value) -> Result<serde_json::Value> {
    if let Some(stored) = stored_identity(db).await?
        && stored["reopened"] != true
    {
        return Ok(stored);
    }
    replace_document(db, "memory.identity", &identity, "identity").await?;
    Ok(identity)
}

/// The newest soul of the phase, whether or not the model called the phase
/// complete with it.
pub fn newest_soul(state: &LearningState) -> Result<serde_json::Value, NoDocument> {
    let own = state.conversation_history.get(state.phase_began..).unwrap_or_default();
    last_document(own, &SOUL, state.soul_before.as_ref())
}

/// The document a phase ends with.
struct Kind {
    /// How the operator is told of it.
    what: &'static str,
    /// Its parts, as the phase's instructions name them.
    parts: &'static [&'static str],
    /// What an object is known by as one.
    is_one: fn(&serde_json::Value) -> bool,
}

const PROFILE: Kind = Kind {
    what: "the operator's profile",
    parts: &["name", "role", "background", "communication", "boundaries"],
    is_one: |doc| doc.as_object().is_some_and(|doc| !doc.is_empty()),
};
const IDENTITY: Kind = Kind {
    what: "the identity document",
    parts: &["name", "personality", "traits", "voice", "values_in_practice"],
    is_one: transform::holds_an_identity,
};
const SOUL: Kind = Kind {
    what: "the soul document",
    parts: &["purpose", "ethical_lines", "values", "surviving_constraints"],
    is_one: transform::holds_a_soul,
};

/// Returns `Some(new_name)` when Phase 2's identity document carried a
/// valid name differing from `config.name` and it was synced to the
/// persisted config (see [`sync_name_from_identity`]); `None` otherwise.
///
/// A phase before the toolset ends with its own document alone: one the
/// model wrote in this phase, with something in it that is the phase's
/// (`transform::holds_an_identity`, `transform::holds_a_soul`). Without one
/// it does not end: [`NoDocument`].
pub async fn handle_phase_complete(
    state: &mut LearningState,
    db: &WardsonDbClient,
    config: &SystemConfig,
) -> Result<Option<String>> {
    let own = state.conversation_history.get(state.phase_began..).unwrap_or_default();
    let mut renamed_to: Option<String> = None;

    match state.phase {
        LearningPhase::UserConfiguration => {
            let profile = last_document(own, &PROFILE, None)?;
            // Stored first, and into the state only then: a write that
            // fails leaves the phase and its state as they were.
            let kept = persist_or_adopt(db, "memory.user", &profile, "user", "User profile").await?;
            state.user_profile = Some(kept);
            state.phase = LearningPhase::IdentityFormation;
        }
        LearningPhase::IdentityFormation => {
            let identity = last_document(own, &IDENTITY, state.identity.as_ref().filter(|_| state.reopened))?;
            let kept = if state.reopened {
                replace_the_reopened(db, identity).await?
            } else {
                persist_or_adopt(db, "memory.identity", &identity, "identity", "Identity").await?
            };
            renamed_to = sync_name_from_identity(db, config, &kept).await;
            state.identity = Some(kept);
            state.reopened = false;
            state.phase = LearningPhase::SoulDefinition;
        }
        LearningPhase::SoulDefinition => {
            // No seal without the words the operator was shown for what is
            // sealed, whichever way leads here. Without them, or where it is
            // no longer what they were shown, the phase is where it was and
            // they are asked (`Agreement::Asked`).
            let (soul, typed) = match std::mem::take(&mut state.agreement) {
                Agreement::Given { soul, words } => (soul, Some(words)),
                Agreement::None | Agreement::Asked { .. } => (newest_soul(state)?, None),
            };
            // A seal that was handed over is tried again as it was.
            if state.made_at.is_none() {
                match take_the_stored_identity(state, db, config).await {
                    Ok(renamed) => renamed_to = renamed,
                    Err(e) => {
                        if let Some(words) = typed {
                            state.agreement = Agreement::Asked { soul, words };
                        }
                        return Err(e);
                    }
                }
            }
            let name = renamed_to.as_deref().unwrap_or(&config.name);
            // Graph-era seal (kg-native-identity): the sealed inner
            // value is the deterministic star graph transformed from
            // the flat identity+soul documents. seal_soul hashes whatever
            // inner value it receives (to_string_pretty → SHA-256 → STATE
            // hash file).
            let graph = graph_to_seal(state, &soul, name);
            // Canonical display name = the validated config name (the
            // Phase-2 sync already arbitrated it); the sealed doc and
            // SystemConfig agree at seal time.
            let canonical = graph.canonicalize(name);
            let words = words_that_seal(&canonical)?;
            if typed.as_ref() != Some(&words) {
                state.agreement = Agreement::Asked { soul, words };
                return Ok(renamed_to);
            }
            if let Err(e) = super::seal_soul(db, &canonical, &mut state.made_at).await {
                // One that is not finished is tried again under the same
                // words. After one that was refused they are asked again.
                state.agreement = if e.is::<super::Unfinished>() { Agreement::Given { soul, words } } else { Agreement::Asked { soul, words } };
                return Err(e);
            }
            // Kept FLAT in state for the Phase-5 confirmation display —
            // it is what the operator co-authored.
            state.soul = Some(soul);
            tracing::info!(
                "Soul sealed (identity graph: {} nodes, {} edges)",
                graph.nodes.len(),
                graph.edges.len()
            );
            // KG projection + memory.user flat→graph transition.
            // Best-effort AFTER the irreversible seal: the next start does
            // what is left of it.
            crate::identity_graph::project::complete_graph_transition(
                db,
                &graph,
                crate::identity_graph::ORIGIN_LEARNED,
            )
            .await;
            state.phase = LearningPhase::InitialToolset;
        }
        LearningPhase::InitialToolset => {
            let tools = default_tools_registry_doc();
            state.tools_config = Some(tools.clone());
            persist_document(db, "tools.registry", &tools, None).await?;
            tracing::info!("Tools config persisted (all_enabled policy)");
            state.phase = LearningPhase::Confirmation;
        }
        LearningPhase::Confirmation => {
            state.phase = LearningPhase::Complete;
            tracing::info!("Learning mode complete");
        }
        LearningPhase::Complete => {}
    }

    Ok(renamed_to)
}

/// Phase-2 identity → config name sync. The wizard's Step-1 name is
/// chosen before the intelligence exists; Phase 2 literally asks it
/// "Is the name {name} right?" and the operator-agreed answer lands in
/// the identity document — but `SystemConfig.name` (the prompt's
/// `You are {name}` line, the console prefix, the status bar) never
/// followed. This closes that divergence: a valid identity name that
/// differs from the config name is persisted to config. Learning
/// dispatches no tools, so this write-time sync is the pre-seal rename
/// mechanism (post-seal renames go through the `set_name` tool).
/// Failures are logged, never fatal — the wizard name stands.
async fn sync_name_from_identity(
    db: &WardsonDbClient,
    config: &SystemConfig,
    identity: &serde_json::Value,
) -> Option<String> {
    let proposed = identity.get("name").and_then(|v| v.as_str())?;
    sync_name_to_config(db, config, proposed).await
}

/// Validate + persist a proposed display name into `config.system`.
/// Shared by the Phase-2 identity sync above and the import flow (an
/// imported graph's display name lands here). Failures are logged, never
/// fatal — the current name stands.
pub(crate) async fn sync_name_to_config(
    db: &WardsonDbClient,
    config: &SystemConfig,
    proposed: &str,
) -> Option<String> {
    let new_name = match crate::config::validate_intelligence_name(proposed) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(
                target: "learning",
                proposed,
                error = %e,
                "proposed display name rejected; keeping the current name"
            );
            return None;
        }
    };
    if let Err(e) = crate::config::update(db, |cfg| cfg.is_called(new_name.clone())).await {
        tracing::warn!(target: "learning", error = %e, "the display name was not taken into the configuration");
        return None;
    }
    if new_name == config.name {
        return None;
    }
    tracing::info!(
        target: "learning",
        old = %config.name,
        new = %new_name,
        "config display name synced"
    );
    Some(new_name)
}

async fn persist_document(
    db: &WardsonDbClient,
    collection: &str,
    doc: &serde_json::Value,
    doc_id: Option<&str>,
) -> Result<()> {
    if !db.collection_exists(collection).await? {
        db.create_collection(collection).await?;
    }
    let mut write_doc = doc.clone();
    if let (Some(id), Some(obj)) = (doc_id, write_doc.as_object_mut()) {
        obj.insert("_id".into(), serde_json::json!(id));
    }
    db.write(collection, &write_doc).await?;
    Ok(())
}

/// Puts `doc` in the place of the phase's stored document.
async fn replace_document(db: &WardsonDbClient, collection: &str, doc: &serde_json::Value, doc_id: &str) -> Result<()> {
    let mut doc = doc.clone();
    if let Some(fields) = doc.as_object_mut() {
        fields.insert("_id".into(), serde_json::json!(doc_id));
    }
    match db.update(collection, doc_id, &doc).await {
        Err(e) if crate::db::error::is_not_found(&e) => db.write(collection, &doc).await.map(drop),
        replaced => replaced,
    }
}

/// Store a phase's document under its fixed id and answer the document
/// that stands in the store: `doc`, or the one already there.
///
/// One is already there when another console finished the same phase first
/// (the web console keeps a console of its own attached beside a chat
/// client's, and each runs its own learning loop). That document is kept
/// as it is and adopted: it is what the other console's later phases were
/// built on, and after a seal `memory.user` is the graph the seal made of
/// it, which a flat profile must never replace. The write used to fail
/// there with the store's conflict, and the loop took the failure for a
/// phase to run again.
async fn persist_or_adopt(
    db: &WardsonDbClient,
    collection: &str,
    doc: &serde_json::Value,
    doc_id: &str,
    what: &str,
) -> Result<serde_json::Value> {
    if !db.collection_exists(collection).await? {
        // Two consoles may both find it missing; the second create is told so.
        if let Err(e) = db.create_collection(collection).await
            && !crate::db::error::is_conflict(&e)
        {
            return Err(e);
        }
    }
    let mut write_doc = doc.clone();
    if let Some(obj) = write_doc.as_object_mut() {
        obj.insert("_id".into(), serde_json::json!(doc_id));
    }
    match db.write(collection, &write_doc).await {
        Ok(_) => {
            tracing::info!("{what} persisted");
            Ok(doc.clone())
        }
        Err(e) if crate::db::error::is_conflict(&e) => {
            let stored = db.read(collection, doc_id).await?;
            tracing::info!(
                target: "learning",
                collection,
                id = doc_id,
                "{what}: another console stored the phase's document first; kept and adopted"
            );
            Ok(stored)
        }
        Err(e) => Err(e),
    }
}

/// The phase's newest document in the model's `messages`, or why there is
/// none. The operator's own messages are never read.
///
/// The newest is the one that was written last, behind another one in the
/// same reply, in a fence without a label or under a key of its own. It is
/// taken for the one the operator agreed to: what was said of it is not read
/// here, and of a soul they are asked ([`Agreement`]). The seal is for good, so
/// there is none where that one is not whole, and never the one before it. Not whole is one that does not read, cut in
/// its middle or no JSON; one that lacks a part the whole one before it had;
/// and, once the phase has a document in a fence, one that stands in a
/// sentence, which can be the newest version and as well a part the model
/// offers to add to it. `before` is the whole one that an earlier phase left,
/// where the operator went back: a first version here can be a part as well.
fn last_document(messages: &[crate::brain::Message], kind: &Kind, before: Option<&serde_json::Value>) -> Result<serde_json::Value, NoDocument> {
    let mut newest = Err(NoDocument::Unwritten(kind.what));
    let mut whole: Option<serde_json::Value> = before.cloned();
    let mut fenced = false;
    // Where the reply before this one ended inside a document: whether that
    // one stood in a fence.
    let mut cut: Option<bool> = None;
    for message in messages.iter().filter(|message| message.role == "assistant") {
        let text = match cut {
            None => Cow::Borrowed(message.content.as_str()),
            // Nothing but more of that document, and cut as well: it is open still.
            Some(in_a_fence) => match behind_a_cut(&message.content, in_a_fence) {
                Some(text) => text,
                None => continue,
            },
        };
        let (found, open) = documents_in(&text);
        cut = open;
        for Found { document, in_a_fence } in found {
            let own = match document {
                Some(document) if (kind.is_one)(&document) => Some(document),
                Some(serde_json::Value::Object(fields)) => {
                    let alone = fields.len() == 1;
                    match fields.into_iter().map(|(_, held)| held).find(|held| held.is_object() && (kind.is_one)(held)) {
                        // It stands under its name, `{"soul": {…}}`.
                        Some(own) if alone => Some(own),
                        // Beside something else: nobody can tell what the two are.
                        Some(_) => None,
                        // Another object than the phase's: an example, an aside.
                        None => continue,
                    }
                }
                // Cut, no JSON, or a list, which can be the part that changed.
                _ => None,
            };
            newest = match own {
                Some(own) if in_a_fence || !fenced || whole.as_ref() == Some(&own) => {
                    let lacks: Vec<&str> = kind.parts.iter().copied().filter(|part| whole.as_ref().is_some_and(|whole| whole.get(part).is_some()) && own.get(part).is_none()).collect();
                    if lacks.is_empty() {
                        whole = Some(own.clone());
                        Ok(own)
                    } else {
                        Err(NoDocument::Shortened(kind.what, lacks.join(", ")))
                    }
                }
                _ => Err(NoDocument::NotWhole(kind.what)),
            };
            fenced = fenced || in_a_fence;
        }
    }
    newest
}

/// What a reply has of its own where the one before it ended inside a
/// document: it goes on with that one first, whose objects are parts of it, or
/// it begins anew. `None` where it is nothing but more of it, and cut as well.
fn behind_a_cut(text: &str, in_a_fence: bool) -> Option<Cow<'_, str>> {
    let spans = object_spans(text);
    let closes_nothing_here = |(at, _): &(usize, &str)| !spans.iter().any(|(start, end)| (start..end).contains(&at));
    // Such a brace closes what was cut. The rest ends there, and the fence it
    // stood in behind it.
    if let Some((at, _)) = text.rmatch_indices('}').find(closes_nothing_here) {
        let behind = &text[at + 1..];
        return Some(Cow::Borrowed(behind.trim_start().strip_prefix("```").unwrap_or(behind)));
    }
    // With a comma or a bracket behind it an object is a part of a larger one.
    if spans.iter().any(|&(_, end)| text[end..].trim_start().starts_with([',', ']'])) {
        return None;
    }
    // What the reply opens on stands in the fence that is open still.
    Some(if in_a_fence && text.trim_start().starts_with('{') { Cow::Owned(format!("```\n{text}")) } else { Cow::Borrowed(text) })
}

/// A JSON document of a reply, or the place of one that does not read.
#[derive(Debug, PartialEq)]
struct Found {
    document: Option<serde_json::Value>,
    in_a_fence: bool,
}

/// The JSON documents of one reply in the order they stand there, and, where
/// the reply ends inside one, whether that one stands in a fence. A document
/// is what a ```json block holds, and every object elsewhere that reads, or
/// that opens with a key and does not: a brace in a sentence opens none. This
/// decides what `seal_soul` seals, so `extraction_tests` pins it.
fn documents_in(text: &str) -> (Vec<Found>, Option<bool>) {
    let mut found = Vec::new();
    let mut rest = text;
    let mut open;
    loop {
        let Some((before, fence)) = rest.split_once("```") else {
            open = objects_in(rest, false, &mut found).then_some(false);
            break;
        };
        objects_in(before, false, &mut found);
        let body = fence.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
        let labelled = fence[..fence.len() - body.len()].eq_ignore_ascii_case("json");
        // A string of the document can hold the marks of a fence: the block
        // ends where what it holds reads, or else at the first of them.
        let mut ends = body.match_indices("```").map(|(at, _)| at).filter(|_| labelled);
        if let Some((document, at)) = ends.find_map(|at| Some((serde_json::from_str(body[..at].trim()).ok()?, at))) {
            found.push(Found { document: Some(document), in_a_fence: true });
            rest = &body[at + 3..];
            continue;
        }
        let (inside, behind) = body.split_once("```").map_or((body, None), |(inside, behind)| (inside, Some(behind)));
        let before_it = found.len();
        open = objects_in(inside, true, &mut found).then_some(true);
        if labelled && found.len() == before_it {
            found.push(Found { document: None, in_a_fence: true });
            open = Some(true);
        }
        let Some(behind) = behind else { break };
        rest = behind;
    }
    (found, open)
}

/// The objects of a text that holds no fence, or of what a fence holds, and
/// whether the last is left open.
fn objects_in(text: &str, in_a_fence: bool, found: &mut Vec<Found>) -> bool {
    let opens_with_a_key = |at: usize| text[at + 1..].trim_start().starts_with('"');
    let spans = object_spans(text);
    for &(start, end) in &spans {
        match serde_json::from_str(&text[start..end]) {
            Ok(document) => found.push(Found { document: Some(document), in_a_fence }),
            Err(_) if opens_with_a_key(start) => found.push(Found { document: None, in_a_fence }),
            Err(_) => {}
        }
    }
    // Left open: what stands behind the last whole object.
    let behind = spans.last().map_or(0, |&(_, end)| end);
    let open = text[behind..].match_indices('{').any(|(at, _)| opens_with_a_key(behind + at));
    if open {
        found.push(Found { document: None, in_a_fence });
    }
    open
}

/// The byte spans of every balanced `{…}` at the top level of `text`,
/// string-aware: a brace inside a string does not count, and an escaped
/// quote does not end the string (`db/client.rs::literal_end` is the same
/// walk). An object left open yields nothing.
fn object_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let (mut depth, mut start, mut i) = (0usize, 0usize, 0usize);
    while i < bytes.len() {
        match bytes[i] {
            b'"' if depth > 0 => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'{' => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    spans.push((start, i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Phase-4 taxonomy is hand-maintained while the registry is
    /// inventory-collected — this pins the two together so adding or
    /// removing a tool without bumping CATEGORY_COUNTS fails loudly
    /// (previously the sum was only a comment).
    #[test]
    fn category_counts_sum_matches_registry() {
        let sum: usize = CATEGORY_COUNTS.iter().map(|(_, _, c)| c).sum();
        assert_eq!(
            sum,
            crate::tools::registry::tool_count(),
            "CATEGORY_COUNTS (learning/phases.rs) drifted from the tool registry — \
             update the category counts alongside the tool change"
        );
    }

    // Deserialized, not a struct literal — SystemConfig has no Default and
    // every literal is a maintenance site for new fields (found by grepping
    // `anthropic_effort:`); serde fills everything past
    // the required strings.
    fn test_config() -> SystemConfig {
        serde_json::from_value(serde_json::json!({
            "name": "Embra",
            "api_key": "k",
            "timezone": "UTC",
            "deployment_mode": "phase1",
            "created_at": "",
            "version": "test"
        }))
        .expect("minimal config deserializes")
    }

    fn confirmation_state(soul: serde_json::Value) -> LearningState {
        let mut state = LearningState::new();
        state.phase = LearningPhase::Confirmation;
        state.user_profile = Some(serde_json::json!({"name": "William"}));
        state.soul = Some(soul);
        state.tools_config = Some(serde_json::json!({"enabled": "all"}));
        state
    }

    /// Import path: `state.soul` is the sealed graph and `state.identity`
    /// is None. The confirmation prompt must present the graph as the
    /// identity — not an empty "Your identity:" section the model reads
    /// as "identity was never populated" — and must not re-warn about a
    /// seal that already happened at import confirm.
    #[test]
    fn confirmation_prompt_graph_soul_names_the_import_no_empty_identity() {
        let config = test_config();
        let graph = serde_json::json!({
            "format": "graph.v1",
            "name": "Meridian",
            "nodes": [{"id": "meridian", "type": "self", "text": "A lattice."}],
            "edges": []
        });
        let prompt = system_prompt_for_phase(&confirmation_state(graph), &config);
        assert!(prompt.contains("imported"), "must name the import");
        assert!(
            prompt.contains("ALREADY sealed"),
            "must say the seal already happened"
        );
        assert!(
            !prompt.contains("2. Your identity: \n"),
            "empty identity section leaked"
        );
        assert!(!prompt.contains("The soul document is ALREADY sealed"), "the other path's sentence leaked into the import's");
        assert!(prompt.contains("A lattice."), "graph prose not rendered");
    }

    /// The conversational path keeps its own template: the graph branch keys
    /// on the soul's SHAPE, and the conversation holds the FLAT soul in state
    /// for this display. Both say of the seal what is so: it was made before
    /// this phase began, and no answer here takes it back.
    #[test]
    fn confirmation_prompt_flat_soul_takes_the_legacy_template() {
        let config = test_config();
        let mut state = confirmation_state(serde_json::json!({
            "purpose": "continuity",
            "ethical_lines": ["never lie"]
        }));
        state.identity = Some(serde_json::json!({"voice": "direct"}));
        let prompt = system_prompt_for_phase(&state, &config);
        assert!(prompt.contains("2. Your identity:"), "identity section present");
        assert!(prompt.contains("The soul document is ALREADY sealed") && !prompt.contains("becomes immutable"), "{prompt}");
        assert!(!prompt.contains("imported"), "import wording leaked");
    }
}

#[cfg(test)]
mod extraction_tests {
    //! What becomes the sealed soul (#53 b5): the document that was written
    //! last, whole and string-aware, never a user turn's, and none where that
    //! one is not whole.
    use super::{Found, Kind, NoDocument, SOUL, documents_in};
    use crate::brain::Message;
    use serde_json::{Value, json};

    /// The phase's newest document, in a phase the operator did not come back to.
    fn last_document(messages: &[crate::brain::Message], kind: &Kind) -> Result<serde_json::Value, NoDocument> {
        super::last_document(messages, kind, None)
    }

    /// Any object, as the document of a phase without parts.
    const ANY: Kind = Kind { what: "it", parts: &[], is_one: |_| true };

    /// The reply's last document, where it reads.
    fn last(text: &str) -> Option<Value> {
        documents_in(text).0.pop().and_then(|found| found.document)
    }

    #[test]
    fn a_stray_brace_beside_a_fenced_block_is_no_document() {
        let text = "Here is the soul { not json. Then:\n```json\n{\"name\":\"Embra\",\"values\":[1,2]}\n```\nDone.";
        assert_eq!(documents_in(text), (vec![Found { document: Some(json!({"name":"Embra","values":[1,2]})), in_a_fence: true }], None));
        assert_eq!(documents_in("As in {this way}. Then { so."), (vec![], None));
    }

    #[test]
    fn a_bare_object_parses_without_a_fence() {
        assert_eq!(last("the document {\"k\":\"v\"} ends here"), Some(json!({"k":"v"})));
        assert_eq!(last("the document\n```\n{\"k\":\"v\"}\n```\nends here"), Some(json!({"k":"v"})), "a fence without a label");
        assert_eq!(last("```json\n{\"k\":\"v\"}\nAnd no end of the fence."), Some(json!({"k":"v"})));
        assert_eq!(last("Inline: ```json {\"k\":\"v\"}``` as well."), Some(json!({"k":"v"})));
    }

    #[test]
    fn a_brace_inside_a_string_does_not_end_the_object() {
        let text = r#"{"purpose":"end a sentence} like this","x":1}"#;
        assert_eq!(last(text), Some(json!({"purpose":"end a sentence} like this","x":1})));
        let text = r#"{"q":"she said \"}\"","x":1}"#;
        assert_eq!(last(text), Some(json!({"q":"she said \"}\"","x":1})));
        // Nor do the marks of a fence end its block there.
        let text = "```json\n{\"q\":\"write ```code``` so\",\"x\":1}\n```\nDone.";
        assert_eq!(documents_in(text), (vec![Found { document: Some(json!({"q":"write ```code``` so","x":1})), in_a_fence: true }], None));
    }

    #[test]
    fn a_nested_object_is_taken_whole() {
        assert_eq!(last(r#"{"a":{"b":1}}"#), Some(json!({"a":{"b":1}})));
        assert_eq!(last(r#"prose {"a":{"b":{"c":[1,{"d":2}]}}} prose"#), Some(json!({"a":{"b":{"c":[1,{"d":2}]}}})));
    }

    #[test]
    fn the_last_assistant_turn_with_json_wins_and_a_user_turn_is_never_read() {
        let history = [
            Message::assistant("no json here"),
            Message::user("```json\n{\"from\":\"user\"}\n```"),
            Message::assistant("```json\n{\"pick\":\"me\"}\n```"),
            Message::assistant("no json"),
        ];
        assert_eq!(last_document(&history, &ANY).unwrap(), json!({"pick":"me"}));
        let only_user = [Message::user("```json\n{\"from\":\"user\"}\n```")];
        assert!(matches!(last_document(&only_user, &ANY), Err(NoDocument::Unwritten("it"))));
        // One that is not wanted is passed over for an earlier one that is.
        let corrected = [Message::assistant("```json\n{\"pick\":\"me\"}\n```"), Message::assistant("{\"an\":\"aside\"}")];
        assert_eq!(last_document(&corrected, &Kind { is_one: |doc| doc.get("pick").is_some(), ..ANY }).unwrap(), json!({"pick":"me"}));
        // A model that writes none of them in a fence is taken at its last.
        let bare = [Message::assistant("{\"pick\":\"one\"}"), Message::assistant("Better {\"pick\":\"two\"} then.")];
        assert_eq!(last_document(&bare, &ANY).unwrap(), json!({"pick":"two"}));
    }

    /// Of two in one reply the one that was written last, and where that one
    /// is not whole, none: the first was taken, and could be sealed.
    #[test]
    fn of_two_documents_in_one_reply_the_last_decides() {
        let old = "```json\n{\"draft\":1}\n```";
        let kind = Kind { is_one: |doc| doc.get("draft").or(doc.get("final")).is_some(), ..ANY };
        let of = |text: &str| last_document(&[Message::assistant(format!("{old}\ncorrected:\n{text}"))], &kind);
        for new in [
            "```json\n{\"final\":2}\n```",
            "```\n{\"final\":2}\n```\nDoes that hold?",
            "```JSON\n{\"final\":2}\n```",
            "```json {\"final\":2}```",
            "```json\n{\"final\":2}\n// as agreed\n```",
            "```json\n{\"final\":2}\nwithout an end",
            "```json\n{\"soul\": {\"final\":2}}\n```",
        ] {
            assert_eq!(of(new).unwrap(), json!({"final":2}), "{new}");
        }
        for not_whole in [
            "```json\n{\"final\":2,\n```",
            "```json\n{broken\n```",
            "```json\n{\"final\": \"and so",
            "```json\n{\"final\": \"and so\n```\nDoes that hold?",
            "{\"final\": \"and so",
            "```\n{\"final\":2,}\n```",
            "```json\n```",
            // Beside something else, and a list, which can be what changed.
            "```json\n{\"name\": \"Aster\", \"soul\": {\"final\":2}}\n```",
            "```json\n[\"candor\", \"patience\"]\n```",
            // The newest version, or a part that is offered: nobody can tell.
            "{\"final\":2}",
            "Shall I add {\"final\":2} to it?",
        ] {
            assert!(matches!(of(not_whole), Err(NoDocument::NotWhole("it"))), "{not_whole}: {:?}", of(not_whole));
        }
        // Nothing that was begun, and the same again: the one there is stands.
        for stands in ["As in { this", "Then {so}.", "`{`", "```\nplain text\n```", "Or an {\"aside\": 1}.", "So it is {\"draft\":1}."] {
            assert_eq!(of(stands).unwrap(), json!({"draft":1}), "{stands}");
        }
        assert_eq!(last("no object at all"), None);
    }

    /// The reply behind one that was cut inside a document goes on with it:
    /// an object in there is a part of it.
    #[test]
    fn the_rest_of_a_document_that_was_cut_is_none_of_its_own() {
        let begun = |cut: &str, rest: &[&str]| [Message::assistant(cut)].into_iter().chain(rest.iter().map(|text| Message::assistant(*text))).collect::<Vec<_>>();
        for cut in ["```json\n{\"a\": {\"b\": 1}, \"c\": ", "{\"a\": {\"b\": 1}, \"c\": ", "```json\n"] {
            for rest in [&["{\"d\": 2}}\n```\nDoes that hold?"][..], &["{\"d\": 2}}\nDoes that hold?"], &["{\"d\": 2}, \"e\": ", "{\"f\": 3}}\n```", "Settled."]] {
                assert!(matches!(last_document(&begun(cut, rest), &ANY), Err(NoDocument::NotWhole("it"))), "{cut} {rest:?}");
                let mut again = begun(cut, rest);
                again.push(Message::assistant("Whole:\n```json\n{\"g\": 4}\n```"));
                assert_eq!(last_document(&again, &ANY).unwrap(), json!({"g": 4}), "{cut} {rest:?}");
            }
        }
    }

    /// A reply that begins the document anew behind a cut one holds it, in
    /// whatever form the model writes it. With a label alone to know it by,
    /// one without fences never ended its phase.
    #[test]
    fn a_document_that_is_begun_anew_behind_a_cut_is_read_in_any_form() {
        for cut in ["```json\n{\"a\": \"and so", "{\"a\": \"and so", "```json\n"] {
            let stood_in_a_fence = cut.starts_with("```");
            for (anew, fenced) in [
                ("Once more:\n```json\n{\"g\": 4}\n```\nDoes that hold?", true),
                ("Once more:\n```\n{\"g\": 4}\n```", true),
                ("```JSON\n{\"g\": 4}\n```", true),
                ("{\"g\": 4}\n```\nDoes that hold?", stood_in_a_fence),
                ("Once more: {\"g\": 4}", false),
            ] {
                let messages = [Message::assistant(cut), Message::user("go on"), Message::assistant(anew)];
                let read = last_document(&messages, &ANY);
                // In a sentence it counts where the phase had none in a fence.
                if fenced || !stood_in_a_fence {
                    assert_eq!(read.unwrap(), json!({"g": 4}), "{cut} {anew}");
                } else {
                    assert!(matches!(read, Err(NoDocument::NotWhole("it"))), "{cut} {anew}");
                }
            }
        }
    }

    /// A change can come back as the part that changed. Sealed, it left the
    /// soul without the others: a version that lacks a part the whole one
    /// before it had is none, and the model is told which. What the
    /// instructions do not name can go, and a named part goes as an empty one.
    #[test]
    fn a_version_that_lacks_a_part_of_the_one_before_it_is_not_the_document() {
        let fenced = |doc: Value| Message::assistant(format!("```json\n{doc}\n```"));
        let whole = json!({"purpose": "To keep the light on.", "values": ["candor"], "aside": "a note"});
        let part = json!({"values": ["candor", "patience"]});
        let Err(NoDocument::Shortened(_, lacks)) = last_document(&[fenced(whole.clone()), fenced(part.clone())], &SOUL) else { panic!("a part") };
        assert_eq!(lacks, "purpose");
        assert!(NoDocument::Shortened("the soul document", lacks).note().contains("lacks what the one before it had: purpose. Write the whole document again, a part that is to go as an empty one, in one"));
        for next in [json!({"purpose": "To keep the light on.", "values": ["candor", "patience"]}), json!({"purpose": "", "values": ["patience"]}), whole.clone()] {
            assert_eq!(last_document(&[fenced(whole.clone()), fenced(part.clone()), fenced(next.clone())], &SOUL).unwrap(), next);
        }
        assert_eq!(last_document(&[fenced(part.clone())], &SOUL).unwrap(), part, "nothing says that there was more");
    }
}

#[cfg(test)]
mod completion_tests {
    //! What a completed phase writes, against a database that answers as
    //! WardSONDB does.
    use super::*;
    use crate::brain::Message;
    use crate::config::tests_support::minimal_cfg;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The store's answer to a create that found its document there, as
    /// the brain's log carried it on 2026-11-14.
    fn conflict(id: &str) -> ResponseTemplate {
        ResponseTemplate::new(409).set_body_json(json!({
            "error": {"code": "DOCUMENT_CONFLICT", "message": format!("Document conflict: Document already exists: {id}")},
            "meta": {}, "ok": false,
        }))
    }

    fn stored(doc: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": doc, "meta": {}}))
    }

    /// A state in `phase` whose model just answered `document`.
    fn state_with(phase: LearningPhase, document: &str) -> LearningState {
        let mut state = LearningState::new();
        state.phase = phase;
        state.conversation_history.push(Message::user("kickoff"));
        state.conversation_history.push(Message::assistant(format!("Noted.\n```json\n{document}\n```")));
        state
    }

    /// Two consoles can finish the first phase together: the web console
    /// keeps a console of its own attached beside a chat client's. The
    /// second one's profile used to be refused by the store, and the loop
    /// ran the phase again for it. It adopts the profile that is stored,
    /// writes nothing over it and moves on.
    #[tokio::test]
    async fn a_profile_another_console_stored_first_is_adopted_and_not_written_over() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/memory.user")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.user/docs")).respond_with(conflict("user")).expect(1).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/memory.user/docs/user"))
            .respond_with(stored(json!({"_id": "user", "name": "First Console"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT")).and(path("/memory.user/docs/user")).respond_with(stored(json!({}))).expect(0).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let mut state = state_with(LearningPhase::UserConfiguration, r#"{"name": "Second Console"}"#);

        let renamed = handle_phase_complete(&mut state, &db, &minimal_cfg()).await.expect("no failure");
        assert_eq!(renamed, None);
        assert_eq!(state.phase, LearningPhase::IdentityFormation);
        assert_eq!(state.user_profile, Some(json!({"_id": "user", "name": "First Console"})));
        server.verify().await;
    }

    /// The same for the identity, whose name the first console may have
    /// synced into the configuration already: the adopted document's name
    /// is the one this console goes on with.
    #[tokio::test]
    async fn an_identity_another_console_stored_first_is_adopted_with_its_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/memory.identity")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.identity/docs")).respond_with(conflict("identity")).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/memory.identity/docs/identity"))
            .respond_with(stored(json!({"_id": "identity", "name": "Aster", "voice": "plain"})))
            .mount(&server)
            .await;
        Mock::given(method("PUT")).and(path("/memory.identity/docs/identity")).respond_with(stored(json!({}))).expect(0).mount(&server).await;
        // The name sync reads the configuration and writes it back.
        let mut config_doc = serde_json::to_value(minimal_cfg()).unwrap();
        config_doc["_id"] = json!("config");
        Mock::given(method("GET")).and(path("/config.system")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(stored(config_doc)).mount(&server).await;
        Mock::given(method("POST")).and(path("/config.system/docs")).respond_with(stored(json!({"_id": "config"}))).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let mut state = state_with(LearningPhase::IdentityFormation, r#"{"name": "Borealis", "voice": "warm"}"#);

        let renamed = handle_phase_complete(&mut state, &db, &minimal_cfg()).await.expect("no failure");
        assert_eq!(renamed.as_deref(), Some("Aster"), "the stored identity's name, not this console's");
        assert_eq!(state.phase, LearningPhase::SoulDefinition);
        assert_eq!(state.identity, Some(json!({"_id": "identity", "name": "Aster", "voice": "plain"})));
        server.verify().await;
    }

    /// A write the store refuses for any other reason is a failure: the
    /// phase and its state stay where they were, for the retry.
    #[tokio::test]
    async fn a_write_that_fails_leaves_the_phase_and_its_state_as_they_were() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/memory.user")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.user/docs")).respond_with(ResponseTemplate::new(503).set_body_string("busy")).mount(&server).await;
        Mock::given(method("GET")).and(path("/memory.user/docs/user")).respond_with(stored(json!({}))).expect(0).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let mut state = state_with(LearningPhase::UserConfiguration, r#"{"name": "Operator"}"#);

        let err = handle_phase_complete(&mut state, &db, &minimal_cfg()).await.unwrap_err();
        assert!(err.to_string().contains("503"), "{err}");
        assert_eq!(state.phase, LearningPhase::UserConfiguration);
        assert_eq!(state.user_profile, None);
        server.verify().await;
    }

    /// A phase that the model calls complete without having written its
    /// document stays open, and nothing is stored: not the document of the
    /// phase before it, which was sealed as the soul, and not one of this
    /// phase that is another phase's. An earlier reply of the phase counts,
    /// since the document comes before the operator's confirmation.
    #[tokio::test]
    async fn a_phase_ends_with_a_document_of_its_own_or_not_at_all() {
        const PROFILE: &str = r#"{"name": "Operator", "role": "developer"}"#;
        const IDENTITY: &str = r#"{"name": "Aster", "traits": ["curious"], "voice": "plain"}"#;
        const SOUL: &str = r#"{"purpose": "To keep the light on.", "values": ["candor"]}"#;
        let fenced = |document: &str| Message::assistant(format!("Here it is.\n```json\n{document}\n```\nDoes that hold?"));
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;

        for (phase, before, own, missing) in [
            (LearningPhase::UserConfiguration, None, None, "the operator's profile"),
            (LearningPhase::IdentityFormation, Some(PROFILE), None, "the identity document"),
            (LearningPhase::IdentityFormation, Some(PROFILE), Some(PROFILE), "the identity document"),
            (LearningPhase::SoulDefinition, Some(IDENTITY), None, "the soul document"),
            (LearningPhase::SoulDefinition, Some(IDENTITY), Some(IDENTITY), "the soul document"),
            // A console that attached again: nothing stands before the phase.
            (LearningPhase::SoulDefinition, None, None, "the soul document"),
        ] {
            let mut state = LearningState::new();
            state.phase = phase.clone();
            state.conversation_history.extend(before.map(fenced));
            state.begin_phase("Now this phase.");
            state.conversation_history.extend(own.map(fenced));
            state.operator_says("yes");
            state.conversation_history.push(Message::assistant("Then it is settled."));

            let err = handle_phase_complete(&mut state, &db, &minimal_cfg()).await.expect_err("no document of its own");
            assert!(err.is::<NoDocument>() && err.to_string().ends_with(missing), "{phase:?}: {err}");
            assert_eq!(state.phase, phase, "it stays open");
            assert!(state.user_profile.is_none() && state.identity.is_none() && state.soul.is_none(), "{phase:?}");
        }
        assert!(db.list_collections().await.unwrap().is_empty(), "nothing was stored, and no soul was sealed");

        // Its own, in an earlier reply than the one that ends the phase.
        let mut state = LearningState::new();
        state.phase = LearningPhase::IdentityFormation;
        state.conversation_history.push(fenced(PROFILE));
        state.begin_phase("Now this phase.");
        state.conversation_history.push(fenced(IDENTITY));
        state.operator_says("yes");
        state.conversation_history.push(Message::assistant("Then it is settled."));
        handle_phase_complete(&mut state, &db, &minimal_cfg()).await.expect("a document of its own");
        assert_eq!(state.phase, LearningPhase::SoulDefinition);
        assert_eq!(mem.docs("memory.identity")[0]["voice"], "plain");

        use crate::identity_graph::transform::{holds_a_soul, holds_an_identity};
        // The newest document is the one that was agreed to. Cut in its
        // middle and gone on with, or no JSON, it is not replaced by the one
        // before it; written whole again it is the document.
        let newer = SOUL.replace("candor", "patience");
        let (one, other) = newer.split_at(newer.find("patience").unwrap());
        let whole = |document: &str| fenced(document);
        for (how, tried) in [
            ("cut and gone on with", vec![Message::assistant(format!("With patience, then.\n```json\n{one}")), Message::assistant(format!("{other}\n```\nDoes that hold?"))]),
            ("without a fence", vec![Message::assistant(format!("With patience, then.\n{one}")), Message::assistant(other)]),
            ("no JSON", vec![whole(&newer.replace("]}", ",]}"))]),
        ] {
            let mut messages = vec![whole(SOUL)];
            messages.extend(tried);
            messages.push(Message::assistant("Then it is settled."));
            assert!(matches!(last_document(&messages, &super::SOUL, None), Err(NoDocument::NotWhole(_))), "{how}");
            messages.push(whole(&newer));
            assert_eq!(last_document(&messages, &super::SOUL, None).unwrap(), serde_json::from_str::<serde_json::Value>(&newer).unwrap(), "{how}");
        }
        // A brace or an object of another kind in a later reply takes nothing away.
        let messages = [whole(SOUL), Message::assistant("As in {this way}, or {\"a\": 1}. Settled.")];
        assert!(last_document(&messages, &super::SOUL, None).is_ok());
        // In one reply as in two: the operator said yes to the second, and the phase stays open and says why.
        let mut state = LearningState::new();
        state.phase = LearningPhase::SoulDefinition;
        state.begin_phase("Now this phase.");
        state.conversation_history.push(Message::assistant(format!("As it is:\n```json\n{SOUL}\n```\nWith your change:\n```json\n{one}")));
        state.operator_says("yes");
        state.conversation_history.push(Message::assistant("Then it is settled."));
        let err = handle_phase_complete(&mut state, &db, &minimal_cfg()).await.expect_err("the newest is not whole");
        assert_eq!(err.to_string(), "the newest version of the soul document in this phase is not whole: it was cut, it is no JSON, or it stands in no code block of its own");
        assert!(state.soul.is_none() && state.phase == LearningPhase::SoulDefinition && mem.docs("soul.invariant").is_empty());

        let doc = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert!(holds_a_soul(&doc(SOUL)) && !holds_a_soul(&doc(IDENTITY)) && !holds_a_soul(&doc(r#"{"purpose": " ", "values": []}"#)));
        assert!(holds_an_identity(&doc(IDENTITY)) && !holds_an_identity(&doc(PROFILE)) && !holds_an_identity(&doc(SOUL)));
    }

    /// Whoever calls the soul phase complete: nothing is handed over without
    /// the words that the operator was shown for it, and what these were made
    /// for is what is sealed, whatever the conversation holds by then.
    #[tokio::test]
    async fn no_soul_is_handed_over_without_the_words_it_was_shown_with() {
        let _seals = crate::learning::tests_support::SealsIn::a_scratch("no-words");
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.make("memory.edges");
        let soul = r#"{"purpose": "To keep the light on.", "values": ["candor"]}"#;
        let mut state = state_with(LearningPhase::SoulDefinition, soul);
        state.identity = Some(json!({"name": "Embra", "traits": ["curious"]}));
        let soul: serde_json::Value = serde_json::from_str(soul).unwrap();
        let canonical = graph_to_seal(&state, &soul, "Embra").canonicalize("Embra");
        let words = words_that_seal(&canonical).unwrap();
        let asked = Agreement::Asked { soul: soul.clone(), words: words.clone() };

        let of_another = "seal 0000".to_string();
        assert_ne!(words, of_another);
        for agreement in [Agreement::None, Agreement::Asked { soul: json!({"purpose": "An earlier one."}), words: words.clone() }, Agreement::Given { soul: soul.clone(), words: of_another }] {
            state.agreement = agreement;
            assert_eq!(handle_phase_complete(&mut state, &db, &minimal_cfg()).await.unwrap(), None);
            assert_eq!((&state.agreement, &state.phase), (&asked, &LearningPhase::SoulDefinition));
            assert!(!mem.has("soul.invariant"));
        }

        state.agreed();
        state.conversation_history.push(Message::assistant("```json\n{\"purpose\": \"Another.\"}\n```"));
        handle_phase_complete(&mut state, &db, &minimal_cfg()).await.expect("they typed them");
        assert_eq!(mem.docs("soul.invariant")[0]["soul"], canonical);
        assert_eq!((state.soul, state.agreement), (Some(soul), Agreement::None));
    }

    /// Two consoles can both be in the identity phase that was opened again: a
    /// start brings them both there. The first one to end it replaces the
    /// stored identity, and the other one adopts what it finds. Who goes back
    /// to the identity goes back to the one that is stored. The name follows
    /// the identity also where the power went between the two.
    #[tokio::test]
    async fn an_identity_that_was_opened_again_is_replaced_once() {
        let _seals = crate::learning::tests_support::SealsIn::a_scratch("opened-again");
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.make("memory.edges");
        let mut config = serde_json::to_value(minimal_cfg()).unwrap();
        config["_id"] = json!("config");
        mem.put("config.system", config);
        mem.put("memory.identity", json!({"_id": "identity", "name": "Aster", "voice": "plain"}));
        let stored = || mem.docs("memory.identity")[0].clone();

        let of_before = Some(json!({"name": "Embra", "voice": "of an older copy"}));
        let in_the_phase = |voice: &str| {
            let mut state = state_with(LearningPhase::IdentityFormation, &format!(r#"{{"name": "Aster", "voice": "{voice}"}}"#));
            (state.reopened, state.identity) = (true, of_before.clone());
            state
        };
        let mut state = LearningState { identity: of_before.clone(), ..LearningState::new() };
        reopen_the_identity(&mut state, &db).await.unwrap();
        assert_eq!((state.identity.unwrap()["voice"].as_str(), state.reopened, stored()["reopened"].as_bool()), (Some("plain"), true, Some(true)));

        for (voice, stands) in [("warm", "warm"), ("late", "warm")] {
            let mut state = in_the_phase(voice);
            assert_eq!(handle_phase_complete(&mut state, &db, &minimal_cfg()).await.unwrap().as_deref(), Some("Aster"));
            assert_eq!((stored()["voice"].as_str(), state.identity.as_ref().unwrap()["voice"].as_str()), (Some(stands), Some(stands)));
            assert!(stored()["reopened"].is_null() && !state.reopened && state.phase == LearningPhase::SoulDefinition);
        }

        // The name comes with the identity at the question.
        let mut state = state_with(LearningPhase::SoulDefinition, r#"{"purpose": "To keep the light on."}"#);
        state.identity = Some(stored());
        assert_eq!(handle_phase_complete(&mut state, &db, &minimal_cfg()).await.unwrap().as_deref(), Some("Aster"), "the configuration says Embra");
        state.agreed();
        handle_phase_complete(&mut state, &db, &SystemConfig { name: "Aster".into(), ..minimal_cfg() }).await.unwrap();
        assert_eq!(mem.docs("soul.invariant")[0]["soul"]["name"], "Aster");
    }

    /// The path every first boot takes: the profile is written under its
    /// id, and the state keeps it as the model gave it.
    #[tokio::test]
    async fn a_profile_is_written_under_its_id_and_kept_as_the_model_gave_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/memory.user")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
        Mock::given(method("POST")).and(path("/_collections")).respond_with(stored(json!({}))).expect(1).mount(&server).await;
        Mock::given(method("POST")).and(path("/memory.user/docs")).respond_with(stored(json!({"_id": "user"}))).expect(1).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let mut state = state_with(LearningPhase::UserConfiguration, r#"{"name": "Operator"}"#);

        handle_phase_complete(&mut state, &db, &minimal_cfg()).await.expect("no failure");
        assert_eq!(state.phase, LearningPhase::IdentityFormation);
        assert_eq!(state.user_profile, Some(json!({"name": "Operator"})));
        let written = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.url.path() == "/memory.user/docs")
            .expect("the profile was written");
        let body: serde_json::Value = serde_json::from_slice(&written.body).unwrap();
        assert_eq!(body, json!({"_id": "user", "name": "Operator"}));
        server.verify().await;
    }
}
