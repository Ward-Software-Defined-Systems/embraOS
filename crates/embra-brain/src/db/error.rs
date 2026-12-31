use thiserror::Error;

#[derive(Error, Debug)]
pub enum WardsonDbError {
    #[error("WardSONDB HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("WardSONDB returned error {status}: {body}")]
    Api { status: u16, body: String },

    #[error("Document not found: {collection}/{id}")]
    DocumentNotFound { collection: String, id: String },

    /// A collection or document id that cannot stand in a URL as itself
    /// (`client::segment_ok`); nothing was sent.
    #[error("{0}")]
    InvalidName(String),
}

impl WardsonDbError {
    /// Returns true if this error represents an HTTP 409 DOCUMENT_CONFLICT.
    pub fn is_conflict(&self) -> bool {
        matches!(self, WardsonDbError::Api { status: 409, .. })
    }

    /// True for a document that is not there: the read's own variant, and a
    /// 404 from any other call. Every other failure — a timeout, a 500 —
    /// says nothing about the document.
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            WardsonDbError::DocumentNotFound { .. } | WardsonDbError::Api { status: 404, .. }
        )
    }
}

/// `WardsonDbError::is_not_found` through the `anyhow::Error` the client
/// returns.
pub fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<WardsonDbError>().is_some_and(WardsonDbError::is_not_found)
}

/// Whether the database answered the call that failed. One that did not, a
/// connection that broke for one, can have been carried out all the same.
pub fn was_answered(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<WardsonDbError>(), Some(WardsonDbError::Api { .. } | WardsonDbError::DocumentNotFound { .. } | WardsonDbError::InvalidName(_)))
}

/// True for a name that the client sends to no server, since nothing there
/// can have it.
pub fn is_invalid_name(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<WardsonDbError>(), Some(WardsonDbError::InvalidName(_)))
}

/// True for a 413 from the server: a document past the 16 MiB it takes for
/// one.
pub fn is_too_large(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<WardsonDbError>(), Some(WardsonDbError::Api { status: 413, .. }))
}

/// True for a 409 from the server: a create that found its target there.
pub fn is_conflict(e: &anyhow::Error) -> bool {
    e.downcast_ref::<WardsonDbError>().is_some_and(WardsonDbError::is_conflict)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_document_reads_as_not_found() {
        let missing: anyhow::Error =
            WardsonDbError::DocumentNotFound { collection: "memory.semantic".into(), id: "n1".into() }.into();
        let gone: anyhow::Error = WardsonDbError::Api { status: 404, body: String::new() }.into();
        let broken: anyhow::Error = WardsonDbError::Api { status: 500, body: String::new() }.into();
        assert!(is_not_found(&missing));
        assert!(is_not_found(&gone));
        assert!(!is_not_found(&broken));
        assert!(!is_not_found(&anyhow::anyhow!("connection reset")));
    }
}
