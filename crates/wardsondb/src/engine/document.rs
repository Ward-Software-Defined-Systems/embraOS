use std::collections::HashSet;
use std::ops::ControlFlow;

use chrono::Utc;
use serde_json::Value;
use uuid::Uuid;

use crate::engine::backend::{BackendResult, PartitionId, StorageBackend, WriteBatchWrapper};
use crate::error::AppError;
use crate::query::cancel;
use crate::query::filter::FilterNode;
use crate::replication::Replicated;
use crate::replication::change::Version;
use crate::replication::journal::{JournalWriter, version_of_doc};

use super::storage::Storage;

const MAX_DOCUMENT_SIZE: usize = 16 * 1024 * 1024; // 16 MB
const MAX_BULK_INSERT: usize = 10_000;
const MAX_CUSTOM_ID_LENGTH: usize = 512;
/// Documents a bulk mutation commits per batch, under the shards of that
/// chunk alone, so a whole-collection `delete_by_query` never holds every
/// writer off for the length of one commit.
const BULK_MUTATION_CHUNK: usize = 256;
/// The documents whose entries go into a new index in one batch, and the keys
/// that leave a partition in one.
const INDEX_CHUNK: usize = 1024;

/// Why `value` cannot name a collection, a document or an index: empty,
/// `.` or `..`, a path separator, or a control character. The index keys
/// end in `0x00` + the document id and separate compound fields with
/// `0x01` (`index::secondary`), so a control byte in an id would be read
/// as a separator; a `/` or `\` reaches a route's path parameter only
/// percent-encoded and names nothing a URL could address otherwise (#25).
/// `None` when the value can.
pub(crate) fn segment_fault(value: &str) -> Option<&'static str> {
    if value.is_empty() {
        return Some("cannot be empty");
    }
    if value == "." || value == ".." {
        return Some("cannot be '.' or '..'");
    }
    if value.chars().any(|c| c == '/' || c == '\\') {
        return Some("cannot contain a path separator");
    }
    if value.chars().any(char::is_control) {
        return Some("cannot contain a control character");
    }
    None
}

/// Validate a custom _id value. Returns the validated string or an error.
fn validate_custom_id(value: &Value) -> Result<String, AppError> {
    let s = match value {
        Value::String(s) if !s.is_empty() => s,
        _ => {
            return Err(AppError::InvalidDocument(
                "_id must be a non-empty string".into(),
            ));
        }
    };
    if let Some(why) = id_fault(s) {
        return Err(AppError::InvalidDocument(format!("_id {why}")));
    }
    Ok(s.clone())
}

/// Why a text is no document's id, when it is none. A client's `_id` and a
/// change of another replica are held to this one rule: an engine holds a
/// key's length to a bound of its own, and one of them stops the process
/// where a key is longer.
pub(crate) fn id_fault(id: &str) -> Option<&'static str> {
    if id.len() > MAX_CUSTOM_ID_LENGTH {
        return Some("exceeds maximum length of 512 bytes");
    }
    if id.starts_with('_') {
        return Some("must not start with underscore");
    }
    if id.contains('\x00') {
        return Some("contains invalid characters");
    }
    segment_fault(id)
}

/// A generated id: a UUIDv7, after the stream's name in an append-only
/// replicated collection.
fn generated_id(scope: Option<&str>) -> String {
    match scope {
        Some(scope) => format!("{scope}{}", Uuid::now_v7()),
        None => Uuid::now_v7().to_string(),
    }
}

/// What is wrong with a custom id in an append-only replicated collection,
/// whose documents' ids begin with the stream that wrote them.
fn scope_fault(scope: Option<&str>, id: &str) -> Option<String> {
    let scope = scope?;
    (!id.starts_with(scope)).then(|| {
        format!(
            "_id of a document of an append-only replicated collection begins with this replica's stream: {scope}"
        )
    })
}

/// The version a stored document of a replicated collection carries. Every
/// document of one has it: the collection was enabled while it was empty.
fn stored_version(id: &str, doc: &Value) -> Result<Version, AppError> {
    version_of_doc(doc).ok_or_else(|| {
        AppError::Internal(format!(
            "replication: document '{id}' of a replicated collection carries no version"
        ))
    })
}

/// Why a document of a bulk insert under an id the client chose is not
/// written, by what the collection was read to hold under it: one that is
/// there, or one that could not be read. That one may be there, and taken
/// for none it was written over.
fn why_not_new(id: &str, held: BackendResult<Option<Vec<u8>>>) -> Option<String> {
    match held {
        Ok(None) => None,
        Ok(Some(_)) => Some(format!("document already exists: {id}")),
        Err(e) => Some(format!("whether {id} exists could not be read: {e}")),
    }
}

/// A document's bytes as they are stored, within the size a document has.
fn stored_bytes(doc: &Value) -> Result<Vec<u8>, AppError> {
    let bytes = serde_json::to_vec(doc)?;
    if bytes.len() > MAX_DOCUMENT_SIZE {
        return Err(AppError::DocumentTooLarge);
    }
    Ok(bytes)
}

/// A document as it is stored. One that does not parse is the server's fault
/// and not the request's: 500, where the conversion from serde gives the 400 of
/// a body that does not read.
pub(crate) fn read_stored(bytes: &[u8]) -> Result<Value, AppError> {
    serde_json::from_slice(bytes)
        .map_err(|e| AppError::Internal(format!("a stored document does not parse: {e}")))
}

impl Storage {
    /// Commit a batch of document writes: through the collection's journal
    /// when it is replicated, which puts the batch on the disk before it
    /// returns, and as it is otherwise.
    fn commit_with(
        &self,
        batch: WriteBatchWrapper,
        journal: Option<JournalWriter<'_>>,
    ) -> Result<(), AppError> {
        match journal {
            Some(journal) => journal.commit(self, batch),
            None => self.commit_batch(batch),
        }
    }

