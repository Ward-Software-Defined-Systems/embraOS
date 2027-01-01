//! Applying another replica's changes.
//!
//! A change is taken when it is its origin's next one and names this
//! replica's head of that stream as the one before it. It is then in the
//! journal, whatever becomes of its document: a change whose document here
//! is not at the version it was written over is a **conflict**, recorded
//! and left out of the document, which keeps its local value. In an
//! append-only collection a change that is no new document of its own
//! stream is a conflict too, and so is one whose document is larger than
//! the collection takes.
//!
//! Applying is idempotent: a change this replica took before is `same`,
//! and writes nothing.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;

use crate::engine::backend::{PartitionId, StorageBackend};
use crate::engine::document::{id_fault, segment_fault};
use crate::engine::storage::Storage;
use crate::error::AppError;

use super::change::{Change, Hash, JournalId, Op, Origin, Version};
use super::journal::{Offered, PAGE_CHANGES, version_of_doc};
use super::{Conflict, Replicated, Why, id_scope};

/// The largest document, as `engine::document` bounds it.
const MAX_DOCUMENT_SIZE: usize = 16 * 1024 * 1024;
/// The longest name of a source a checkpoint is kept under.
pub(crate) const SOURCE_MAX: usize = 128;

/// What became of one offered change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Journaled, and its document is what it says.
    Applied,
    /// Taken here before: nothing was written.
    Same,
    /// Journaled; its document here is as it was. The conflict is
    /// recorded.
    Conflict,
    /// Its stream is not one this collection admits.
    Unadmitted,
    /// It does not continue the history of its stream that is held here:
    /// the origin wrote two. The stream is followed no further.
    Forked,
    /// The collection is being sealed here, and the change lies outside
    /// the seal: nothing was written.
    Outside,
}

/// Why the changes after a place were not looked at.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Stopped {
    /// The index of the change that stopped the batch.
    pub at: usize,
    pub why: String,
}

/// What an apply did.
#[derive(Debug, Serialize)]
pub struct Applied {
    /// One outcome for each change up to the one that stopped the batch.
    pub outcomes: Vec<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Stopped>,
    /// How far the source's journal is read now, when a source was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<u64>,
}

/// One page of a source's journal, as the reader that applies it read it.
#[derive(Clone, Copy, Debug)]
pub struct Read<'a> {
    /// The name the source's checkpoint is kept under here.
    pub source: &'a str,
    /// The place the page was read after. The apply is refused when the
    /// checkpoint here is another one: the page is of a reading that was
    /// overtaken.
    pub after: u64,
    /// The id of the journal the page was read from.
    pub journal_id: JournalId,
    /// The journal's last place on the source's disk, as the page said it:
    /// a page without a change moves the checkpoint there.
    pub head: u64,
    /// The source's own stream of the collection, as the page said it: it
    /// is taken whatever places for streams there are ([`super::STREAMS_MAX`]).
    pub own: Option<Origin>,
}

/// Where the offered changes come from.
#[derive(Clone, Copy)]
enum Source<'a> {
    Unnamed,
    Named(&'a str),
    Read(Read<'a>),
}

impl Source<'_> {
    fn name(&self) -> Option<&str> {
        match self {
            Source::Unnamed => None,
            Source::Named(name) => Some(name),
            Source::Read(read) => Some(read.source),
        }
    }
}

/// What a document id is at here.
enum Local {
    Doc(Value),
    Deleted(Version),
    Absent,
}

/// What the commit leaves to tell the counters and the scan accelerator.
enum Effect {
    Insert(String, Value),
    Update(String, Value, Value),
    Delete(String, Value),
}

/// What a change must be beside its signature to be stored here: an id the
/// collection can hold, and for a put the document every replica stores,
/// carrying its own id and the change's version. The document's bytes come
/// back for the batch.
fn storable(change: &Change) -> Result<Option<Vec<u8>>, String> {
    if let Some(why) = id_fault(&change.id) {
        return Err(format!("the change's document id {why}"));
    }
    let Some(doc) = &change.doc else {
        return Ok(None);
    };
    if doc.get("_id").and_then(Value::as_str) != Some(change.id.as_str()) {
        return Err("the change's document does not carry the change's id".to_string());
    }
    if version_of_doc(doc) != Some(change.version()) {
        return Err("the change's document does not carry the change's version".to_string());
    }
    let bytes = serde_json::to_vec(doc).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_DOCUMENT_SIZE {
        return Err("the change's document exceeds the 16 MB size limit".to_string());
    }
    Ok(Some(bytes))
}

