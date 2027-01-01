use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::time::{Duration, interval};
use tracing::{error, warn};

use crate::engine::storage::Storage;
use crate::error::AppError;
use crate::server::AppState;

/// Atomic timestamp of the last TTL cleanup run (unix seconds).
pub static LAST_TTL_RUN: AtomicU64 = AtomicU64::new(0);

/// Run the TTL cleanup loop. Intended to be called from a tokio::spawn.
pub async fn run_ttl_loop(state: Arc<AppState>, interval_secs: u64) {
    let mut tick = interval(Duration::from_secs(interval_secs));
    // Skip the first immediate tick
    tick.tick().await;

    loop {
        tick.tick().await;

        // Config load is a _meta prefix scan and each cleanup is a full
        // collection scan (delete_by_query) — all blocking KV work, so the
        // whole tick body runs on the blocking pool, mirroring the bitmap
        // persist task in main.rs. Only metrics/timestamp bookkeeping stays
        // on the async runtime.
        let st = state.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let configs = match st.storage.get_all_ttl_configs() {
                Ok(c) => c,
                Err(e) => {
                    error!(error = %e, "Failed to load TTL configs");
                    return 0u64;
                }
            };

            let mut total_deleted = 0u64;
            for (collection, _) in &configs {
                total_deleted += run_one_policy(&st.storage, collection);
            }
            total_deleted
        })
        .await;

        let total_deleted = match outcome {
            Ok(n) => n,
            Err(e) => {
                error!(error = %e, "TTL cleanup task panicked");
                0
            }
        };

        if total_deleted > 0 {
            state
                .metrics
                .lifetime_deletes
                .fetch_add(total_deleted, Ordering::Relaxed);
        }

        LAST_TTL_RUN.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            Ordering::Relaxed,
        );
    }
}

