//! KG projection of the sealed graphs + the every-boot reconcile.
//!
//! The sealed doc (`soul.invariant`) and the graph-shaped `memory.user`
//! doc are the sources of truth; this module derives the LIVE projection —
//! one `identity.graph` doc per node, one `memory.edges` doc per edge —
//! and heals drift insert-missing-only (existing docs are never patched,
//! so `access_count` accrual and operator edge deletions... the former
//! survives; the latter is deliberately restored, see the reconcile note).

use serde_json::{json, Value};
use tracing::{info, warn};

use crate::db::WardsonDbClient;

use super::format::{GraphEdge, GraphNode, IdentityGraph};
use super::{
    EDGE_ORIGIN_IDENTITY, EDGE_ORIGIN_USER, IDENTITY_COLLECTION, ORIGIN_USER,
};

/// Projection doc for one graph node. Field names align with semantic
/// nodes (`content`, `tags`, access fields) so the classifier/scorer arms
/// and `spawn_access_touches` work unmodified.
pub(crate) fn identity_node_doc(node: &GraphNode, origin: &str, now: &str) -> Value {
    json!({
        "_id": node.id,
        "content": node.text,
        "node_type": node.node_type,
        "tags": [],
        "origin": origin,
        "access_count": 0,
        "last_accessed": Value::Null,
        "created_at": now,
        "updated_at": now,
    })
}

/// The reconcile's edge count: every projected edge carries its origin
/// under `metadata`. Served by `idx_edge_metadata_origin`
/// (`migrations::hot_path_index_specs`) — before it, this was a full scan
/// of memory.edges on every boot. Guard:
/// `the_boot_reconcile_edge_filters_lead_with_the_indexed_key`.
pub(crate) fn identity_edge_count_filter(origin: &str) -> serde_json::Value {
    json!({"metadata.origin": origin})
}

/// Projection doc for one graph edge — exactly the memory.edges shape the
/// tool/auto writers produce, weight 1.0, provenance under
/// `metadata.origin`.
pub(crate) fn identity_edge_doc(edge: &GraphEdge, edge_origin: &str, now: &str) -> Value {
    json!({
        "source_id": edge.src,
        "source_collection": IDENTITY_COLLECTION,
        "target_id": edge.dst,
        "target_collection": IDENTITY_COLLECTION,
        "edge_type": edge.relation,
        "weight": 1.0,
        "metadata": { "origin": edge_origin },
        "created_at": now,
    })
}

/// Bulk-write a graph into the projection. Partial success (custom-id 409s
/// on re-runs) is expected and benign — the reconcile converges the rest.
/// Best-effort by contract: callers sit AFTER the irreversible seal, so
/// failures warn loudly and heal at next boot rather than aborting.
pub async fn project_to_kg(
    db: &WardsonDbClient,
    graph: &IdentityGraph,
    node_origin: &str,
    edge_origin: &str,
) {
    let now = chrono::Utc::now().to_rfc3339();
    if !db.collection_exists(IDENTITY_COLLECTION).await.unwrap_or(false) {
        let _ = db.create_collection(IDENTITY_COLLECTION).await.map_err(|e| {
            warn!(target: "identity_graph", "projection: create_collection failed: {e} — boot reconcile will retry");
        });
    }

    let node_docs: Vec<Value> = graph
        .nodes
        .iter()
        .map(|n| identity_node_doc(n, node_origin, &now))
        .collect();
    match db.bulk_write(IDENTITY_COLLECTION, &node_docs).await {
        Ok(inserted) if inserted as usize == node_docs.len() => {
            info!(target: "identity_graph", "projection: {} nodes written", inserted);
        }
        Ok(inserted) => warn!(
            target: "identity_graph",
            "projection: {} of {} nodes written (duplicates on re-run are benign; reconcile heals the rest)",
            inserted, node_docs.len()
        ),
        Err(e) => warn!(target: "identity_graph", "projection: node bulk_write failed: {e} — boot reconcile will heal"),
    }

    let edge_docs: Vec<Value> = graph
        .edges
        .iter()
        .map(|e| identity_edge_doc(e, edge_origin, &now))
        .collect();
    match db.bulk_write("memory.edges", &edge_docs).await {
        Ok(inserted) if inserted as usize == edge_docs.len() => {
            info!(target: "identity_graph", "projection: {} edges written", inserted);
        }
        Ok(inserted) => warn!(
            target: "identity_graph",
            "projection: {} of {} edges written (reconcile heals the rest)",
            inserted, edge_docs.len()
        ),
        Err(e) => warn!(target: "identity_graph", "projection: edge bulk_write failed: {e} — boot reconcile will heal"),
    }
}