/// Whether a source's name is one a checkpoint can be kept under.
pub(crate) fn source_fault(source: &str) -> bool {
    source.len() > SOURCE_MAX || segment_fault(source).is_some()
}

impl Storage {
    fn local_of(
        &self,
        replicated: &Replicated,
        docs_partition: &PartitionId,
        id: &str,
    ) -> Result<Local, AppError> {
        if let Some(bytes) = self.engine.get(docs_partition, id.as_bytes())? {
            return Ok(Local::Doc(serde_json::from_slice(&bytes)?));
        }
        Ok(match replicated.tomb(self, id)? {
            Some(version) => Local::Deleted(version),
            None => Local::Absent,
        })
    }

    /// Apply `offered`, in its order, to `collection`: one batch commits
    /// the changes that were taken, their streams' heads and, when `source`
    /// names where they were read from, how far that source's journal is
    /// read now. The batch is on the disk before this returns.
    ///
    /// A change that is not its origin's next one stops the batch (a gap:
    /// the ones before it are missing), and so does one that does not
    /// verify. What came before it is committed.
    ///
    /// A sealed collection takes none; one that is being sealed takes the
    /// changes its seal names, and is sealed by the apply that brings the
    /// last of them.
    pub fn apply_changes(
        &self,
        collection: &str,
        source: Option<&str>,
        offered: Vec<Offered>,
    ) -> Result<Applied, AppError> {
        let source = match source {
            Some(name) => Source::Named(name),
            None => Source::Unnamed,
        };
        self.apply(collection, source, offered)
    }

    /// Apply one page a reader read of a source's journal: as
    /// [`Storage::apply_changes`], and only if the checkpoint here is
    /// still the place the page was read after
    /// ([`AppError::CheckpointMoved`] otherwise, and nothing is written).
    pub fn apply_read(
        &self,
        collection: &str,
        read: Read<'_>,
        offered: Vec<Offered>,
    ) -> Result<Applied, AppError> {
        self.apply(collection, Source::Read(read), offered)
    }