/// One policy, one tick: the number of documents removed.
///
/// The policy is read as its turn comes: the sweeps before it can take long,
/// and one that was removed or changed meanwhile deleted documents by what it
/// had been.
///
/// A policy whose collection no longer exists is discarded and logged
/// once. Such a policy is left behind by a drop on a build before the drop
/// removed it, and it used to be logged as an error on every tick, forever.
pub fn run_one_policy(storage: &Storage, collection: &str) -> u64 {
    let swept = match storage.get_ttl(collection) {
        Ok(Some(config)) => storage.run_ttl_cleanup(collection, &config),
        Ok(None) => return 0,
        Err(e) => Err(e),
    };
    match swept {
        Ok(deleted) => deleted,
        Err(AppError::CollectionNotFound(_)) => {
            match storage.discard_ttl(collection) {
                Ok(true) => warn!(
                    collection = collection,
                    "TTL policy dropped: its collection no longer exists"
                ),
                Ok(false) => {}
                Err(e) => error!(
                    collection = collection,
                    error = %e,
                    "TTL policy of a missing collection could not be dropped"
                ),
            }
            0
        }
        Err(e) => {
            error!(
                collection = collection,
                error = %e,
                "TTL cleanup failed for collection"
            );
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ttl::TtlConfig;
    use tempfile::TempDir;

    /// A policy left behind by a drop on an older build is discarded on the
    /// first tick that meets it, instead of failing on every tick.
    #[test]
    fn a_policy_whose_collection_is_gone_is_discarded_on_the_first_tick() {
        let tmp = TempDir::new().unwrap();
        let storage = Storage::open(tmp.path()).unwrap();
        let config = TtlConfig {
            retention_days: 1,
            field: "_created_at".to_string(),
            enabled: true,
        };
        let mut batch = storage.write_batch();
        batch
            .insert(
                &storage.meta,
                b"ttl:ghost",
                &serde_json::to_vec(&config).unwrap(),
            )
            .unwrap();
        storage.commit_batch(batch).unwrap();
        assert_eq!(storage.get_all_ttl_configs().unwrap().len(), 1);

        assert_eq!(run_one_policy(&storage, "ghost"), 0);
        assert!(
            storage.get_all_ttl_configs().unwrap().is_empty(),
            "the stale policy is gone"
        );
        // The next tick has nothing to discard and nothing to fail on.
        assert_eq!(run_one_policy(&storage, "ghost"), 0);
    }

    /// A live collection keeps its policy through a tick that removes
    /// nothing.
    #[test]
    fn a_live_collection_keeps_its_policy() {
        let tmp = TempDir::new().unwrap();
        let storage = Storage::open(tmp.path()).unwrap();
        storage.create_collection("events").unwrap();
        storage.set_ttl("events", 1, "_created_at").unwrap();
        assert_eq!(run_one_policy(&storage, "events"), 0);
        assert_eq!(storage.get_all_ttl_configs().unwrap().len(), 1);
        assert!(!storage.discard_ttl("events").unwrap());
        assert_eq!(storage.get_all_ttl_configs().unwrap().len(), 1);
    }

    /// The sweep goes by the policy as it is when its turn comes, and not by
    /// what the tick read at its start.
    #[test]
    fn a_policy_that_was_removed_or_changed_meanwhile_sweeps_by_what_it_is() {
        let tmp = TempDir::new().unwrap();
        let storage = Storage::open(tmp.path()).unwrap();
        storage.create_collection("events").unwrap();
        let old = (chrono::Utc::now() - chrono::Duration::days(3)).to_rfc3339();
        let doc = serde_json::json!({"_id": "e1", "at": old});
        storage.insert_document("events", doc).unwrap();
        storage.set_ttl("events", 1, "at").unwrap();
        let read_at_the_ticks_start = storage.get_all_ttl_configs().unwrap();
        storage.delete_ttl("events").unwrap();
        for (collection, _) in &read_at_the_ticks_start {
            assert_eq!(run_one_policy(&storage, collection), 0, "removed");
        }
        storage.set_ttl("events", 7, "at").unwrap();
        assert_eq!(run_one_policy(&storage, "events"), 0, "kept for a week");
        storage.set_ttl("events", 1, "at").unwrap();
        assert_eq!(run_one_policy(&storage, "events"), 1);
    }

    /// Nor does a sweep go on by a policy that is changed or removed while it
    /// runs: whoever asked for that was answered, and the documents went all
    /// the same.
    #[test]
    fn a_sweep_ends_where_its_policy_is_changed_or_removed_under_it() {
        let tmp = TempDir::new().unwrap();
        let storage = Storage::open(tmp.path()).unwrap();
        let old = (chrono::Utc::now() - chrono::Duration::days(3)).to_rfc3339();
        type Change = fn(&Storage, &str);
        let changes: [(&str, Change, u64); 4] = [
            ("longer", |s, c| drop(s.set_ttl(c, 7, "at").unwrap()), 0),
            ("removed", |s, c| s.delete_ttl(c).unwrap(), 0),
            (
                "another-field",
                |s, c| drop(s.set_ttl(c, 1, "seen").unwrap()),
                0,
            ),
            ("the-same", |s, c| drop(s.set_ttl(c, 1, "at").unwrap()), 1),
        ];
        for (name, change, swept) in changes {
            storage.create_collection(name).unwrap();
            let doc = serde_json::json!({"_id": "e1", "at": old});
            storage.insert_document(name, doc).unwrap();
            storage.set_ttl(name, 1, "at").unwrap();
            storage.write_begins.until(
                || assert_eq!(run_one_policy(&storage, name), swept, "{name}"),
                || change(&storage, name),
            );
            let left = storage.collection_doc_count(name).unwrap();
            assert_eq!(left, 1 - swept, "{name}");
        }
    }

    /// A drop that fails gives its collection back, and the policy with it:
    /// while it was under way the policy read as one without a collection,
    /// and was discarded.
    #[test]
    fn a_policy_is_not_discarded_while_its_collection_is_being_dropped() {
        let tmp = TempDir::new().unwrap();
        let storage = Storage::open(tmp.path()).unwrap();
        storage.create_collection("events").unwrap();
        storage.set_ttl("events", 1, "at").unwrap();
        std::thread::scope(|scope| {
            // As a drop has it until its commit.
            let alone = storage.changing_collections.lock();
            storage.dropping.write().insert("events".to_string());
            storage.collections.write().remove("events");
            let swept = scope.spawn(|| run_one_policy(&storage, "events"));
            let until = std::time::Instant::now() + Duration::from_millis(50);
            while !swept.is_finished() && std::time::Instant::now() < until {
                std::thread::yield_now();
            }
            // The commit failed.
            storage.dropping.write().remove("events");
            drop(alone);
            assert_eq!(swept.join().unwrap(), 0);
        });
        assert!(storage.get_ttl("events").unwrap().is_some());
    }
}
