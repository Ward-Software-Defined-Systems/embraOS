use anyhow::Result;

use crate::brain::prompts;
use crate::config::SystemConfig;
use crate::db::WardsonDbClient;

use super::{LearningPhase, LearningState};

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

/// The model called a phase complete, and none of its replies in that phase
/// holds the phase's document. Nothing was stored and the phase is where it
/// was. A phase used to end all the same, on the last JSON of the whole
/// conversation: a soul phase that ended in prose sealed the identity
/// document as the soul, and one with no JSON before it sealed nothing and
/// said that it had.
#[derive(Debug, thiserror::Error)]
#[error("none of its replies in this phase holds {0}")]
pub struct NoDocument(&'static str);

/// What the model reads in front of the operator's next message after a
/// [`NoDocument`]: the operator need not know the document's shape.
pub const DOCUMENT_MISSING_NOTE: &str = "[This phase is still open. You called it complete, and none of your replies in it holds its document. \
Write the whole document in one ```json code block, in the shape your instructions give, and ask for confirmation. Only then call the phase complete.]";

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
    use crate::identity_graph::transform;
    let own = state.conversation_history.get(state.phase_began..).unwrap_or_default();
    let mut renamed_to: Option<String> = None;

    match state.phase {
        LearningPhase::UserConfiguration => {
            let profile = last_document(own, |doc| doc.as_object().is_some_and(|doc| !doc.is_empty())).ok_or(NoDocument("the operator's profile"))?;
            // Stored first, and into the state only then: a write that
            // fails leaves the phase and its state as they were.
            let kept = persist_or_adopt(db, "memory.user", &profile, "user", "User profile").await?;
            state.user_profile = Some(kept);
            state.phase = LearningPhase::IdentityFormation;
        }
        LearningPhase::IdentityFormation => {
            let identity = last_document(own, transform::holds_an_identity).ok_or(NoDocument("the identity document"))?;
            let kept = persist_or_adopt(db, "memory.identity", &identity, "identity", "Identity").await?;
            renamed_to = sync_name_from_identity(db, config, &kept).await;
            state.identity = Some(kept);
            state.phase = LearningPhase::SoulDefinition;
        }
        LearningPhase::SoulDefinition => {
            let soul = last_document(own, transform::holds_a_soul).ok_or(NoDocument("the soul document"))?;
            // Graph-era seal (kg-native-identity): the sealed inner
            // value is the deterministic star graph transformed from
            // the flat identity+soul documents. seal_soul hashes whatever
            // inner value it receives (to_string_pretty → SHA-256 → STATE
            // hash file).
            let identity = state
                .identity
                .clone()
                .unwrap_or_else(|| serde_json::json!({}));
            let graph = transform::flat_to_graph(&identity, &soul, &config.name);
            // Canonical display name = the validated config name (the
            // Phase-2 sync already arbitrated it); the sealed doc and
            // SystemConfig agree at seal time.
            let canonical = graph.canonicalize(&config.name);
            super::seal_soul(db, &canonical, &mut state.made_at).await?;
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

/// The document of the newest of the model's `messages` that has one which
/// is `wanted`. The operator's own are never read.
///
/// A newer reply with a document that does not read ends the look with
/// none: cut in its middle and gone on with in the reply after it, or no
/// JSON. What the operator agreed to is that one, and the one before it
/// would have been sealed in its place.
fn last_document(messages: &[crate::brain::Message], wanted: impl Fn(&serde_json::Value) -> bool) -> Option<serde_json::Value> {
    for message in messages.iter().rev().filter(|message| message.role == "assistant") {
        match extract_json_from_text(&message.content) {
            Some(document) if wanted(&document) => return Some(document),
            _ if holds_an_unread_document(&message.content) => return None,
            _ => {}
        }
    }
    None
}

/// Whether `text` holds the beginning of a JSON document that does not
/// read: a fence of JSON that holds none or is not closed, or an object that
/// opens with a key and is left open or is no JSON. A brace in a sentence
/// opens none.
fn holds_an_unread_document(text: &str) -> bool {
    let reads = |json: &str| serde_json::from_str::<serde_json::Value>(json.trim()).is_ok();
    let mut fences = text.split("```json").skip(1);
    if fences.any(|behind| behind.split_once("```").is_none_or(|(json, _)| !reads(json))) {
        return true;
    }
    let opens_with_a_key = |at: usize| text[at + 1..].trim_start().starts_with('"');
    let spans = object_spans(text);
    if spans.iter().any(|&(start, end)| opens_with_a_key(start) && !reads(&text[start..end])) {
        return true;
    }
    // Left open: what stands behind the last whole object.
    let behind = spans.last().map_or(0, |&(_, end)| end);
    text[behind..].match_indices('{').any(|(at, _)| opens_with_a_key(behind + at))
}

/// The JSON document in a model turn: the last fenced ```json block that
/// parses, else the last balanced top-level object that parses. A brace
/// inside a string does not count and a string's escapes are honoured
/// (`object_spans`), and an object is taken whole: `{"a":{"b":1}}` is the
/// outer object, never `{"b":1}`. This decides what `seal_soul` seals, so
/// `extraction_tests` pins it.
fn extract_json_from_text(text: &str) -> Option<serde_json::Value> {
    let mut fenced = None;
    let mut search = text;
    while let Some(start) = search.find("```json") {
        let after_marker = &search[start + 7..];
        if let Some(end) = after_marker.find("```") {
            let json_str = after_marker[..end].trim();
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) {
                fenced = Some(val);
            }
        }
        search = after_marker;
    }
    if fenced.is_some() {
        return fenced;
    }
    object_spans(text)
        .into_iter()
        .rev()
        .find_map(|(start, end)| serde_json::from_str(&text[start..end]).ok())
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
    //! What becomes the sealed soul (#53 b5): the fenced block first, a
    //! bare object whole and string-aware, the last assistant turn that
    //! carries one, never a user turn.
    use super::{extract_json_from_text, last_document};
    use crate::brain::Message;
    use serde_json::json;

    #[test]
    fn a_fenced_block_is_preferred_over_a_stray_brace() {
        let text = "Here is the soul { not json. Then:\n```json\n{\"name\":\"Embra\",\"values\":[1,2]}\n```\nDone.";
        assert_eq!(extract_json_from_text(text), Some(json!({"name":"Embra","values":[1,2]})));
    }

    #[test]
    fn a_bare_object_parses_without_a_fence() {
        assert_eq!(extract_json_from_text("the document {\"k\":\"v\"} ends here"), Some(json!({"k":"v"})));
    }

    #[test]
    fn a_brace_inside_a_string_does_not_end_the_object() {
        let text = r#"{"purpose":"end a sentence} like this","x":1}"#;
        assert_eq!(
            extract_json_from_text(text),
            Some(json!({"purpose":"end a sentence} like this","x":1}))
        );
        let text = r#"{"q":"she said \"}\"","x":1}"#;
        assert_eq!(extract_json_from_text(text), Some(json!({"q":"she said \"}\"","x":1})));
    }

    #[test]
    fn a_nested_object_is_taken_whole() {
        assert_eq!(extract_json_from_text(r#"{"a":{"b":1}}"#), Some(json!({"a":{"b":1}})));
        assert_eq!(
            extract_json_from_text(r#"prose {"a":{"b":{"c":[1,{"d":2}]}}} prose"#),
            Some(json!({"a":{"b":{"c":[1,{"d":2}]}}}))
        );
    }

    #[test]
    fn the_last_assistant_turn_with_json_wins_and_a_user_turn_is_never_read() {
        let history = [
            Message::assistant("no json here"),
            Message::user("```json\n{\"from\":\"user\"}\n```"),
            Message::assistant("```json\n{\"pick\":\"me\"}\n```"),
            Message::assistant("no json"),
        ];
        assert_eq!(last_document(&history, |_| true), Some(json!({"pick":"me"})));
        let only_user = [Message::user("```json\n{\"from\":\"user\"}\n```")];
        assert_eq!(last_document(&only_user, |_| true), None);
        // One that is not wanted is passed over for an earlier one that is.
        let corrected = [Message::assistant("```json\n{\"pick\":\"me\"}\n```"), Message::assistant("{\"an\":\"aside\"}")];
        assert_eq!(last_document(&corrected, |doc| doc.get("pick").is_some()), Some(json!({"pick":"me"})));
    }

    #[test]
    fn the_last_fenced_block_that_parses_wins_and_open_text_yields_nothing() {
        let text = "```json\n{\"draft\":1}\n```\ncorrected:\n```json\n{\"final\":2}\n```";
        assert_eq!(extract_json_from_text(text), Some(json!({"final":2})));
        let text = "```json\n{\"first\":1}\n```\nthen a broken one:\n```json\n{broken\n```";
        assert_eq!(extract_json_from_text(text), Some(json!({"first":1})));
        assert_eq!(extract_json_from_text("open { and never closed \"}\""), None);
        assert_eq!(extract_json_from_text("```json\n{broken\n```"), None);
        assert_eq!(extract_json_from_text("no object at all"), None);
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
            assert_eq!(last_document(&messages, holds_a_soul), None, "{how}");
            messages.push(whole(&newer));
            assert_eq!(last_document(&messages, holds_a_soul), Some(serde_json::from_str(&newer).unwrap()), "{how}");
        }
        // A brace or an object of another kind in a later reply takes nothing away.
        let messages = [whole(SOUL), Message::assistant("As in {this way}, or {\"a\": 1}. Settled.")];
        assert!(last_document(&messages, holds_a_soul).is_some());

        let doc = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert!(holds_a_soul(&doc(SOUL)) && !holds_a_soul(&doc(IDENTITY)) && !holds_a_soul(&doc(r#"{"purpose": " ", "values": []}"#)));
        assert!(holds_an_identity(&doc(IDENTITY)) && !holds_an_identity(&doc(PROFILE)) && !holds_an_identity(&doc(SOUL)));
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