    pub fn insert_document(&self, collection: &str, mut doc: Value) -> Result<Value, AppError> {
        self.check_not_poisoned()?;
        self.ensure_collection_exists(collection)?;
        let replicated = self.journal_of(collection)?;

        let obj = doc
            .as_object_mut()
            .ok_or_else(|| AppError::InvalidDocument("Document must be a JSON object".into()))?;

        // Resolved once — the custom-id duplicate check and the write below
        // share it instead of re-deriving the handle per use.
        let docs_partition = self.get_docs_partition(collection)?;
        // In an append-only replicated collection a document's id begins
        // with the stream that wrote it.
        let scope = replicated
            .as_ref()
            .and_then(|replicated| replicated.own_scope());

        // Determine ID: use custom _id if provided, otherwise generate UUIDv7.
        // A custom id holds its shard from the duplicate check to the commit:
        // two inserts of one id both passed the check otherwise, and the
        // second overwrote the first with a 201 of its own. A generated
        // UUIDv7 collides with nothing. It takes its shard only where the
        // scan accelerator holds something: an update or a delete by a
        // filter can find the document right behind its commit, and its hook
        // would run before the insert's.
        let mut custom = true;
        let (id, _shard) = if let Some(raw_id) = obj.remove("_id") {
            let custom_id = validate_custom_id(&raw_id)?;
            if let Some(fault) = scope_fault(scope.as_deref(), &custom_id) {
                return Err(AppError::InvalidDocument(fault));
            }
            let shard = self.lock_document(collection, &custom_id);
            if self
                .engine
                .get(&docs_partition, custom_id.as_bytes())?
                .is_some()
            {
                return Err(AppError::DocumentConflict(format!(
                    "Document already exists: {custom_id}"
                )));
            }
            (custom_id, Some(shard))
        } else {
            custom = false;
            let id = generated_id(scope.as_deref());
            let hooked = self.scan_accelerator.has_columns();
            let shard = hooked.then(|| self.lock_document(collection, &id));
            (id, shard)
        };
        // Behind "it is there already": a client that writes a document it
        // may have, and changes it then, goes on with little room.
        self.check_can_add()?;

        let now = Utc::now().to_rfc3339();
        obj.insert("_id".to_string(), Value::String(id.clone()));
        obj.insert("_rev".to_string(), Value::Number(1.into()));
        obj.insert("_created_at".to_string(), Value::String(now.clone()));
        obj.insert("_updated_at".to_string(), Value::String(now.clone()));
        obj.insert("_received_at".to_string(), Value::String(now));

        // Behind the shards and before the journal, to the end of the hook.
        let _write = self.write_into(collection, replicated.as_deref())?;
        let mut batch = self.write_batch();
        let (bytes, journal) = match &replicated {
            Some(replicated) => {
                // An id the client chose may be one that was deleted here:
                // the put is written over that deletion. Read under the
                // id's shard, before the journal's lock.
                let deleted = match custom {
                    true => replicated.tomb(self, &id)?,
                    false => None,
                };
                let mut journal = replicated.local_write()?;
                let bytes =
                    journal.local_put(&mut batch, &id, &mut doc, deleted, deleted.is_some())?;
                (bytes, Some(journal))
            }
            None => (stored_bytes(&doc)?, None),
        };
        batch.insert(&docs_partition, id.as_bytes(), &bytes)?;
        self.index_manager
            .add_index_entries_to_batch(&mut batch, collection, &id, &doc)?;
        self.commit_with(batch, journal)?;

        self.doc_counts.increment(collection, 1);
        self.scan_accelerator.on_insert(collection, &id, &doc);

        Ok(doc)
    }

    pub fn get_document(&self, collection: &str, id: &str) -> Result<Value, AppError> {
        self.ensure_collection_exists(collection)?;

        let docs_partition = self.get_docs_partition(collection)?;
        match self.engine.get(&docs_partition, id.as_bytes())? {
            Some(bytes) => read_stored(&bytes),
            None => Err(AppError::DocumentNotFound(id.to_string())),
        }
    }

    pub fn replace_document(
        &self,
        collection: &str,
        id: &str,
        doc: Value,
    ) -> Result<Value, AppError> {
        self.check_can_change()?;
        self.ensure_collection_exists(collection)?;

        let docs_partition = self.get_docs_partition(collection)?;
        let _shard = self.lock_document(collection, id);
        let replicated = self.journal_of(collection)?;
        // Behind the shard and before the journal, to the end of the hook.
        let _write = self.write_into(collection, replicated.as_deref())?;
        let existing_doc = self.read_existing(&docs_partition, id)?;
        self.replace_loaded(
            collection,
            id,
            &docs_partition,
            replicated.as_deref(),
            existing_doc,
            doc,
        )
    }

    /// The stored document, for a write that is about to replace it or to
    /// remove it. Read once the write has begun ([`Self::write_into`]): read
    /// before, it could be of a collection that was dropped and made again
    /// since, and its next revision was written into the new one, where
    /// nobody had put it and nothing counted it.
    fn read_existing(&self, docs_partition: &PartitionId, id: &str) -> Result<Value, AppError> {
        let existing_bytes = self
            .engine
            .get(docs_partition, id.as_bytes())?
            .ok_or_else(|| AppError::DocumentNotFound(id.to_string()))?;
        read_stored(&existing_bytes)
    }

