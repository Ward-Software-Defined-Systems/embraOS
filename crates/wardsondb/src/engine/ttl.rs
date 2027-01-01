use serde::{Deserialize, Serialize};
use tracing::info;

use crate::engine::backend::StorageBackend;
use crate::error::AppError;
use crate::query::filter::parse_filter;

use super::storage::Storage;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TtlConfig {
    pub retention_days: u64,
    pub field: String,
    pub enabled: bool,
}

impl Storage {
    /// Give a collection its policy. It holds from here on: a sweep that is
    /// under way by the one before ends at its next chunk.
    pub fn set_ttl(
        &self,
        collection: &str,
        retention_days: u64,
        field: &str,
    ) -> Result<TtlConfig, AppError> {
        self.check_not_poisoned()?;
        // Neither an enabling nor a drop comes between the look and the
        // commit.
        let _alone = self.changing_collections.lock();
        self.ensure_collection_exists(collection)?;
        // A TTL sweep deletes by itself, on every replica at its own time:
        // a replicated collection's deletes are changes, written once.
        if self.replication.get(collection).is_some() {
            return Err(AppError::InvalidReplication(format!(
                "collection '{collection}' is replicated: it takes no TTL policy"
            )));
        }

        let config = TtlConfig {
            retention_days,
            field: field.to_string(),
            enabled: true,
        };

        let meta_key = format!("ttl:{collection}");
        let bytes = serde_json::to_vec(&config)?;
        let mut batch = self.write_batch();
        batch.insert(&self.meta, meta_key.as_bytes(), &bytes)?;
        let _sweeps_wait = self.between_writes();
        self.commit_batch(batch)?;

        Ok(config)
    }

    pub fn get_ttl(&self, collection: &str) -> Result<Option<TtlConfig>, AppError> {
        self.ensure_collection_exists(collection)?;
        let meta_key = format!("ttl:{collection}");
        match self.engine.get(&self.meta, meta_key.as_bytes())? {
            Some(bytes) => {
                let config: TtlConfig = serde_json::from_slice(&bytes)?;
                Ok(Some(config))
            }
            None => Ok(None),
        }
    }

    /// Take a collection's policy away: nothing goes by it from here on, a
    /// sweep that is under way among it.
    pub fn delete_ttl(&self, collection: &str) -> Result<(), AppError> {
        self.check_not_poisoned()?;
        self.ensure_collection_exists(collection)?;
        let meta_key = format!("ttl:{collection}");
        let mut batch = self.write_batch();
        batch.remove(&self.meta, meta_key.as_bytes())?;
        let _sweeps_wait = self.between_writes();
        self.commit_batch(batch)?;
        Ok(())
    }

    /// Remove a policy whose collection no longer exists, and say whether
    /// there was one. `delete_ttl` is the API route and requires the
    /// collection; this is for the TTL worker, which meets such a policy when
    /// a drop on an older build left it behind. A collection that is being
    /// dropped is no more for whoever asks, and is there again with its
    /// policy where the drop fails: that end is waited for.
    pub fn discard_ttl(&self, collection: &str) -> Result<bool, AppError> {
        self.check_not_poisoned()?;
        let _alone = self.changing_collections.lock();
        let meta_key = format!("ttl:{collection}");
        if self.collection_exists(collection)?
            || self.engine.get(&self.meta, meta_key.as_bytes())?.is_none()
        {
            return Ok(false);
        }
        let mut batch = self.write_batch();
        batch.remove(&self.meta, meta_key.as_bytes())?;
        self.commit_batch(batch)?;
        Ok(true)
    }

    pub fn get_all_ttl_configs(&self) -> Result<Vec<(String, TtlConfig)>, AppError> {
        let mut results = Vec::new();
        let mut item_err: Option<AppError> = None;
        self.engine
            .scan_prefix(&self.meta, b"ttl:", &mut |key, value| {
                let key_str = match std::str::from_utf8(key) {
                    Ok(s) => s,
                    Err(e) => {
                        item_err = Some(AppError::Internal(format!("Invalid key: {e}")));
                        return std::ops::ControlFlow::Break(());
                    }
                };
                let collection = key_str.strip_prefix("ttl:").unwrap_or(key_str).to_string();
                match serde_json::from_slice::<TtlConfig>(value) {
                    Ok(config) => {
                        results.push((collection, config));
                        std::ops::ControlFlow::Continue(())
                    }
                    Err(e) => {
                        // A stored policy that does not parse is the
                        // server's fault, not the request's: 500, not the
                        // 400 the serde conversion would give.
                        item_err = Some(AppError::Internal(format!(
                            "TTL policy for '{collection}' does not parse: {e}"
                        )));
                        std::ops::ControlFlow::Break(())
                    }
                }
            })?;
        if let Some(e) = item_err {
            return Err(e);
        }
        Ok(results)
    }

    /// Delete what `config` says is past its time, for as long as that is the
    /// collection's policy.
    pub fn run_ttl_cleanup(&self, collection: &str, config: &TtlConfig) -> Result<u64, AppError> {
        if !config.enabled {
            return Ok(0);
        }

        let cutoff = chrono::Utc::now() - chrono::Duration::days(config.retention_days as i64);
        let cutoff_str = cutoff.to_rfc3339();

        let filter_json = serde_json::json!({
            &config.field: {"$lt": cutoff_str}
        });
        let filter = parse_filter(&filter_json)?;

        let deleted = self.delete_while(collection, &filter, || {
            Ok(self.get_ttl(collection)?.as_ref() == Some(config))
        })?;
        if deleted > 0 {
            info!(
                collection = collection,
                deleted = deleted,
                field = %config.field,
                retention_days = config.retention_days,
                "TTL cleanup completed"
            );
        }
        Ok(deleted)
    }
}