    fn apply(
        &self,
        collection: &str,
        source: Source<'_>,
        offered: Vec<Offered>,
    ) -> Result<Applied, AppError> {
        self.check_not_poisoned()?;
        let replicated = self.replicated(collection)?;
        if offered.len() > PAGE_CHANGES {
            return Err(AppError::InvalidReplication(format!(
                "an apply takes {PAGE_CHANGES} changes at most"
            )));
        }
        if source.name().is_some_and(source_fault) {
            return Err(AppError::InvalidReplication(
                "a source's name is 1 to 128 bytes without a separator or a control character"
                    .to_string(),
            ));
        }
        let page_is_empty = offered.is_empty();

        // What each change is by itself, before any lock is taken: a
        // signature is not verified under one.
        let mut stopped = None;
        let mut bytes_of: Vec<Option<Vec<u8>>> = Vec::with_capacity(offered.len());
        for (at, one) in offered.iter().enumerate() {
            let checked = one
                .change
                .verify(collection)
                .map_err(|fault| fault.to_string())
                .and_then(|()| storable(&one.change));
            match checked {
                Ok(bytes) => bytes_of.push(bytes),
                Err(why) => {
                    stopped = Some(Stopped { at, why });
                    break;
                }
            }
        }
        let offered = &offered[..bytes_of.len()];

        let docs_partition = self.get_docs_partition(collection)?;
        let shards =
            self.lock_documents(collection, offered.iter().map(|one| one.change.id.as_str()));
        let write = self.write_into(collection, Some(&replicated))?;
        let mut journal = replicated.write();
        if journal.state.sealed.is_some() {
            return Err(AppError::CollectionSealed(collection.to_string()));
        }
        // What is kept of the reading the page belongs to.
        let mut kept = (0, JournalId::NONE);
        if let Source::Read(read) = &source {
            kept = replicated.pull_at(self, read.source)?;
            let another_journal = kept.1 != JournalId::NONE && kept.1 != read.journal_id;
            if kept.0 != read.after || another_journal {
                return Err(AppError::CheckpointMoved(format!(
                    "{collection}: the journal of '{}' is read as far as {} here, and the page was read after {}",
                    read.source, kept.0, read.after
                )));
            }
        }
        let sealing = journal.state.sealing.clone();
        let mut batch = self.write_batch();
        let mut staged = false;
        let mut outcomes = Vec::with_capacity(offered.len());
        let mut effects: Vec<Effect> = Vec::new();
        // What this batch made of a document, for a later change of it.
        let mut locals: HashMap<&str, Local> = HashMap::new();
        // The hashes this batch journaled, for a change it meets twice.
        let mut taken: HashMap<(Origin, u64), Hash> = HashMap::new();
        let mut read_to = None;
        // The bytes of the documents this batch brings.
        let mut brought = 0u64;

        for (at, (one, bytes)) in offered.iter().zip(bytes_of).enumerate() {
            let change = &one.change;
            let named = sealing
                .as_ref()
                .is_some_and(|seal| seal.heads.contains_key(&change.origin));
            let as_own = |journal: &mut super::journal::JournalWriter<'_>| match &source {
                Source::Read(Read {
                    source,
                    own: Some(own),
                    ..
                }) => journal.admits_as_own(source, *own, &change.origin),
                _ => false,
            };
            if !journal.admits(&change.origin, named) && !as_own(&mut journal) {
                outcomes.push(Outcome::Unadmitted);
                read_to = Some(one.lseq);
                continue;
            }
            // A seal that waits here takes its own changes and no other: a
            // stream as far as the seal names it, and at the seal's last
            // number the change the seal names.
            if let Some(seal) = &sealing {
                let within = seal.heads.get(&change.origin).is_some_and(|head| {
                    change.oseq < head.oseq
                        || (change.oseq == head.oseq && change.hash == head.hash)
                });
                if !within {
                    outcomes.push(Outcome::Outside);
                    read_to = Some(one.lseq);
                    continue;
                }
            }
            let head = journal.head(&change.origin);
            if head.fork.is_some() {
                outcomes.push(Outcome::Forked);
                read_to = Some(one.lseq);
                continue;
            }
            if change.oseq <= head.oseq {
                // Taken before: the same change again, or a second history.
                let held = match taken.get(&(change.origin, change.oseq)) {
                    Some(hash) => Some(*hash),
                    None => replicated.hash_taken(self, &change.origin, change.oseq)?,
                };
                if held == Some(change.hash) {
                    outcomes.push(Outcome::Same);
                } else {
                    journal.stage_fork(&mut batch, change)?;
                    staged = true;
                    outcomes.push(Outcome::Forked);
                }
                read_to = Some(one.lseq);
                continue;
            }
            if change.oseq > head.oseq + 1 {
                stopped = Some(Stopped {
                    at,
                    why: format!(
                        "a gap: change {} of stream {} was offered, and this replica holds the stream as far as {}",
                        change.oseq,
                        change.origin.to_hex(),
                        head.oseq
                    ),
                });
                break;
            }
            if change.prev != head.hash {
                journal.stage_fork(&mut batch, change)?;
                staged = true;
                outcomes.push(Outcome::Forked);
                read_to = Some(one.lseq);
                continue;
            }

            // The stream's next change: journaled, whatever becomes of its
            // document.
            let lseq = journal.stage(&mut batch, change)?;
            staged = true;
            taken.insert((change.origin, change.oseq), change.hash);
            read_to = Some(one.lseq);

            let id = change.id.as_str();
            let local = match locals.remove(id) {
                Some(local) => local,
                None => self.local_of(&replicated, &docs_partition, id)?,
            };
            let local_version = match &local {
                Local::Doc(doc) => Some(version_of_doc(doc).ok_or_else(|| {
                    AppError::Internal(format!(
                        "replication: document '{id}' of a replicated collection carries no version"
                    ))
                })?),
                Local::Deleted(version) => Some(*version),
                Local::Absent => None,
            };
            // In an append-only collection a change is a new document of
            // its own stream.
            let allowed = !replicated.append_only
                || (change.op == Op::Put
                    && change.base.is_none()
                    && id.starts_with(&id_scope(&change.origin)));
            // A delete is of a document that is there.
            let over = change.base == local_version
                && (change.op == Op::Put || matches!(local, Local::Doc(_)));
            let size = bytes.as_ref().map_or(0, |bytes| bytes.len() as u64);
            brought += size;
            let fits = replicated.document_max.is_none_or(|max| size <= max);
            if !allowed || !over || !fits {
                journal.stage_conflict(
                    &mut batch,
                    &Conflict {
                        lseq,
                        id: id.to_string(),
                        change: change.version(),
                        base: change.base,
                        local: local_version,
                        why: if !allowed {
                            Why::AppendOnly
                        } else if !fits {
                            Why::Size
                        } else {
                            Why::Version
                        },
                    },
                )?;
                outcomes.push(Outcome::Conflict);
                locals.insert(id, local);
                continue;
            }
            match (change.op, bytes, &change.doc) {
                (Op::Put, Some(bytes), Some(doc)) => {
                    match &local {
                        Local::Doc(old) => self
                            .index_manager
                            .remove_index_entries_from_batch(&mut batch, collection, id, old)?,
                        Local::Deleted(_) => journal.stage_no_tomb(&mut batch, id)?,
                        Local::Absent => {}
                    }
                    batch.insert(&docs_partition, id.as_bytes(), &bytes)?;
                    self.index_manager
                        .add_index_entries_to_batch(&mut batch, collection, id, doc)?;
                    effects.push(match local {
                        Local::Doc(old) => Effect::Update(id.to_string(), old, doc.clone()),
                        _ => Effect::Insert(id.to_string(), doc.clone()),
                    });
                    locals.insert(id, Local::Doc(doc.clone()));
                }
                (Op::Delete, _, _) => {
                    if let Local::Doc(old) = local {
                        self.index_manager
                            .remove_index_entries_from_batch(&mut batch, collection, id, &old)?;
                        batch.remove(&docs_partition, id.as_bytes())?;
                        journal.stage_tomb(&mut batch, id, &change.version())?;
                        effects.push(Effect::Delete(id.to_string(), old));
                    }
                    locals.insert(id, Local::Deleted(change.version()));
                }
                // `storable` gave a put its bytes.
                (Op::Put, _, _) => {
                    return Err(AppError::Internal(
                        "replication: a put reached the batch without its document".to_string(),
                    ));
                }
            }
            outcomes.push(Outcome::Applied);
        }

