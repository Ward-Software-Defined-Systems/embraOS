//! Embed-at-write-time (KG-02 spec §6.1).
//!
//! The contract that matters: **an embedding failure never fails the write.**
//! The document is saved first, then embedded, then patched. A model that is
//! absent, disabled, or erroring leaves `embedding` unset and the node fully
//! usable through lexical retrieval; `/embeddings backfill` collects it later.
//! Nothing in the knowledge write path may propagate an embedding error.

use serde_json::json;

use crate::config::SystemConfig;
use crate::db::WardsonDbClient;

use super::{cache, encode_vector};

/// The text an embedding represents, per collection.
///
/// Semantic nodes embed `content`. Procedural nodes embed title, description,
/// preconditions and step actions together (spec §4.2) — a procedure's title
/// alone is too thin to retrieve on, and its steps carry the vocabulary an
/// operator would actually search for.
pub fn embed_text(doc: &serde_json::Value, collection: &str) -> String {
    if collection != "memory.procedural" {
        return doc
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    for key in ["title", "description"] {
        if let Some(s) = doc.get(key).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
            parts.push(s.to_string());
        }
    }
    if let Some(pre) = doc.get("preconditions").and_then(|v| v.as_array()) {
        for p in pre.iter().filter_map(|v| v.as_str()) {
            if !p.trim().is_empty() {
                parts.push(p.to_string());
            }
        }
    }
    if let Some(steps) = doc.get("steps").and_then(|v| v.as_array()) {
        for s in steps {
            if let Some(a) = s.get("action").and_then(|v| v.as_str()).filter(|a| !a.trim().is_empty()) {
                parts.push(a.to_string());
            }
        }
    }
    parts.join("\n")
}

/// Whether the vector of a node of `collection` is of this field
/// ([`embed_text`]).
pub fn is_embedded(collection: &str, field: &str) -> bool {
    match collection {
        "memory.procedural" => matches!(field, "title" | "description" | "preconditions" | "steps"),
        _ => field == "content",
    }
}

/// Takes the node's vector off in the very write that changes its text, for
/// a patch that names a field the vector is of; whether it did. Nothing that
/// ends behind that write (the operator's stop, an answer that was lost, a
/// power cut) leaves the vector of a text that is gone. [`text_changed`]
/// follows it.
pub fn vector_off(patch: &mut serde_json::Map<String, serde_json::Value>, collection: &str) -> bool {
    let changes = patch.keys().any(|field| is_embedded(collection, field));
    if changes {
        for field in ["embedding", "embedding_model", "embedding_updated_at"] {
            patch.insert(field.to_string(), serde_json::Value::Null);
        }
    }
    changes
}

/// What follows a write that changed a node's text and took its vector off
/// ([`vector_off`]): the old vector leaves the index as well, and the node is
/// embedded from what is on disk. Without a configuration it is the
/// backfill's.
pub async fn text_changed(db: &WardsonDbClient, cfg: Option<&SystemConfig>, collection: &str, id: &str) {
    cache::take_off(collection, id).await;
    if let Some(cfg) = cfg
        && let Ok(doc) = db.read(collection, id).await
    {
        embed_node(db, cfg, collection, id, &doc, false).await;
    }
}

/// Embed one node and patch the three additive fields onto it. Returns
/// whether the node's vector is stored now.
///
/// Best-effort by construction: every failure path logs and returns. Callers
/// invoke this AFTER the document is durably written, and say whether the
/// document is NEW (promotion, seed insert) or an existing one being
/// re-embedded — see `cache::upsert`. An existing one that gets no vector
/// loses the one it had ([`take_off`]), and one whose text was changed again
/// meanwhile is left to that change ([`Put::Overtaken`]).
pub async fn embed_node(
    db: &WardsonDbClient,
    cfg: &SystemConfig,
    collection: &str,
    id: &str,
    doc: &serde_json::Value,
    new_document: bool,
) -> bool {
    let put = embed_and_store(db, cfg, collection, id, doc, new_document).await;
    if put == Put::Failed && !new_document {
        take_off(db, collection, id).await;
    }
    put == Put::Stored
}