    /// Replace `existing_doc` with `doc`: the revision check, the stamps,
    /// one batch that swaps the index entries with the document, the
    /// accelerator hook. The caller holds the document's shard and the write
    /// that has begun, and read `existing_doc` under both, which is what
    /// makes the revision it carries the one the commit supersedes.
    fn replace_loaded(
        &self,
        collection: &str,
        id: &str,
        docs_partition: &PartitionId,
        replicated: Option<&Replicated>,
        existing_doc: Value,
        mut doc: Value,
    ) -> Result<Value, AppError> {
        let old_rev = existing_doc
            .get("_rev")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        // Check for revision conflict if client sends _rev
        if let Some(client_rev) = doc.get("_rev").and_then(|v| v.as_u64())
            && client_rev != old_rev
        {
            return Err(AppError::DocumentConflict(format!(
                "Expected rev {client_rev}, current is {old_rev}"
            )));
        }

        let now = Utc::now().to_rfc3339();
        let created_at = existing_doc
            .get("_created_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let received_at = existing_doc
            .get("_received_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let obj = doc
            .as_object_mut()
            .ok_or_else(|| AppError::InvalidDocument("Document must be a JSON object".into()))?;
        obj.insert("_id".to_string(), Value::String(id.to_string()));
        obj.insert("_rev".to_string(), Value::Number((old_rev + 1).into()));
        obj.insert("_created_at".to_string(), Value::String(created_at));
        obj.insert("_updated_at".to_string(), Value::String(now));
        obj.insert("_received_at".to_string(), Value::String(received_at));

        let mut batch = self.write_batch();
        let (bytes, journal) = match replicated {
            Some(replicated) => {
                let base = stored_version(id, &existing_doc)?;
                let mut journal = replicated.local_rewrite()?;
                let bytes = journal.local_put(&mut batch, id, &mut doc, Some(base), false)?;
                (bytes, Some(journal))
            }
            None => (stored_bytes(&doc)?, None),
        };
        self.index_manager.remove_index_entries_from_batch(
            &mut batch,
            collection,
            id,
            &existing_doc,
        )?;
        batch.insert(docs_partition, id.as_bytes(), &bytes)?;
        self.index_manager
            .add_index_entries_to_batch(&mut batch, collection, id, &doc)?;
        self.commit_with(batch, journal)?;

        self.scan_accelerator
            .on_update(collection, id, &existing_doc, &doc);

        Ok(doc)
    }

    /// Merge `patch` into the stored document and replace it, one read under
    /// the document's shard: the merge and the commit see one revision, so
    /// the second read `replace_document` used to make is gone with the
    /// window it guarded.
    pub fn partial_update_document(
        &self,
        collection: &str,
        id: &str,
        patch: Value,
    ) -> Result<Value, AppError> {
        self.check_can_change()?;
        self.ensure_collection_exists(collection)?;

        let docs_partition = self.get_docs_partition(collection)?;
        let _shard = self.lock_document(collection, id);
        let replicated = self.journal_of(collection)?;
        let _write = self.write_into(collection, replicated.as_deref())?;
        let existing_doc = self.read_existing(&docs_partition, id)?;
        let mut merged = existing_doc.clone();
        json_merge_patch(&mut merged, &patch);
        self.replace_loaded(
            collection,
            id,
            &docs_partition,
            replicated.as_deref(),
            existing_doc,
            merged,
        )
    }

    pub fn delete_document(&self, collection: &str, id: &str) -> Result<(), AppError> {
        self.check_not_poisoned()?;
        self.ensure_collection_exists(collection)?;

        let docs_partition = self.get_docs_partition(collection)?;
        let _shard = self.lock_document(collection, id);
        let replicated = self.journal_of(collection)?;
        // Behind the shard and before the journal, to the end of the hook.
        let _write = self.write_into(collection, replicated.as_deref())?;
        let existing_doc = self.read_existing(&docs_partition, id)?;
        let mut batch = self.write_batch();
        let journal = match &replicated {
            Some(replicated) => {
                let base = stored_version(id, &existing_doc)?;
                let mut journal = replicated.local_rewrite()?;
                journal.local_delete(&mut batch, id, base)?;
                Some(journal)
            }
            None => None,
        };
        self.index_manager.remove_index_entries_from_batch(
            &mut batch,
            collection,
            id,
            &existing_doc,
        )?;
        batch.remove(&docs_partition, id.as_bytes())?;
        self.commit_with(batch, journal)?;

        self.doc_counts.increment(collection, -1);
        self.scan_accelerator
            .on_delete(collection, id, &existing_doc);

        Ok(())
    }

    pub fn bulk_insert_documents(
        &self,
        collection: &str,
        documents: Vec<Value>,
    ) -> Result<(u64, Vec<String>), AppError> {
        if documents.len() > MAX_BULK_INSERT {
            return Err(AppError::InvalidDocument(format!(
                "Bulk insert limited to {MAX_BULK_INSERT} documents per request"
            )));
        }
        self.check_not_poisoned()?;
        self.ensure_collection_exists(collection)?;
        let replicated = self.journal_of(collection)?;

        let docs_partition = self.get_docs_partition(collection)?;
        let scope = replicated
            .as_ref()
            .and_then(|replicated| replicated.own_scope());
        // (document index, message): reported in document order whichever
        // pass found the fault.
        let mut errors: Vec<(usize, String)> = Vec::new();
        // (index, id, bytes, doc, custom) — the doc stays for the index
        // writes, `custom` marks an id the collection must be checked for.
        let mut to_write: Vec<(usize, String, Vec<u8>, Value, bool)> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        // Pass one, no engine reads: ids, stamps and sizes.
        for (i, mut doc) in documents.into_iter().enumerate() {
            let obj = match doc.as_object_mut() {
                Some(obj) => obj,
                None => {
                    errors.push((i, format!("Document {i}: must be a JSON object")));
                    continue;
                }
            };

            // Determine ID: use custom _id if provided, otherwise generate UUIDv7
            let (id, custom) = if let Some(raw_id) = obj.remove("_id") {
                match validate_custom_id(&raw_id) {
                    Ok(custom_id) => {
                        if let Some(fault) = scope_fault(scope.as_deref(), &custom_id) {
                            errors.push((i, format!("Document {i}: {fault}")));
                            continue;
                        }
                        // Check for intra-batch duplicate
                        if seen_ids.contains(&custom_id) {
                            errors.push((
                                i,
                                format!("Document {i}: duplicate _id in batch: {custom_id}"),
                            ));
                            continue;
                        }
                        (custom_id, true)
                    }
                    Err(e) => {
                        errors.push((i, format!("Document {i}: {e}")));
                        continue;
                    }
                }
            } else {
                (generated_id(scope.as_deref()), false)
            };

            let now = Utc::now().to_rfc3339();
            obj.insert("_id".to_string(), Value::String(id.clone()));
            obj.insert("_rev".to_string(), Value::Number(1.into()));
            obj.insert("_created_at".to_string(), Value::String(now.clone()));
            obj.insert("_updated_at".to_string(), Value::String(now.clone()));
            obj.insert("_received_at".to_string(), Value::String(now));

            match serde_json::to_vec(&doc) {
                Ok(bytes) => {
                    if bytes.len() > MAX_DOCUMENT_SIZE {
                        errors.push((i, format!("Document {i}: exceeds 16 MB size limit")));
                    } else {
                        seen_ids.insert(id.clone());
                        to_write.push((i, id, bytes, doc, custom));
                    }
                }
                Err(e) => errors.push((i, format!("Document {i}: {e}"))),
            }
        }

        // Pass two, under the shards of the custom ids (taken in index order,
        // each once): the existence checks and the one commit, so an insert
        // of one of these ids on another thread sees the batch or is seen by
        // it, never both passing the check. The generated ids' shards are
        // taken as `insert_document` takes them.
        let mut inserted = 0u64;
        if !to_write.is_empty() {
            let hooked = self.scan_accelerator.has_columns();
            let _shards = self.lock_documents(
                collection,
                to_write
                    .iter()
                    .filter(|(_, _, _, _, custom)| *custom || hooked)
                    .map(|(_, id, _, _, _)| id.as_str()),
            );
            // Behind the shards and before the journal, to the end of the
            // hooks.
            let _write = self.write_into(collection, replicated.as_deref())?;
            // One multi-get for the custom ids: an id the collection holds
            // leaves the batch with its error, as does one that could not be
            // read, and every custom id when the read itself fails. The set keeps the retain linear — a
            // re-sent 10,000-id batch of existing ids is the retry pattern
            // of a client that chooses its own ids.
            let mut existing: HashSet<usize> = HashSet::new();
            {
                let custom: Vec<(usize, &str)> = to_write
                    .iter()
                    .filter(|(_, _, _, _, custom)| *custom)
                    .map(|(i, id, _, _, _)| (*i, id.as_str()))
                    .collect();
                if !custom.is_empty() {
                    let keys: Vec<&[u8]> = custom.iter().map(|(_, id)| id.as_bytes()).collect();
                    match self.engine.get_many(&docs_partition, &keys) {
                        Ok(found) => {
                            for ((i, id), held) in custom.iter().zip(found) {
                                if let Some(why) = why_not_new(id, held) {
                                    errors.push((*i, format!("Document {i}: {why}")));
                                    existing.insert(*i);
                                }
                            }
                        }
                        Err(e) => {
                            for (i, _) in &custom {
                                errors.push((*i, format!("Document {i}: {e}")));
                                existing.insert(*i);
                            }
                        }
                    }
                }
            }
            to_write.retain(|(i, ..)| !existing.contains(i));

            // The batch is one, whatever it holds: its documents have to fit,
            // and as much again for their entries and a replicated one's
            // changes. A document that is there is said to be there, as an
            // insert of it alone is.
            if !to_write.is_empty() {
                let bytes: u64 = to_write.iter().map(|(_, _, b, _, _)| b.len() as u64).sum();
                self.check_room_for(2 * bytes)?;
            }

            let mut batch = self.write_batch();
            let mut journal = None;
            if let Some(replicated) = &replicated
                && !to_write.is_empty()
            {
                // Each document is a change of this replica's stream: it
                // gets the change's version, which is in its bytes. An id
                // the client chose may be one that was deleted here; that
                // is read before the journal's lock, under the id's shard.
                let mut deleted = Vec::with_capacity(to_write.len());
                for (_, id, _, _, custom) in &to_write {
                    deleted.push(if *custom {
                        replicated.tomb(self, id)?
                    } else {
                        None
                    });
                }
                let mut writer = replicated.local_write()?;
                let mut too_large: HashSet<usize> = HashSet::new();
                for ((i, id, bytes, doc, _), deleted) in to_write.iter_mut().zip(deleted) {
                    // A document that is too large stages nothing, and the
                    // others are written without it.
                    let why =
                        match writer.local_put(&mut batch, id, doc, deleted, deleted.is_some()) {
                            Ok(stamped) => {
                                *bytes = stamped;
                                continue;
                            }
                            Err(AppError::DocumentTooLarge) => {
                                "exceeds 16 MB size limit".to_string()
                            }
                            Err(AppError::InvalidDocument(why)) => why,
                            Err(e) => return Err(e),
                        };
                    errors.push((*i, format!("Document {i}: {why}")));
                    too_large.insert(*i);
                }
                to_write.retain(|(i, ..)| !too_large.contains(i));
                journal = Some(writer);
            }

            if !to_write.is_empty() {
                for (_, id, bytes, doc, _) in &to_write {
                    batch.insert(&docs_partition, id.as_bytes(), bytes.as_slice())?;
                    self.index_manager
                        .add_index_entries_to_batch(&mut batch, collection, id, doc)?;
                }
                self.commit_with(batch, journal)?;
                inserted = to_write.len() as u64;
                self.doc_counts.increment(collection, inserted as i64);

                for (_, id, _bytes, doc, _) in &to_write {
                    self.scan_accelerator.on_insert(collection, id, doc);
                }
            }
        }

        errors.sort_by_key(|(i, _)| *i);
        Ok((inserted, errors.into_iter().map(|(_, m)| m).collect()))
    }

    /// Stream every document in the collection through `visit`, parsing
    /// during the scan (nothing else stays resident). A document that fails
    /// to parse fails the whole scan — the mutation-path policy (S2-8 owns
    /// any skip-vs-fail change).
    pub(crate) fn for_each_document(
        &self,
        collection: &str,
        visit: &mut dyn FnMut(Value) -> ControlFlow<()>,
    ) -> Result<(), AppError> {
        self.ensure_collection_exists(collection)?;
        let docs_partition = self.get_docs_partition(collection)?;
        // The error that stopped the scan: a document that does not parse,
        // or the read's timeout seen at a checkpoint.
        let mut scan_err: Option<AppError> = None;
        let mut seen = 0u64;
        self.engine.scan_full(&docs_partition, &mut |_, v| {
            if let Err(e) = cancel::checkpoint(&mut seen) {
                scan_err = Some(e);
                return ControlFlow::Break(());
            }
            match read_stored(v) {
                Ok(doc) => visit(doc),
                Err(e) => {
                    scan_err = Some(e);
                    ControlFlow::Break(())
                }
            }
        })?;
        if let Some(e) = scan_err {
            return Err(e);
        }
        Ok(())
    }

    pub fn scan_all_documents(&self, collection: &str) -> Result<Vec<Value>, AppError> {
        let mut docs = Vec::new();
        self.for_each_document(collection, &mut |doc| {
            docs.push(doc);
            ControlFlow::Continue(())
        })?;
        Ok(docs)
    }

    /// Delete all documents matching a filter. Returns the count of deleted
    /// documents.
    ///
    /// The scan keeps only the ids of the matches. The deletes run in
    /// chunks of `BULK_MUTATION_CHUNK`, each under the shards of its ids:
    /// every document is read again there and matched again, so a document
    /// another writer changed or removed since the scan is left alone, and
    /// its index entries are removed from the revision that is stored, never
    /// from the scan's stale copy. One batch commits each chunk.
    pub fn delete_by_query(&self, collection: &str, filter: &FilterNode) -> Result<u64, AppError> {
        self.delete_while(collection, filter, || Ok(true))
    }

    /// [`Self::delete_by_query`] for as long as `stands` says so: it is asked
    /// once the write of each chunk has begun, and what it goes by changes
    /// between two writes alone (`between_writes`).
    pub(crate) fn delete_while(
        &self,
        collection: &str,
        filter: &FilterNode,
        stands: impl Fn() -> Result<bool, AppError>,
    ) -> Result<u64, AppError> {
        self.check_not_poisoned()?;

        let ids = self.matching_ids(collection, filter)?;
        if ids.is_empty() {
            return Ok(0);
        }

        let replicated = self.journal_of(collection)?;
        let docs_partition = self.get_docs_partition(collection)?;
        let mut deleted = 0u64;
        for chunk in ids.chunks(BULK_MUTATION_CHUNK) {
            let _shards = self.lock_documents(collection, chunk.iter().map(String::as_str));
            let _write = self.write_into(collection, replicated.as_deref())?;
            if !stands()? {
                break;
            }
            let mut batch = self.write_batch();
            let mut journal = match &replicated {
                Some(replicated) => Some(replicated.local_rewrite()?),
                None => None,
            };
            let mut removed: Vec<(&str, Value)> = Vec::new();
            for id in chunk {
                let Some(bytes) = self.engine.get(&docs_partition, id.as_bytes())? else {
                    continue;
                };
                let doc = read_stored(&bytes)?;
                if !filter.matches(&doc) {
                    continue;
                }
                if let Some(journal) = journal.as_mut() {
                    journal.local_delete(&mut batch, id, stored_version(id, &doc)?)?;
                }
                self.index_manager
                    .remove_index_entries_from_batch(&mut batch, collection, id, &doc)?;
                batch.remove(&docs_partition, id.as_bytes())?;
                removed.push((id, doc));
            }
            if removed.is_empty() {
                continue;
            }
            self.commit_with(batch, journal)?;
            self.doc_counts
                .increment(collection, -(removed.len() as i64));
            for (id, doc) in &removed {
                self.scan_accelerator.on_delete(collection, id, doc);
            }
            deleted += removed.len() as u64;
        }

        Ok(deleted)
    }

    /// The ids of the documents `filter` matches, from one streamed scan
    /// that keeps nothing else resident.
    fn matching_ids(&self, collection: &str, filter: &FilterNode) -> Result<Vec<String>, AppError> {
        let mut ids: Vec<String> = Vec::new();
        self.for_each_document(collection, &mut |doc| {
            if filter.matches(&doc)
                && let Some(id) = doc.get("_id").and_then(|v| v.as_str())
            {
                ids.push(id.to_string());
            }
            ControlFlow::Continue(())
        })?;
        Ok(ids)
    }

    /// Update all documents matching a filter with $set operations.
    /// Returns the count of updated documents.
    ///
    /// Chunked under the shards like `delete_by_query`: each document is
    /// read and matched again under its shard, the `$set` applies to the
    /// stored revision, and one batch commits the chunk.
    pub fn update_by_query(
        &self,
        collection: &str,
        filter: &FilterNode,
        update: &Value,
    ) -> Result<u64, AppError> {
        self.check_not_poisoned()?;

        let set_fields = parse_set_updates(update)?;

        let ids = self.matching_ids(collection, filter)?;
        if ids.is_empty() {
            return Ok(0);
        }

        let replicated = self.journal_of(collection)?;
        let docs_partition = self.get_docs_partition(collection)?;
        let now = Utc::now().to_rfc3339();
        let mut updated = 0u64;

        for chunk in ids.chunks(BULK_MUTATION_CHUNK) {
            self.check_can_change()?;
            let _shards = self.lock_documents(collection, chunk.iter().map(String::as_str));
            let _write = self.write_into(collection, replicated.as_deref())?;
            let mut batch = self.write_batch();
            let mut journal = match &replicated {
                Some(replicated) => Some(replicated.local_rewrite()?),
                None => None,
            };
            // (id, old_doc, new_doc) for the accelerator hooks after the commit
            let mut update_pairs: Vec<(&str, Value, Value)> = Vec::new();

            for id in chunk {
                let Some(bytes) = self.engine.get(&docs_partition, id.as_bytes())? else {
                    continue;
                };
                let old_doc = read_stored(&bytes)?;
                if !filter.matches(&old_doc) {
                    continue;
                }
                let mut new_doc = old_doc.clone();
                let old_rev = new_doc.get("_rev").and_then(|v| v.as_u64()).unwrap_or(0);

                self.index_manager
                    .remove_index_entries_from_batch(&mut batch, collection, id, &old_doc)?;

                if let Some(obj) = new_doc.as_object_mut() {
                    for (path, value) in &set_fields {
                        set_nested_field(obj, path, value.clone());
                    }
                    // What is the server's stays the server's, as in a
                    // replace: a document under another id than its key is
                    // one that no replica takes.
                    for name in ["_id", "_created_at", "_received_at"] {
                        match old_doc.get(name) {
                            Some(held) => obj.insert(name.to_string(), held.clone()),
                            None => obj.remove(name),
                        };
                    }
                    obj.insert("_rev".to_string(), Value::Number((old_rev + 1).into()));
                    obj.insert("_updated_at".to_string(), Value::String(now.clone()));
                }

                let bytes = match journal.as_mut() {
                    Some(journal) => {
                        let base = stored_version(id, &old_doc)?;
                        journal.local_put(&mut batch, id, &mut new_doc, Some(base), false)?
                    }
                    None => stored_bytes(&new_doc)?,
                };
                batch.insert(&docs_partition, id.as_bytes(), bytes.as_slice())?;

                self.index_manager
                    .add_index_entries_to_batch(&mut batch, collection, id, &new_doc)?;

                update_pairs.push((id, old_doc, new_doc));
            }
            if update_pairs.is_empty() {
                continue;
            }

            self.commit_with(batch, journal)?;

            for (id, old_doc, new_doc) in &update_pairs {
                self.scan_accelerator
                    .on_update(collection, id, old_doc, new_doc);
            }
            updated += update_pairs.len() as u64;
        }

        Ok(updated)
    }

    /// Create a secondary index on one or more fields, filled from the
    /// documents there are, while they are read and written as ever.
    ///
    /// The index is registered before it is filled: every write from then on
    /// keeps it, and nothing is answered by it before it is whole. A document
    /// that was written between a look at the documents and the registration
    /// was in no index for good. Nothing of it is on record before it is
    /// whole, so one whose making was cut short is one that was never made.
    pub fn create_index(
        &self,
        collection: &str,
        name: &str,
        fields: &[String],
    ) -> Result<crate::index::secondary::IndexDef, AppError> {
        self.check_not_poisoned()?;
        let _alone = self.making_indexes.lock();
        self.ensure_collection_exists(collection)?;

        if fields.is_empty() {
            return Err(AppError::InvalidIndex(
                "Index must have at least one field".into(),
            ));
        }

        // Check for duplicate name
        let meta_key = format!("index:{collection}:{name}");
        if self.engine.get(&self.meta, meta_key.as_bytes())?.is_some() {
            return Err(AppError::IndexExists(name.to_string()));
        }

        // For single-field indexes, check if an index on this field already exists
        if fields.len() == 1
            && self
                .index_manager
                .get_index_for_field(collection, &fields[0])
                .is_some()
        {
            return Err(AppError::IndexExists(format!(
                "An index on field '{}' already exists",
                fields[0]
            )));
        }

        let def = crate::index::secondary::IndexDef::new(
            name.to_string(),
            collection.to_string(),
            fields.to_vec(),
            Utc::now().to_rfc3339(),
        );

        self.check_can_add()?;
        let partition_name = format!("{collection}#idx#{name}");
        let partition = self.create_partition(&partition_name)?;
        // An earlier making of this name that was cut short left entries.
        self.empty_partition(&partition)?;
        {
            // Between two writes: none is under way that knows the indexes as
            // they were. One that was as an index of this name was dropped
            // may have put its entry in, and one that ended after the look at
            // the documents would be in no index.
            let _between = self.between_writes();
            self.empty_partition(&partition)?;
            self.index_manager
                .register_making(def.clone(), partition.clone());
        }

        let made = self.fill_index(collection, name).and_then(|()| {
            let mut batch = self.write_batch();
            let meta_bytes = serde_json::to_vec(&def)?;
            batch.insert(&self.meta, meta_key.as_bytes(), &meta_bytes)?;
            self.commit_batch(batch)
        });
        if let Err(e) = made {
            self.index_manager.unregister(collection, name);
            // Behind the writes that still keep it. What cannot be taken out
            // goes with the next making of this name.
            drop(self.between_writes());
            let _ = self.empty_partition(&partition);
            return Err(e);
        }
        self.index_manager.made(collection, name);

        self.persist()?;

        Ok(def)
    }

    /// Put the entries of the documents there are into an index that is
    /// being made, in batches that each ask for room. Every document is read
    /// again under its shard: what is staged is the entry of the stored
    /// revision, as the write that made it staged it too.
    fn fill_index(&self, collection: &str, name: &str) -> Result<(), AppError> {
        let docs_partition = self.get_docs_partition(collection)?;
        let fill = |ids: &[String]| -> Result<(), AppError> {
            self.check_can_add()?;
            let _shards = self.lock_documents(collection, ids.iter().map(String::as_str));
            let keys: Vec<&[u8]> = ids.iter().map(|id| id.as_bytes()).collect();
            let mut batch = self.write_batch();
            for (id, bytes) in ids
                .iter()
                .zip(self.engine.get_many(&docs_partition, &keys)?)
            {
                let Some(bytes) = bytes? else { continue }; // deleted since
                let doc = read_stored(&bytes)?;
                self.index_manager
                    .add_entry_of_index_to_batch(&mut batch, collection, name, id, &doc)?;
            }
            self.commit_batch(batch)
        };
        // As far as the last document there is now: one behind it is written
        // from here on, and its write keeps the index.
        let Some(mut end) = self.engine.last_key(&docs_partition)? else {
            return Ok(());
        };
        end.push(0);
        let mut from = Vec::new();
        loop {
            let mut ids: Vec<String> = Vec::with_capacity(INDEX_CHUNK);
            self.engine
                .scan_range(&docs_partition, &from, &end, &mut |key, _| {
                    ids.push(String::from_utf8_lossy(key).into_owned());
                    match ids.len() < INDEX_CHUNK {
                        true => ControlFlow::Continue(()),
                        false => ControlFlow::Break(()),
                    }
                })?;
            let Some(last) = ids.last() else {
                return Ok(());
            };
            from = [last.as_bytes(), &[0]].concat();
            fill(&ids)?;
        }
    }

    /// Take every key out of a partition, in batches.
    fn empty_partition(&self, partition: &PartitionId) -> Result<(), AppError> {
        for keys in
            crate::engine::backend::collect_keys(&self.engine, partition)?.chunks(INDEX_CHUNK)
        {
            let mut batch = self.write_batch();
            for key in keys {
                batch.remove(partition, key.as_slice())?;
            }
            self.commit_batch(batch)?;
        }
        Ok(())
    }

    /// Drop a secondary index.
    pub fn drop_index(&self, collection: &str, name: &str) -> Result<(), AppError> {
        self.check_not_poisoned()?;
        // One of this name that is made again meanwhile would be dropped with
        // it.
        let _alone = self.making_indexes.lock();
        self.ensure_collection_exists(collection)?;

        let meta_key = format!("index:{collection}:{name}");
        if self.engine.get(&self.meta, meta_key.as_bytes())?.is_none() {
            return Err(AppError::IndexNotFound(format!("{collection}/{name}")));
        }

        let partition = self
            .index_manager
            .get_index_partition(collection, name)
            .ok_or_else(|| AppError::IndexNotFound(format!("{collection}/{name}")))?;

        // No query goes by it from here on, and one that does already is
        // asked again: it could find the index emptied.
        self.index_manager.withdraw(collection, name);
        // Keys only, values never copied; a mid-scan engine error aborts the
        // drop instead of committing a truncated removal.
        let dropped = crate::engine::backend::collect_keys(&self.engine, &partition)
            .map_err(AppError::from)
            .and_then(|keys| {
                let mut batch = self.write_batch();
                for key in &keys {
                    batch.remove(&partition, key.as_slice())?;
                }
                batch.remove(&self.meta, meta_key.as_bytes())?;
                self.commit_batch(batch)
            });
        if let Err(e) = dropped {
            self.index_manager.made(collection, name);
            return Err(e);
        }

        self.index_manager.unregister(collection, name);
        self.persist()?;

        Ok(())
    }

    /// List all indexes for a collection.
    pub fn list_indexes(
        &self,
        collection: &str,
    ) -> Result<Vec<crate::index::secondary::IndexDef>, AppError> {
        self.ensure_collection_exists(collection)?;
        Ok(self.index_manager.get_indexes_for_collection(collection))
    }

    pub fn ensure_collection_exists(&self, collection: &str) -> Result<(), AppError> {
        if !self.collection_exists(collection)? {
            return Err(AppError::CollectionNotFound(collection.to_string()));
        }
        Ok(())
    }
}

/// Parse $set updates from the update spec: {"$set": {"field": value, ...}}
fn parse_set_updates(update: &Value) -> Result<Vec<(String, Value)>, AppError> {
    let obj = update
        .as_object()
        .ok_or_else(|| AppError::InvalidQuery("Update must be a JSON object".into()))?;

    let set_obj = obj
        .get("$set")
        .and_then(|v| v.as_object())
        .ok_or_else(|| AppError::InvalidQuery("Update must contain a '$set' object".into()))?;

    Ok(set_obj
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect())
}

/// Set a nested field using dot-notation path, creating intermediate objects as needed.
fn set_nested_field(obj: &mut serde_json::Map<String, Value>, path: &str, value: Value) {
    // Depth limit: silently skip if too deep (validation happens at parse layer)
    if path.matches('.').count() >= 20 {
        return;
    }
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() == 1 {
        obj.insert(path.to_string(), value);
        return;
    }

    let mut current = obj;
    for part in &parts[..parts.len() - 1] {
        let entry = current
            .entry(part.to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Value::Object(inner) = entry {
            current = inner;
        } else {
            // Overwrite non-object with an object
            *entry = Value::Object(serde_json::Map::new());
            if let Value::Object(inner) = entry {
                current = inner;
            } else {
                return;
            }
        }
    }

    let last = parts.last().unwrap();
    current.insert(last.to_string(), value);
}

fn json_merge_patch(target: &mut Value, patch: &Value) {
    if let Value::Object(patch_obj) = patch
        && let Value::Object(target_obj) = target
    {
        for (key, value) in patch_obj {
            if value.is_null() {
                target_obj.remove(key);
            } else {
                let entry = target_obj.entry(key.clone()).or_insert(Value::Null);
                json_merge_patch(entry, value);
            }
        }
        return;
    }
    *target = patch.clone();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::storage::MemoryConfig;
    use crate::query::executor::execute_query;
    use crate::query::filter::parse_filter;
    use crate::query::parser::ParsedQuery;
    use serde_json::json;

    fn open() -> (tempfile::TempDir, Storage) {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        (tmp, storage)
    }

    /// A document of a bulk insert whose id could not be looked up is not
    /// written: taken for one that is not there, it went over the one that
    /// was.
    #[test]
    fn an_id_that_could_not_be_looked_up_is_not_written_over() {
        use crate::engine::backend::BackendError;
        assert_eq!(why_not_new("d1", Ok(None)), None);
        assert_eq!(
            why_not_new("d1", Ok(Some(b"{}".to_vec()))).as_deref(),
            Some("document already exists: d1")
        );
        let unread = why_not_new("d1", Err(BackendError::Internal("bad block".to_string())));
        let said = unread.expect("it may be there");
        assert!(
            said.starts_with("whether d1 exists could not be read: ") && said.contains("bad block"),
            "{said}"
        );
    }

    fn patch(field: &str, value: u64) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert(field.to_string(), json!(value));
        Value::Object(obj)
    }

    fn query(storage: &Storage, filter: Value) -> Vec<Value> {
        let parsed = ParsedQuery {
            filter: Some(parse_filter(&filter).unwrap()),
            sort: vec![],
            limit: 10,
            offset: 0,
            fields: None,
            count_only: false,
            cursor: None,
        };
        execute_query(storage, "c", &parsed).unwrap().docs
    }

    /// #64-1: two writers of one document, each patching its own field.
    /// Without the shard both read one revision and the second commit
    /// drops the first's field, and the index keeps the key of a value the
    /// document no longer holds.
    #[test]
    fn concurrent_patches_of_one_document_lose_no_update_and_leave_no_stale_index_key() {
        let (_tmp, storage) = open();
        storage
            .create_index("c", "idx_a", &["a".to_string()])
            .unwrap();
        storage
            .insert_document("c", json!({"_id": "x", "a": 0, "b": 0}))
            .unwrap();
        const ROUNDS: u64 = 500;
        std::thread::scope(|s| {
            for field in ["a", "b"] {
                let storage = &storage;
                s.spawn(move || {
                    for i in 1..=ROUNDS {
                        storage
                            .partial_update_document("c", "x", patch(field, i))
                            .unwrap();
                    }
                });
            }
        });

        let doc = storage.get_document("c", "x").unwrap();
        assert_eq!(doc["a"], ROUNDS, "every patch of a landed");
        assert_eq!(doc["b"], ROUNDS, "every patch of b landed");
        assert_eq!(
            doc["_rev"],
            1 + 2 * ROUNDS,
            "every commit moved the revision"
        );

        let (_, partition) = storage.index_manager.get_index_for_field("c", "a").unwrap();
        let keys = crate::engine::backend::collect_keys(&storage.engine, &partition).unwrap();
        assert_eq!(
            keys.len(),
            1,
            "the index holds the current value and no other"
        );
        assert_eq!(
            crate::index::secondary::extract_doc_id_from_key(&keys[0]).as_deref(),
            Some("x")
        );
        assert!(
            query(&storage, json!({"a": ROUNDS - 1})).is_empty(),
            "a superseded value finds nothing through the index"
        );
        assert_eq!(query(&storage, json!({"a": ROUNDS})).len(), 1);
    }

    /// #64-2: the custom-id duplicate check and the commit are one critical
    /// section, so of two inserts of one id exactly one is a document.
    #[test]
    fn concurrent_inserts_of_one_custom_id_give_one_conflict_and_count_one() {
        let (_tmp, storage) = open();
        let outcomes: Vec<Result<Value, AppError>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..2)
                .map(|n| {
                    let storage = &storage;
                    s.spawn(move || storage.insert_document("c", json!({"_id": "dup", "n": n})))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let ok = outcomes.iter().filter(|r| r.is_ok()).count();
        let conflicts = outcomes
            .iter()
            .filter(|r| matches!(r, Err(AppError::DocumentConflict(_))))
            .count();
        assert_eq!((ok, conflicts), (1, 1), "{outcomes:?}");
        assert_eq!(storage.doc_counts.get("c"), 1);
        let docs = storage.get_docs_partition("c").unwrap();
        assert_eq!(storage.engine.count_prefix(&docs, b"").unwrap(), 1);
    }

    /// A patch that names a revision other than the stored one is a
    /// conflict and changes nothing.
    #[test]
    fn a_patch_with_a_stale_rev_is_a_conflict_and_writes_nothing() {
        let (_tmp, storage) = open();
        storage
            .insert_document("c", json!({"_id": "x", "a": 1}))
            .unwrap();
        storage
            .partial_update_document("c", "x", json!({"a": 2}))
            .unwrap();
        let err = storage
            .partial_update_document("c", "x", json!({"_rev": 1, "a": 9}))
            .unwrap_err();
        assert!(matches!(err, AppError::DocumentConflict(_)), "{err:?}");
        let doc = storage.get_document("c", "x").unwrap();
        assert_eq!(doc["a"], 2);
        assert_eq!(doc["_rev"], 2);
        let doc = storage
            .partial_update_document("c", "x", json!({"_rev": 2, "a": 3}))
            .unwrap();
        assert_eq!(doc["a"], 3);
        assert_eq!(doc["_rev"], 3);
    }

    /// The bulk mutations commit in chunks under their shards; every match
    /// across the chunk boundary is mutated and counted.
    #[test]
    fn bulk_mutations_cover_every_match_across_their_chunks() {
        let (_tmp, storage) = open();
        let total = BULK_MUTATION_CHUNK * 2 + 17;
        let docs: Vec<Value> = (0..total)
            .map(|i| json!({"kind": if i % 3 == 0 { "a" } else { "b" }, "n": i}))
            .collect();
        let (inserted, errors) = storage.bulk_insert_documents("c", docs).unwrap();
        assert_eq!((inserted as usize, errors.len()), (total, 0));

        let filter = parse_filter(&json!({"kind": "a"})).unwrap();
        let expected = total.div_ceil(3) as u64;
        let updated = storage
            .update_by_query("c", &filter, &json!({"$set": {"seen": true}}))
            .unwrap();
        assert_eq!(updated, expected);
        assert_eq!(
            storage
                .matching_ids("c", &parse_filter(&json!({"seen": true})).unwrap())
                .unwrap()
                .len() as u64,
            expected
        );

        let deleted = storage.delete_by_query("c", &filter).unwrap();
        assert_eq!(deleted, expected);
        assert_eq!(storage.doc_counts.get("c") as u64, total as u64 - expected);
        assert!(storage.matching_ids("c", &filter).unwrap().is_empty());
    }

    /// `$set` writes what a client may write, as a replace does: a document
    /// stays under the id it is stored under, keeps its stamps, and grows
    /// no larger than a document may be.
    #[test]
    fn an_update_by_a_filter_keeps_a_documents_id_its_stamps_and_its_size() {
        let (_tmp, storage) = open();
        storage
            .insert_document("c", json!({"_id": "a", "kind": "x"}))
            .unwrap();
        let before = storage.get_document("c", "a").unwrap();
        let filter = parse_filter(&json!({"kind": "x"})).unwrap();
        let set = json!({"$set": {
            "n": 1, "_id": "b", "_rev": 40, "_created_at": "never", "_received_at.deep": 1
        }});
        assert_eq!(storage.update_by_query("c", &filter, &set).unwrap(), 1);
        let after = storage.get_document("c", "a").unwrap();
        for name in ["_id", "_created_at", "_received_at"] {
            assert_eq!(after[name], before[name], "{name}");
        }
        assert_eq!((&after["n"], &after["_rev"]), (&json!(1), &json!(2)));

        let large = json!({"$set": {"text": "x".repeat(MAX_DOCUMENT_SIZE)}});
        let refused = storage.update_by_query("c", &filter, &large).unwrap_err();
        assert!(matches!(refused, AppError::DocumentTooLarge), "{refused}");
        assert_eq!(storage.get_document("c", "a").unwrap(), after);
    }

    /// A bulk insert reports its faults in document order whichever pass
    /// found them, and an id the collection holds is refused under its
    /// shard while the rest of the batch lands.
    #[test]
    fn a_bulk_insert_keeps_its_errors_in_document_order() {
        let (_tmp, storage) = open();
        storage
            .insert_document("c", json!({"_id": "taken"}))
            .unwrap();
        let (inserted, errors) = storage
            .bulk_insert_documents(
                "c",
                vec![
                    json!({"_id": "taken", "n": 0}),
                    json!("not an object"),
                    json!({"_id": "fresh", "n": 2}),
                    json!({"_id": "fresh", "n": 3}),
                ],
            )
            .unwrap();
        assert_eq!(inserted, 1);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].starts_with("Document 0:") && errors[0].contains("already exists"));
        assert!(errors[1].starts_with("Document 1:"));
        assert!(errors[2].starts_with("Document 3:") && errors[2].contains("duplicate _id"));
        assert_eq!(storage.get_document("c", "fresh").unwrap()["n"], 2);
        assert_eq!(storage.doc_counts.get("c"), 2);
    }
}
