use thiserror::Error;

/// What an operator can take off DATA.
pub(crate) const MAKES_ROOM: &str = "Room is made with files in /embra/workspace that are not needed, \
     a backup (/backup delete) or the files of a native model that is not in use (/native remove)";

#[derive(Error, Debug)]
pub enum WardsonDbError {
    #[error("WardSONDB HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("WardSONDB returned error {status}: {body}")]
    Api { status: u16, body: String },

    /// A 507: the database takes nothing new while DATA is nearly full. Its
    /// own words name a flag of its program; these say what makes room.
    #[error(
        "DATA is nearly full: the database takes nothing new while less than {} MiB are free there. {}",
        embra_boot::layout::DATABASE_FLOOR_MIB,
        MAKES_ROOM
    )]
    DataFull,

    #[error("Document not found: {collection}/{id}")]
    DocumentNotFound { collection: String, id: String },

    /// A collection or document id that cannot stand in a URL as itself
    /// (`client::segment_ok`); nothing was sent.
    #[error("{0}")]
    InvalidName(String),
}

impl WardsonDbError {
    /// The error a status that is no success stands for.
    pub fn of(status: u16, body: String) -> Self {
        match status {
            507 => WardsonDbError::DataFull,
            _ => WardsonDbError::Api { status, body },
        }
    }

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
    !matches!(e.downcast_ref::<WardsonDbError>(), None | Some(WardsonDbError::Http(_)))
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

    /// The database's refusal while DATA is nearly full says what makes room,
    /// in the operator's words: its own name a flag of its program, which
    /// nobody here can set. It is an answer, and no conflict and no absence.
    #[test]
    fn a_refusal_for_want_of_room_says_what_makes_room() {
        let full: anyhow::Error =
            WardsonDbError::of(507, r#"{"error":{"message":"No room: 3 MiB are free (--min-free-mb)."}}"#.to_string()).into();
        let said = full.to_string();
        for part in ["DATA is nearly full", "128 MiB", "/embra/workspace", "/backup delete", "/native remove"] {
            assert!(said.contains(part), "{said}");
        }
        assert!(!said.contains("--min-free-mb"), "{said}");
        assert!(was_answered(&full) && !is_not_found(&full) && !is_conflict(&full) && !is_too_large(&full));
        assert!(!was_answered(&anyhow::anyhow!("connection reset")));
        assert!(matches!(WardsonDbError::of(503, String::new()), WardsonDbError::Api { status: 503, .. }));
    }
}