        let checkpoint = match source {
            Source::Unnamed => None,
            Source::Named(name) => match read_to {
                Some(read_to) => {
                    journal.stage_pull(&mut batch, name, read_to, JournalId::NONE)?;
                    staged = true;
                    Some(read_to)
                }
                None => None,
            },
            Source::Read(read) => {
                // A page without a change says that the journal holds none
                // from the place it was read after to its head.
                let read_to = match read_to {
                    Some(read_to) => read_to,
                    None if page_is_empty => read.head.max(read.after),
                    None => read.after,
                };
                if (read_to, read.journal_id) != kept {
                    journal.stage_pull(&mut batch, read.source, read_to, read.journal_id)?;
                    staged = true;
                }
                Some(read_to)
            }
        };
        if staged {
            // One batch: what it brings has to fit, and as much again for the
            // change that is journaled. One that brings nothing (the place
            // the source's journal is read to, a delete) is a change of what
            // is there: an idle source says so with a page without a change.
            if brought > 0 {
                self.check_room_for(2 * brought)?;
            } else {
                self.check_can_change()?;
            }
            journal.commit(self, batch)?;
        } else {
            drop(journal);
        }

        let mut delta = 0i64;
        for effect in &effects {
            match effect {
                Effect::Insert(id, doc) => {
                    delta += 1;
                    self.scan_accelerator.on_insert(collection, id, doc);
                }
                Effect::Update(id, old, doc) => {
                    self.scan_accelerator.on_update(collection, id, old, doc)
                }
                Effect::Delete(id, old) => {
                    delta -= 1;
                    self.scan_accelerator.on_delete(collection, id, old);
                }
            }
        }
        if delta != 0 {
            self.doc_counts.increment(collection, delta);
        }
        // The hooks of a later write of one of these documents come after
        // these.
        drop(write);
        drop(shards);

        // The apply that brought the last change a waiting seal names
        // seals the collection.
        if sealing.is_some()
            && let Err(e) = self.complete_seal(collection)
        {
            tracing::warn!(collection, error = %e, "A seal that waits could not be completed");
        }

        Ok(Applied {
            outcomes,
            stopped,
            checkpoint,
        })
    }
}
