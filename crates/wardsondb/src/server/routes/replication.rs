//! Replication, on the API port: a collection is enabled for it, its
//! journal is read, another replica's changes are applied to it, it is
//! frozen and sealed, and the database's peers are kept.
//!
//! Every route here answers `404 REPLICATION_OFF` on a server that was
//! started without `--replication`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;

use crate::error::AppError;
use crate::replication::Admit;
use crate::replication::apply::Read;
use crate::replication::change::{JournalId, Origin};
use crate::replication::journal::{Offered, PAGE_CHANGES};
use crate::replication::listener::{Asked, WAIT_MAX_SECS, page_or_wait};
use crate::replication::peers::PeerConfig;
use crate::replication::seal::SealedHead;
use crate::server::AppState;
use crate::server::middleware::error_handler::JsonBody;
use crate::server::response::ApiResponse;

/// What this database replicates, what it shows, where it listens, and
/// its peers.
pub async fn overview(State(state): State<Arc<AppState>>) -> Result<Json<ApiResponse>, AppError> {
    let replication = &state.storage.replication;
    if !replication.is_on() {
        return Err(AppError::ReplicationOff);
    }
    let peers: Vec<String> = replication
        .peers()
        .iter()
        .map(|peer| peer.name.clone())
        .collect();
    let data = serde_json::json!({
        "collections": state.storage.replicated_collections(),
        "certificate": {
            "port": *replication.shown_by_port.read(),
            "pullers": *replication.shown_by_pullers.read(),
        },
        "listening": replication.listening.read().map(|address| address.to_string()),
        "peers": peers,
    });
    Ok(Json(ApiResponse::success(data)))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EnableRequest {
    /// Which streams the collection takes changes of beside its own:
    /// `"all"` (the default), or `{"listed": [<stream>, ...]}`.
    pub admit: Option<Admit>,
    /// Every change of the collection is a new document of its own
    /// stream. Fixed when the collection is enabled.
    pub append_only: Option<bool>,
    /// The largest document of the collection, in bytes as it is stored.
    /// Fixed when the collection is enabled.
    pub document_max: Option<u64>,
}

/// Replicate the collection from here on, or change which streams it
/// admits. The answer is its status, with this replica's stream.
pub async fn enable(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    // The body is optional: without one the collection admits every stream.
    let request: EnableRequest = if body.iter().all(u8::is_ascii_whitespace) {
        EnableRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| AppError::InvalidReplication(format!("the request does not read: {e}")))?
    };
    let admit = request.admit.unwrap_or(Admit::All);
    let status = super::query::with_query_timeout(0, move || {
        state.storage.enable_replication(
            &collection,
            admit,
            request.append_only,
            request.document_max,
        )
    })
    .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let timeout_secs = state.config.query_timeout;
    let status = super::query::with_query_timeout(timeout_secs, move || {
        state.storage.replication_status(&collection)
    })
    .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

#[derive(Deserialize)]
pub struct ChangesQuery {
    /// The journal place the reader has read to: the page begins after it.
    #[serde(default)]
    pub after: u64,
    pub limit: Option<usize>,
    /// How many seconds an answer without a change is held back for the
    /// journal to move or the collection's state to change.
    #[serde(default)]
    pub wait: u64,
    /// The id of the journal the reader read to `after`: a reader of
    /// another journal is not held back.
    pub journal_id: Option<JournalId>,
}

/// One page of the collection's journal, in its order, as far as it is on
/// the disk.
pub async fn changes(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
    Query(query): Query<ChangesQuery>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let asked = Asked {
        after: query.after,
        limit: query.limit.unwrap_or(PAGE_CHANGES),
        wait: Duration::from_secs(query.wait.min(WAIT_MAX_SECS)),
        journal_id: query.journal_id,
    };
    let page = page_or_wait(&state, &collection, asked).await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&page)?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyRequest {
    /// Where the changes were read from: the name this replica keeps how
    /// far it read that journal under. Without it nothing is kept.
    pub source: Option<String>,
    /// The place the changes were read after, with `source`: the apply is
    /// refused (`409 CHECKPOINT_MOVED`) when the journal of that source is
    /// read to another place here.
    pub after: Option<u64>,
    /// The id of the journal they were read from, and its last place on
    /// the source's disk, as the page said them. With `after`.
    pub journal_id: Option<JournalId>,
    pub head: Option<u64>,
    pub changes: Vec<Offered>,
}

/// Apply another replica's changes, in their order.
pub async fn apply(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
    JsonBody(body): JsonBody<ApplyRequest>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let applied = super::query::with_query_timeout(0, move || match (&body.source, body.after) {
        (Some(source), Some(after)) => state.storage.apply_read(
            &collection,
            Read {
                source,
                after,
                journal_id: body.journal_id.unwrap_or(JournalId::NONE),
                head: body.head.unwrap_or(after),
                own: None,
            },
            body.changes,
        ),
        (None, Some(_)) => Err(AppError::InvalidReplication(
            "the place a page was read after is kept under a source's name".to_string(),
        )),
        (source, None) => state
            .storage
            .apply_changes(&collection, source.as_deref(), body.changes),
    })
    .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&applied)?)))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FreezeRequest {
    /// What the freeze is known by: the collection's status and its
    /// journal's pages carry it.
    #[serde(default)]
    pub label: String,
}