/// The complete post-seal transition, shared by the conversational path
/// and the import path:
///
/// 1. project the sealed IDENTITY+SOUL graph;
/// 2. rewrite `memory.user` from flat to graph shape (idempotent — a
///    graph-shaped doc passes through unchanged);
/// 3. project the operator subgraph.
///
/// Best-effort throughout: the seal already happened (the irreversible
/// step). A start does what is left of it (`ensure_identity_projection`).
pub async fn complete_graph_transition(
    db: &WardsonDbClient,
    sealed_graph: &IdentityGraph,
    node_origin: &str,
) {
    project_to_kg(db, sealed_graph, node_origin, EDGE_ORIGIN_IDENTITY).await;

    match db.read("memory.user", "user").await {
        Ok(doc) => graph_the_profile(db, sealed_graph, &doc).await,
        Err(e) => warn!(target: "identity_graph", "user transition skipped: memory.user unreadable: {e}"),
    }
}

/// The steps 2 and 3 of [`complete_graph_transition`]. The second leaves a
/// flat profile where its write failed, and a start then does both again: an
/// edge has no id to conflict on, so what is missing is written and no more.
async fn graph_the_profile(db: &WardsonDbClient, sealed_graph: &IdentityGraph, user_doc: &Value) {
    let link = sealed_graph.nodes.iter().any(|n| n.id == "operator");
    let Some(user_graph) = super::transform::user_to_graph(user_doc, link) else {
        warn!(target: "identity_graph", "user transition skipped: memory.user is not an object");
        return;
    };

    // Rewrite the doc in graph shape (full replace, _id preserved). The
    // passthrough above makes this byte-stable on re-runs.
    let operator_name = user_graph.name.clone().unwrap_or_default();
    let mut new_doc = user_graph.canonicalize(&operator_name);
    if let Some(obj) = new_doc.as_object_mut() {
        obj.insert("_id".to_string(), json!("user"));
    }
    match db.update("memory.user", "user", &new_doc).await {
        Ok(_) => info!(target: "identity_graph", "memory.user rewritten in graph shape ({} nodes)", user_graph.nodes.len()),
        Err(e) => warn!(target: "identity_graph", "memory.user graph rewrite failed: {e} — the profile stays flat until the next start"),
    }

    reconcile_graph(db, &user_graph, ORIGIN_USER, EDGE_ORIGIN_USER, "user").await;
}

/// Note the name that an imported graph brings, ahead of its seal: the seal
/// is made in the database and the name is the configuration's, and the
/// machine can stop between the two. The seal writes DATA out, this with it.
pub async fn note_the_name(db: &WardsonDbClient, name: &str) {
    let noted = crate::config::update(db, |config| config.name_with_the_seal = Some(name.to_string())).await;
    if let Err(e) = noted {
        warn!(target: "identity_graph", error = %e, "the imported name was not noted ahead of the seal");
    }
}

/// Take the noted name into the configuration, where it is the one of the
/// soul that stands. Another console can have sealed another graph, and the
/// note is then of a seal that never was. A machine without the note has
/// taken its name, or was given another since (`set_name`), and keeps it.
async fn take_the_noted_name(db: &WardsonDbClient, sealed_graph: &IdentityGraph) {
    let Ok(config) = crate::config::load_config(db).await else {
        return; // it was said where the brain reads it for itself
    };
    let Some(noted) = config.name_with_the_seal else { return };
    let is_sealed = sealed_graph.name.as_deref() == Some(noted.as_str());
    let taken = crate::config::update(db, |config| {
        let name = if is_sealed { noted.clone() } else { config.name.clone() };
        config.is_called(name)
    });
    match taken.await {
        Ok(_) if is_sealed => info!(target: "identity_graph", name = %noted, "the imported graph's name is the configuration's, behind a seal that was cut short"),
        Ok(_) => {}
        Err(e) => warn!(target: "identity_graph", error = %e, "the imported graph's name could not be taken into the configuration"),
    }
}