/// What became of a vector on its way to its node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Put {
    Stored,
    /// The node says something else by now, or is gone. The vector is of a
    /// text that is not there, and whoever changed it embeds the new one.
    Overtaken,
    Failed,
}

/// Stores a vector of `text` on its node, and in the index. Making one takes
/// a while, and a node can be edited in it: the text is read once more, or the
/// vector of the old one went over that of the new, and the node was ranked
/// by words it does not hold any more. A document that was just made has
/// nobody who could have changed it.
pub(super) async fn put_vector(db: &WardsonDbClient, collection: &str, id: &str, text: &str, vector: Vec<f32>, model: &str, new_document: bool) -> Put {
    let failed = async |e: &str| {
        tracing::warn!(target: "kg::embedding", "storing embedding for {collection}:{id} failed: {e}");
        cache::record_failure(cache::FailureKind::Write, &format!("{collection}:{id}"), e).await;
        Put::Failed
    };
    if !new_document {
        match db.read(collection, id).await {
            Ok(doc) if embed_text(&doc, collection) == text => {}
            Ok(_) => return Put::Overtaken,
            Err(e) if crate::db::error::is_not_found(&e) => return Put::Overtaken,
            Err(e) => return failed(&e.to_string()).await,
        }
    }
    let patch = json!({
        "embedding": encode_vector(&vector),
        "embedding_model": model,
        "embedding_updated_at": chrono::Utc::now().to_rfc3339(),
    });
    if let Err(e) = db.patch_document(collection, id, &patch).await {
        return failed(&e.to_string()).await;
    }
    cache::upsert(collection, id, vector, model, new_document).await;
    Put::Stored
}

/// Take a node's vector off: its text has changed and no vector of the new
/// one is there. Kept, the old one ranked the node by its old words, since a
/// vector stands in for the match of words, and the backfill took the node
/// for done. Without one it is found by its words, and the next backfill
/// embeds it.
async fn take_off(db: &WardsonDbClient, collection: &str, id: &str) {
    // A node that never had one (no model, embeddings off) is not written to.
    let had_one = !matches!(db.read(collection, id).await, Ok(doc) if !doc["embedding"].is_string());
    let none = json!({"embedding": null, "embedding_model": null, "embedding_updated_at": null});
    if had_one && let Err(e) = db.patch_document(collection, id, &none).await {
        tracing::warn!(target: "kg::embedding", "the vector of {collection}:{id} is of its old text and could not be taken off: /embeddings backfill --force embeds it again: {e}");
    }
    // Out of the index last: a load that began before the write has read the
    // old one, and is told.
    cache::take_off(collection, id).await;
}

/// The work of [`embed_node`].
async fn embed_and_store(
    db: &WardsonDbClient,
    cfg: &SystemConfig,
    collection: &str,
    id: &str,
    doc: &serde_json::Value,
    new_document: bool,
) -> Put {
    let Some(provider) = super::provider(cfg).await else { return Put::Failed };
    let text = embed_text(doc, collection);
    if text.trim().is_empty() {
        return Put::Failed;
    }
    let vector = match provider.embed_query_or_document(&text).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                target: "kg::embedding",
                "embedding {collection}:{id} failed (node saved, backfill will retry): {e}"
            );
            cache::record_failure(cache::FailureKind::Write, &format!("{collection}:{id}"), &e.to_string())
                .await;
            return Put::Failed;
        }
    };
    put_vector(db, collection, id, &text, vector, provider.model_id(), new_document).await
}