/// Freeze the collection: no write of this database's own from here on.
pub async fn freeze(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let request: FreezeRequest = if body.iter().all(u8::is_ascii_whitespace) {
        FreezeRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| AppError::InvalidReplication(format!("the request does not read: {e}")))?
    };
    let status = super::query::with_query_timeout(0, move || {
        state
            .storage
            .freeze_replication(&collection, &request.label)
    })
    .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

/// Thaw a frozen collection.
pub async fn thaw(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let status =
        super::query::with_query_timeout(0, move || state.storage.thaw_replication(&collection))
            .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealRequest {
    /// Each stream's last change that is in the sealed collection.
    pub heads: BTreeMap<Origin, SealedHead>,
    /// What the seal says of itself: any JSON.
    #[serde(default)]
    pub statement: serde_json::Value,
}

/// Seal the collection at the heads given.
pub async fn seal(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
    JsonBody(body): JsonBody<SealRequest>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let status = super::query::with_query_timeout(0, move || {
        state
            .storage
            .seal_replication(&collection, body.heads, body.statement)
    })
    .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

/// Give this replica a new stream of the collection.
pub async fn rotate(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let status =
        super::query::with_query_timeout(0, move || state.storage.rotate_replication(&collection))
            .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

/// The changes a seal set aside.
pub async fn discarded(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let timeout_secs = state.config.query_timeout;
    let discarded = super::query::with_query_timeout(timeout_secs, move || {
        state.storage.replication_discarded(&collection)
    })
    .await?;
    let data = serde_json::json!({ "discarded": discarded });
    Ok(Json(ApiResponse::success(data)))
}

/// The changes that were journaled and not applied to their documents.
pub async fn conflicts(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let timeout_secs = state.config.query_timeout;
    let conflicts = super::query::with_query_timeout(timeout_secs, move || {
        state.storage.replication_conflicts(&collection)
    })
    .await?;
    let data = serde_json::json!({ "conflicts": conflicts });
    Ok(Json(ApiResponse::success(data)))
}

/// The peers, each with what the reading of its journals met.
pub async fn peers(State(state): State<Arc<AppState>>) -> Result<Json<ApiResponse>, AppError> {
    let peers = super::query::with_query_timeout(0, move || state.storage.peers_status()).await?;
    let data = serde_json::json!({ "peers": peers });
    Ok(Json(ApiResponse::success(data)))
}

pub async fn peer(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<ApiResponse>, AppError> {
    let status =
        super::query::with_query_timeout(0, move || state.storage.peer_status(&name)).await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

/// Put a peer, or change one.
pub async fn put_peer(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    JsonBody(config): JsonBody<PeerConfig>,
) -> Result<Json<ApiResponse>, AppError> {
    let status =
        super::query::with_query_timeout(0, move || state.storage.put_peer(&name, config)).await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&status)?)))
}

pub async fn remove_peer(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<ApiResponse>, AppError> {
    let removed = name.clone();
    super::query::with_query_timeout(0, move || state.storage.remove_peer(&name)).await?;
    let data = serde_json::json!({ "removed": removed });
    Ok(Json(ApiResponse::success(data)))
}