/// Every-boot reconcile (called from the run_migrations tail, beside
/// `ensure_hot_path_indexes` — unversioned on purpose: it must re-run
/// forever). Insert-missing-only against BOTH sources of truth:
/// the sealed graph and `memory.user`. What a console does behind its seal
/// (`complete_graph_transition`, the imported name) is done here where it
/// did not get to it: the power went, or the database did.
///
/// Cost of a healthy boot: one soul read, one user read, the ids of the
/// projection's nodes and the ends of its edges. Existing docs are never
/// patched (access_count accrual survives); a tool-deleted identity edge is
/// deliberately RESTORED here — the sealed doc outranks runtime mutation.
pub async fn ensure_identity_projection(db: &WardsonDbClient) {
    let Ok(Some(soul)) = crate::learning::load_soul(db).await else {
        return; // no soul (first boot mid-learning) — nothing to reconcile
    };
    let Some(sealed_graph) = super::format::parse_sealed(&soul) else {
        return; // legacy flat soul — graph mode not active
    };

    reconcile_graph(db, &sealed_graph, super::ORIGIN_IMPORT, EDGE_ORIGIN_IDENTITY, "sealed").await;
    take_the_noted_name(db, &sealed_graph).await;

    match db.read("memory.user", "user").await {
        Ok(doc) if super::is_graph_soul(&doc) => {
            if let Some(user_graph) = super::format::parse_sealed(&doc) {
                reconcile_graph(db, &user_graph, ORIGIN_USER, EDGE_ORIGIN_USER, "user").await;
            }
        }
        Ok(flat) => graph_the_profile(db, &sealed_graph, &flat).await,
        Err(e) if crate::db::error::is_not_found(&e) => {}
        Err(e) => warn!(target: "identity_graph", "the operator's profile could not be read, and is left as it is this boot: {e}"),
    }
}

async fn reconcile_graph(
    db: &WardsonDbClient,
    graph: &IdentityGraph,
    node_origin: &str,
    edge_origin: &str,
    label: &str,
) {
    let now = chrono::Utc::now().to_rfc3339();

    // What is there, and not how much: the collection holds the operator's
    // nodes beside the sealed graph's, so a count that sufficed hid a node
    // that was missing, at every boot. What could not be read is not taken
    // for missing: the next boot looks again.
    let unread = |what: &str, e: anyhow::Error| warn!(target: "identity_graph", "reconcile[{label}]: the projection's {what} could not be read, and are left as they are this boot: {e}");
    let ids = json!({"fields": ["_id"], "sort": [{"_id": "asc"}], "limit": crate::db::MEMORY_FETCH_WINDOW});
    let nodes_held = match db.query(IDENTITY_COLLECTION, &ids).await {
        Ok(docs) => docs,
        // Nothing was ever projected: the seal's own projection failed.
        Err(e) if crate::db::error::is_not_found(&e) => Vec::new(),
        Err(e) => return unread("nodes", e),
    };
    let held: std::collections::HashSet<&str> = nodes_held.iter().filter_map(|doc| doc["_id"].as_str()).collect();
    let mut missing_nodes = 0usize;
    for node in graph.nodes.iter().filter(|node| !held.contains(node.id.as_str())) {
        // One that is there all the same (a full window) is a conflict.
        if db.write(IDENTITY_COLLECTION, &identity_node_doc(node, node_origin, &now)).await.is_ok() {
            missing_nodes += 1;
        }
    }

    let ends = json!({
        "filter": identity_edge_count_filter(edge_origin),
        "fields": ["source_id", "target_id", "edge_type"],
        "sort": [{"_id": "asc"}],
        "limit": crate::db::MEMORY_FETCH_WINDOW,
    });
    let edges_held = match db.query("memory.edges", &ends).await {
        Ok(docs) => docs,
        Err(e) if crate::db::error::is_not_found(&e) => Vec::new(),
        Err(e) => return unread("edges", e),
    };
    let held: std::collections::HashSet<[&str; 3]> =
        edges_held.iter().filter_map(|doc| Some([doc["source_id"].as_str()?, doc["target_id"].as_str()?, doc["edge_type"].as_str()?])).collect();
    let mut missing_edges = 0usize;
    // An edge has no id of its own to conflict on: with a full window one
    // that was not seen may be there.
    let whole = !crate::db::client::window_saturated(edges_held.len(), crate::db::MEMORY_FETCH_WINDOW);
    if !whole {
        warn!(target: "wardsondb::window", limit = crate::db::MEMORY_FETCH_WINDOW, "reconcile[{label}]: the look at the projection's edges is full, so none is written: a missing one stays missing");
    }
    for edge in graph.edges.iter().filter(|edge| whole && !held.contains(&[edge.src.as_str(), edge.dst.as_str(), edge.relation.as_str()])) {
        if db.write("memory.edges", &identity_edge_doc(edge, edge_origin, &now)).await.is_ok() {
            missing_edges += 1;
        }
    }

    if missing_nodes > 0 || missing_edges > 0 {
        info!(
            target: "identity_graph",
            "reconcile[{label}]: healed {missing_nodes} nodes, {missing_edges} edges"
        );
    }
}

