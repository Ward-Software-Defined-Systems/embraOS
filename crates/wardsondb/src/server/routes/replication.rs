//! Replication, on the API port: a collection is enabled for it, its
//! journal is read, another replica's changes are applied to it.
//!
//! Every route here answers `404 REPLICATION_OFF` on a server that was
//! started without `--replication`.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;

use crate::error::AppError;
use crate::replication::Admit;
use crate::replication::journal::{Offered, PAGE_CHANGES};
use crate::server::AppState;
use crate::server::middleware::error_handler::JsonBody;
use crate::server::response::ApiResponse;

/// Which collections are replicated.
pub async fn overview(State(state): State<Arc<AppState>>) -> Result<Json<ApiResponse>, AppError> {
    if !state.storage.replication.is_on() {
        return Err(AppError::ReplicationOff);
    }
    let data = serde_json::json!({ "collections": state.storage.replication.names() });
    Ok(Json(ApiResponse::success(data)))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EnableRequest {
    /// Which streams the collection takes changes of beside its own:
    /// `"all"` (the default), or `{"listed": [<stream>, ...]}`.
    pub admit: Option<Admit>,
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
        state.storage.enable_replication(&collection, admit)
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
}

/// One page of the collection's journal, in its order, as far as it is on
/// the disk.
pub async fn changes(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
    Query(query): Query<ChangesQuery>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let timeout_secs = state.config.query_timeout;
    let limit = query.limit.unwrap_or(PAGE_CHANGES);
    let page = super::query::with_query_timeout(timeout_secs, move || {
        state.storage.changes_after(&collection, query.after, limit)
    })
    .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&page)?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyRequest {
    /// Where the changes were read from: the name this replica keeps how
    /// far it read that journal under. Without it nothing is kept.
    pub source: Option<String>,
    pub changes: Vec<Offered>,
}

/// Apply another replica's changes, in their order.
pub async fn apply(
    State(state): State<Arc<AppState>>,
    Path(collection): Path<String>,
    JsonBody(body): JsonBody<ApplyRequest>,
) -> Result<Json<ApiResponse>, AppError> {
    super::valid_segment("collection name", &collection)?;
    let applied = super::query::with_query_timeout(0, move || {
        state
            .storage
            .apply_changes(&collection, body.source.as_deref(), body.changes)
    })
    .await?;
    Ok(Json(ApiResponse::success(serde_json::to_value(&applied)?)))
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
