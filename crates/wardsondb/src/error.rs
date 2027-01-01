use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

#[derive(Debug, thiserror::Error)]
#[allow(dead_code)]
pub enum AppError {
    #[error("Collection not found: {0}")]
    CollectionNotFound(String),

    #[error("Document not found: {0}")]
    DocumentNotFound(String),

    #[error("Collection already exists: {0}")]
    CollectionExists(String),

    /// The collection was dropped and made again, or its replication was
    /// enabled, between a write's look at it and the write.
    #[error(
        "Collection changed while this write began: {0}. It was not written, or not to its end where it goes by a filter: send it again"
    )]
    CollectionChanged(String),

    #[error("Index already exists: {0}")]
    IndexExists(String),

    #[error("Invalid document: {0}")]
    InvalidDocument(String),

    #[error("Invalid query: {0}")]
    InvalidQuery(String),

    #[error("Invalid index: {0}")]
    InvalidIndex(String),

    #[error("Index not found: {0}")]
    IndexNotFound(String),

    #[error("Schema violation: {0}")]
    SchemaViolation(String),

    #[error("Document conflict: {0}")]
    DocumentConflict(String),

    #[error("Invalid pipeline: {0}")]
    InvalidPipeline(String),

    #[error("Document too large")]
    DocumentTooLarge,

    #[error("Query exceeded timeout of {0} seconds")]
    QueryTimeout(u64),

    #[error(
        "Storage engine poisoned: a fatal flush/compaction error occurred. Server must be restarted."
    )]
    StoragePoisoned,

    /// The data directory's filesystem has less room than `--min-free-mb`
    /// asks for: a write that adds to it is not taken.
    #[error(
        "No room: {free_mb} MiB are free on the data directory's filesystem, and this write needs {needed_mb} MiB to be (--min-free-mb). Reads and deletes go on."
    )]
    InsufficientStorage { free_mb: u64, needed_mb: u64 },

    /// The server runs without `--replication`: nothing of replication is
    /// answered, and a collection that was replicated takes no write.
    #[error("Replication is off: the server was started without --replication")]
    ReplicationOff,

    #[error("Collection is not replicated: {0}")]
    NotReplicated(String),

    #[error("Invalid replication request: {0}")]
    InvalidReplication(String),

    /// The collection is frozen: it takes no write of this database's own
    /// until it is thawed.
    #[error("Collection is frozen: {0}")]
    CollectionFrozen(String),

    /// The collection is sealed: it takes no change any more.
    #[error("Collection is sealed: {0}")]
    CollectionSealed(String),

    /// The collection is append-only: a document of it is not replaced,
    /// patched or deleted.
    #[error("Collection is append-only: {0}")]
    AppendOnly(String),

    /// A page was read after a place that is no longer where the journal
    /// of its source is read to here.
    #[error("Checkpoint moved: {0}")]
    CheckpointMoved(String),

    #[error("Peer not found: {0}")]
    PeerNotFound(String),

    #[error("Internal error: {0}")]
    Internal(String),
}

impl AppError {
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            AppError::CollectionNotFound(_) => (StatusCode::NOT_FOUND, "COLLECTION_NOT_FOUND"),
            AppError::DocumentNotFound(_) => (StatusCode::NOT_FOUND, "DOCUMENT_NOT_FOUND"),
            AppError::CollectionExists(_) => (StatusCode::CONFLICT, "COLLECTION_EXISTS"),
            AppError::CollectionChanged(_) => (StatusCode::CONFLICT, "COLLECTION_CHANGED"),
            AppError::IndexExists(_) => (StatusCode::CONFLICT, "INDEX_EXISTS"),
            AppError::InvalidDocument(_) => (StatusCode::BAD_REQUEST, "INVALID_DOCUMENT"),
            AppError::InvalidQuery(_) => (StatusCode::BAD_REQUEST, "INVALID_QUERY"),
            AppError::InvalidIndex(_) => (StatusCode::BAD_REQUEST, "INVALID_INDEX"),
            AppError::IndexNotFound(_) => (StatusCode::NOT_FOUND, "INDEX_NOT_FOUND"),
            AppError::SchemaViolation(_) => (StatusCode::BAD_REQUEST, "SCHEMA_VIOLATION"),
            AppError::DocumentConflict(_) => (StatusCode::CONFLICT, "DOCUMENT_CONFLICT"),
            AppError::InvalidPipeline(_) => (StatusCode::BAD_REQUEST, "INVALID_PIPELINE"),
            AppError::DocumentTooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "DOCUMENT_TOO_LARGE"),
            AppError::QueryTimeout(_) => (StatusCode::REQUEST_TIMEOUT, "QUERY_TIMEOUT"),
            AppError::StoragePoisoned => (StatusCode::SERVICE_UNAVAILABLE, "STORAGE_POISONED"),
            AppError::InsufficientStorage { .. } => {
                (StatusCode::INSUFFICIENT_STORAGE, "INSUFFICIENT_STORAGE")
            }
            AppError::ReplicationOff => (StatusCode::NOT_FOUND, "REPLICATION_OFF"),
            AppError::NotReplicated(_) => (StatusCode::NOT_FOUND, "NOT_REPLICATED"),
            AppError::InvalidReplication(_) => (StatusCode::BAD_REQUEST, "INVALID_REPLICATION"),
            AppError::CollectionFrozen(_) => (StatusCode::CONFLICT, "COLLECTION_FROZEN"),
            AppError::CollectionSealed(_) => (StatusCode::CONFLICT, "COLLECTION_SEALED"),
            AppError::AppendOnly(_) => (StatusCode::CONFLICT, "APPEND_ONLY"),
            AppError::CheckpointMoved(_) => (StatusCode::CONFLICT, "CHECKPOINT_MOVED"),
            AppError::PeerNotFound(_) => (StatusCode::NOT_FOUND, "PEER_NOT_FOUND"),
            AppError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        let message = self.to_string();
        let body = serde_json::json!({
            "ok": false,
            "error": {
                "code": code,
                "message": message,
            },
            "meta": {}
        });
        (status, Json(body)).into_response()
    }
}

impl From<serde_json::Error> for AppError {
    fn from(e: serde_json::Error) -> Self {
        AppError::InvalidDocument(format!("JSON error: {e}"))
    }
}