#[cfg(test)]
mod reconcile_tests {
    use super::*;
    use crate::db::mem::MemDb;

    fn sealed() -> Value {
        json!({
            "format": "graph.v1", "name": "Aster",
            "nodes": [
                {"id": "aster", "type": "self", "text": "Aster."},
                {"id": "candor", "type": "value", "text": "Candor."},
                {"id": "light", "type": "purpose", "text": "To keep the light on."},
            ],
            "edges": [
                {"src": "aster", "dst": "candor", "relation": "holds_value"},
                {"src": "aster", "dst": "light", "relation": "serves"},
            ],
        })
    }

    /// The collection has the operator's nodes beside the sealed graph's. A
    /// count over both sufficed, and with the first node there a later one
    /// that was missing stayed missing at every boot. A read that failed
    /// makes nothing missing.
    #[tokio::test]
    async fn a_missing_node_comes_back_however_many_others_there_are() {
        let (_server, mem, db) = MemDb::start().await;
        mem.put("soul.invariant", json!({"_id": "soul", "soul": sealed()}));
        ensure_identity_projection(&db).await;
        let ids = || {
            let mut ids: Vec<String> = mem.docs(IDENTITY_COLLECTION).iter().map(|doc| doc["_id"].as_str().unwrap().to_string()).collect();
            ids.sort();
            ids
        };
        assert!(mem.docs(IDENTITY_COLLECTION).is_empty(), "the stand-in makes no collection for a document");
        mem.make(IDENTITY_COLLECTION);
        mem.make("memory.edges");
        ensure_identity_projection(&db).await;
        assert_eq!((ids().len(), mem.docs("memory.edges").len()), (3, 2));

        for n in 0..5 {
            mem.put(IDENTITY_COLLECTION, json!({"_id": format!("user_{n}")}));
        }
        db.delete(IDENTITY_COLLECTION, "light").await.unwrap();
        let edge = mem.docs("memory.edges").into_iter().find(|edge| edge["target_id"] == "light").unwrap();
        db.delete("memory.edges", edge["_id"].as_str().unwrap()).await.unwrap();
        for failing in [IDENTITY_COLLECTION, "memory.edges"] {
            mem.fail_calls(failing, 0, 1);
        }
        ensure_identity_projection(&db).await;
        assert_eq!(ids().len(), 7, "nothing was read, so nothing is missing");
        ensure_identity_projection(&db).await;
        assert!(ids().contains(&"light".to_string()));
        assert_eq!(mem.docs("memory.edges").len(), 1, "the edges' read failed this time");
        ensure_identity_projection(&db).await;
        assert_eq!((ids().len(), mem.docs("memory.edges").len()), (8, 2));
        ensure_identity_projection(&db).await;
        assert_eq!((ids().len(), mem.docs("memory.edges").len()), (8, 2), "each once");
    }
}

#[cfg(test)]
mod cut_seal_tests {
    use super::*;
    use crate::db::mem::MemDb;

    fn sealed(name: &str) -> Value {
        json!({
            "format": "graph.v1", "name": name,
            "nodes": [{"id": "aster", "type": "self", "text": "Aster."}],
            "edges": [{"src": "aster", "dst": "aster", "relation": "reflects"}],
        })
    }