/// Drop a node's vector from the index. Called where nodes are deleted.
pub async fn forget_node(collection: &str, id: &str) {
    cache::remove(collection, id).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node whose text changed while no vector of it could be made (here:
    /// no model) has none, on disk and in the index, and the backfill counts
    /// it as one to embed. A node that had none is not written to.
    #[tokio::test]
    async fn an_edited_node_without_a_new_vector_loses_the_old_one() {
        let _index = cache::tests::INDEX_TEST_LOCK.lock().await;
        let (server, mem, db) = crate::db::mem::MemDb::start().await;
        let config = crate::config::tests_support::minimal_cfg();
        assert!(super::super::provider(&config).await.is_none(), "no model on a test host");
        mem.put("memory.semantic", json!({"_id": "a", "content": "the new text", "embedding": "AAAA", "embedding_model": "m", "embedding_updated_at": "2026-12-01T00:00:00Z"}));
        mem.put("memory.semantic", json!({"_id": "b", "content": "never embedded"}));
        for id in ["a", "b"] {
            assert!(!embed_node(&db, &config, "memory.semantic", id, &json!({"content": "x"}), false).await);
        }
        let held = mem.docs("memory.semantic");
        assert!(held[0]["embedding"].is_null() && held[0]["embedding_model"].is_null() && held[0]["content"] == "the new text", "{held:?}");
        assert!(held[1].get("embedding").is_none(), "{held:?}");
        let patches = server.received_requests().await.unwrap().iter().filter(|r| r.method.as_str() == "PATCH").count();
        assert_eq!(patches, 1);
        // A new document has no old vector: nothing is asked for it.
        let before = server.received_requests().await.unwrap().len();
        assert!(!embed_node(&db, &config, "memory.semantic", "c", &json!({"content": "x"}), true).await);
        assert_eq!(server.received_requests().await.unwrap().len(), before);
    }

    /// The fields that take a vector off are the ones it is of.
    #[test]
    fn a_patch_takes_the_vector_off_where_it_names_a_field_the_vector_is_of() {
        let full = json!({"content": "the fact", "title": "the task", "description": "how", "preconditions": ["before"], "steps": [{"action": "do it"}], "tags": ["t"], "confidence": 1});
        for collection in ["memory.semantic", "memory.procedural"] {
            for field in full.as_object().unwrap().keys() {
                let mut without = full.clone();
                without.as_object_mut().unwrap().remove(field);
                let of_it = embed_text(&without, collection) != embed_text(&full, collection);
                let mut patch = serde_json::Map::from_iter([(field.clone(), json!("new"))]);
                assert_eq!((is_embedded(collection, field), vector_off(&mut patch, collection)), (of_it, of_it), "{collection} {field}");
                assert_eq!(patch.len(), if of_it { 4 } else { 1 }, "{patch:?}");
                assert!(!of_it || patch["embedding"].is_null());
            }
        }
    }

    #[test]
    fn semantic_embeds_content_only() {
        let doc = json!({"content": "the fact", "title": "ignored"});
        assert_eq!(embed_text(&doc, "memory.semantic"), "the fact");
    }

    #[test]
    fn procedural_embeds_title_description_preconditions_and_step_actions() {
        let doc = json!({
            "title": "Rotate the cert",
            "description": "when trustd complains",
            "preconditions": ["trustd is running", ""],
            "steps": [
                {"order": 1, "action": "stop embra-web", "notes": "not embedded"},
                {"order": 2, "action": "regenerate"},
                {"order": 3}
            ],
        });
        let t = embed_text(&doc, "memory.procedural");
        assert_eq!(
            t,
            "Rotate the cert\nwhen trustd complains\ntrustd is running\nstop embra-web\nregenerate"
        );
        // Step notes are deliberately excluded — they are commentary, and
        // including them dilutes the procedure's own vocabulary.
        assert!(!t.contains("not embedded"));
        // Empty preconditions and action-less steps contribute nothing.
        assert!(!t.contains("\n\n"));
    }

    #[test]
    fn missing_fields_degrade_to_empty_not_panic() {
        assert_eq!(embed_text(&json!({}), "memory.semantic"), "");
        assert_eq!(embed_text(&json!({}), "memory.procedural"), "");
        assert_eq!(embed_text(&json!({"steps": "not an array"}), "memory.procedural"), "");
    }
}