    /// The machine stopped right behind the seal of an imported graph. The
    /// next start gives the instance the graph's name and turns the
    /// operator's profile into a graph; the start after it changes nothing,
    /// a name the instance was given since among it.
    #[tokio::test]
    async fn a_start_does_what_a_console_did_not_get_to_behind_its_seal() {
        let (_server, mem, db) = MemDb::start().await;
        for collection in [IDENTITY_COLLECTION, "memory.edges"] {
            mem.make(collection);
        }
        let mut config = serde_json::to_value(crate::config::tests_support::minimal_cfg()).unwrap();
        config["_id"] = json!("config");
        config["name"] = json!("Typed In The Wizard");
        mem.put("config.system", config);
        mem.put("memory.user", json!({"_id": "user", "name": "Operator", "role": "developer"}));
        note_the_name(&db, "Aster").await;
        let name = || {
            let config = mem.docs("config.system").remove(0);
            (config["name"].as_str().unwrap().to_string(), config.get("name_with_the_seal").cloned())
        };
        assert_eq!(name(), ("Typed In The Wizard".to_string(), Some(json!("Aster"))), "noted, and not taken before there is a seal");
        ensure_identity_projection(&db).await;
        assert_eq!(name().1, Some(json!("Aster")), "no soul stands yet");

        mem.put("soul.invariant", json!({"_id": "soul", "soul": sealed("Aster")}));
        ensure_identity_projection(&db).await;
        assert_eq!(name(), ("Aster".to_string(), None));
        let profile = mem.docs("memory.user").remove(0);
        assert_eq!((profile["format"].as_str(), profile["name"].as_str()), (Some("graph.v1"), Some("Operator")));
        let nodes = mem.docs(IDENTITY_COLLECTION).len();
        assert!(nodes > 1, "the profile's nodes stand beside the sealed graph's");

        crate::config::update(&db, |config| config.is_called("Renamed Since".to_string())).await.unwrap();
        ensure_identity_projection(&db).await;
        assert_eq!(name(), ("Renamed Since".to_string(), None));
        assert_eq!((mem.docs(IDENTITY_COLLECTION).len(), mem.docs("memory.user").remove(0)["nodes"].clone()), (nodes, profile["nodes"].clone()));

        // A profile whose rewrite is refused stays flat, and each start
        // takes it up again: its edges are there once.
        let edges = mem.docs("memory.edges").len();
        mem.put("memory.user", json!({"_id": "user", "name": "Operator", "role": "developer", "background": "a lighthouse"}));
        mem.fail_writes("memory.user", true);
        ensure_identity_projection(&db).await;
        assert_eq!(mem.docs("memory.edges").len(), edges + 1, "what is new in it");
        ensure_identity_projection(&db).await;
        assert_eq!(mem.docs("memory.edges").len(), edges + 1);
        mem.fail_writes("memory.user", false);

        // A note of a graph that another console's seal came before.
        note_the_name(&db, "Another").await;
        ensure_identity_projection(&db).await;
        assert_eq!(name(), ("Renamed Since".to_string(), None));
    }
}

#[cfg(test)]
mod projection_shape_tests {
    use super::*;
    use crate::identity_graph::format::{GraphEdge, GraphNode};

    #[test]
    fn node_doc_aligns_with_semantic_field_names() {
        let node = GraphNode {
            id: "truth_over_comfort".into(),
            node_type: "value".into(),
            text: "Truth over comfort.".into(),
        };
        let doc = identity_node_doc(&node, "import", "2026-07-24T00:00:00Z");
        assert_eq!(doc["_id"], "truth_over_comfort");
        assert_eq!(doc["content"], "Truth over comfort.");
        assert_eq!(doc["node_type"], "value");
        assert_eq!(doc["origin"], "import");
        // Access-touch compatibility fields present from birth.
        assert_eq!(doc["access_count"], 0);
        assert!(doc["last_accessed"].is_null());
        assert!(doc["tags"].as_array().unwrap().is_empty());
        assert_eq!(doc["created_at"], "2026-07-24T00:00:00Z");
        assert_eq!(doc["updated_at"], "2026-07-24T00:00:00Z");
    }

    #[test]
    fn edge_doc_matches_memory_edges_shape() {
        let edge = GraphEdge {
            src: "embra".into(),
            dst: "voice".into(),
            relation: "has_trait".into(),
        };
        let doc = identity_edge_doc(&edge, "identity_import", "2026-07-24T00:00:00Z");
        assert_eq!(doc["source_id"], "embra");
        assert_eq!(doc["source_collection"], "identity.graph");
        assert_eq!(doc["target_id"], "voice");
        assert_eq!(doc["target_collection"], "identity.graph");
        assert_eq!(doc["edge_type"], "has_trait");
        assert_eq!(doc["weight"], 1.0);
        assert_eq!(doc["metadata"]["origin"], "identity_import");
        assert_eq!(doc["created_at"], "2026-07-24T00:00:00Z");
    }

    #[test]
    fn user_rewrite_doc_shape_is_graph_marked_with_id() {
        let user_graph = crate::identity_graph::transform::user_to_graph(
            &serde_json::json!({"name": "William", "role": "operator"}),
            false,
        )
        .unwrap();
        let mut doc = user_graph.canonicalize("William");
        doc.as_object_mut()
            .unwrap()
            .insert("_id".into(), serde_json::json!("user"));
        assert!(crate::identity_graph::is_graph_soul(&doc));
        assert_eq!(doc["_id"], "user");
        assert_eq!(doc["name"], "William");
    }
}
