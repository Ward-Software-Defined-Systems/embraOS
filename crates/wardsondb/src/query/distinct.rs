use std::collections::HashSet;
use std::ops::ControlFlow;

use serde_json::Value;

use crate::engine::backend::StorageBackend;
use crate::engine::storage::Storage;
use crate::error::AppError;
use crate::index::secondary::{decode_sortable_bytes, plain_value};

use super::filter::{FilterNode, resolve_json_path};

pub struct DistinctResult {
    pub values: Vec<Value>,
    pub count: usize,
    pub truncated: bool,
    pub docs_scanned: u64,
    pub index_used: Option<String>,
}

pub fn execute_distinct(
    storage: &Storage,
    collection: &str,
    field: &str,
    filter: Option<&FilterNode>,
    limit: usize,
) -> Result<DistinctResult, AppError> {
    // Uniform 404 contract regardless of which path serves the distinct (F3).
    storage.ensure_collection_exists(collection)?;

    // If no filter, try index-only scan on the distinct field
    if filter.is_none()
        && let Some(result) = try_index_only_distinct(storage, collection, field, limit)?
    {
        return Ok(result);
    }

    // Fall back to a streamed full scan; stops as soon as `limit` distinct
    // values are in hand, so docs_scanned reports the documents actually
    // visited (previously always the whole collection).
    let mut unique_keys: HashSet<String> = HashSet::new();
    let mut values: Vec<Value> = Vec::new();
    let mut truncated = false;
    let mut docs_scanned = 0u64;

    storage.for_each_document(collection, &mut |doc| {
        docs_scanned += 1;
        if let Some(f) = filter
            && !f.matches(&doc)
        {
            return ControlFlow::Continue(());
        }
        if let Some(val) = resolve_json_path(&doc, field).map(plain_value) {
            let key = serde_json::to_string(&val).unwrap_or_default();
            if unique_keys.insert(key) {
                values.push(val);
                if values.len() >= limit {
                    truncated = true;
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    })?;

    let count = values.len();
    Ok(DistinctResult {
        values,
        count,
        truncated,
        docs_scanned,
        index_used: None,
    })
}

/// Try to get distinct values directly from an index without loading documents.
fn try_index_only_distinct(
    storage: &Storage,
    collection: &str,
    field: &str,
    limit: usize,
) -> Result<Option<DistinctResult>, AppError> {
    let withdrawn = storage.index_manager.withdrawals();
    let (def, partition) = match storage.index_manager.get_index_for_field(collection, field) {
        Some(pair) => pair,
        None => return Ok(None),
    };

    // Only works for single-field indexes (not compound)
    if def.is_compound() {
        return Ok(None);
    }

    let mut unique_keys: HashSet<Vec<u8>> = HashSet::new();
    let mut values: Vec<Value> = Vec::new();
    let mut truncated = false;

    // Streamed: repeated values cost nothing (borrowed-key contains check —
    // only first-seen values are copied), and the scan breaks at `limit`
    // instead of buffering the whole index.
    let mut seen = 0u64;
    let mut scan_err: Option<AppError> = None;
    let mut undecided = false;
    storage.engine.scan_full(&partition, &mut |key, _| {
        if let Err(e) = super::cancel::checkpoint(&mut seen) {
            scan_err = Some(e);
            return ControlFlow::Break(());
        }
        // Key format: {value_bytes}\x00{doc_id}
        if let Some(sep_pos) = key.iter().rposition(|&b| b == 0x00) {
            let value_part = &key[..sep_pos];
            if !unique_keys.contains(value_part) {
                unique_keys.insert(value_part.to_vec());
                // Decode the value from sortable bytes
                let Some(val) = decode_sortable_bytes(value_part) else {
                    undecided = true;
                    return ControlFlow::Break(());
                };
                // `-0.0` has an entry of its own, right before `0`'s.
                if values.last() == Some(&val) {
                    return ControlFlow::Continue(());
                }
                values.push(val);
                if values.len() >= limit {
                    truncated = true;
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    })?;
    if let Some(e) = scan_err {
        return Err(e);
    }
    // A value the index cannot tell from its neighbour, or an index that was
    // dropped meanwhile and may have been emptied: the documents.
    if undecided || storage.index_manager.withdrawals() != withdrawn {
        return Ok(None);
    }

    let count = values.len();
    Ok(Some(DistinctResult {
        values,
        count,
        truncated,
        docs_scanned: 0,
        index_used: Some(def.name.clone()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::storage::MemoryConfig;
    use serde_json::json;

    /// The distinct values of a field are the same by its index as by the
    /// documents: `3` and `3.0` are one, an integer; and where the index
    /// cannot tell two integers apart the documents are read.
    #[test]
    fn distinct_values_are_the_same_whoever_answers() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        let big = 9_007_199_254_740_993_u64;
        for doc in [
            json!({"n": 3, "big": big}),
            json!({"n": 3.0, "big": big + 1}),
            json!({"n": "3", "big": 7}),
            json!({"big": 7.0, "zero": 0}),
            json!({"big": 7, "zero": -0.0}),
        ] {
            storage.insert_document("c", doc).unwrap();
        }
        let ask = |field| {
            let mut found = execute_distinct(&storage, "c", field, None, 100).unwrap();
            found.values.sort_by_key(|value| value.to_string());
            (json!(found.values), found.index_used)
        };
        let (n, bigs) = (json!(["3", 3]), json!([7, big, big + 1]));
        let bigs = {
            let mut sorted = bigs.as_array().unwrap().clone();
            sorted.sort_by_key(|value| value.to_string());
            json!(sorted)
        };
        assert_eq!(
            (ask("n"), ask("big")),
            ((n.clone(), None), (bigs.clone(), None))
        );
        assert_eq!(ask("zero"), (json!([0]), None));
        for field in ["n", "big", "zero"] {
            let name = format!("by_{field}");
            storage
                .create_index("c", &name, &[field.to_string()])
                .unwrap();
        }
        assert_eq!(ask("n"), (n, Some("by_n".to_string())));
        assert_eq!(ask("big"), (bigs, None));
        assert_eq!(ask("zero"), (json!([0]), Some("by_zero".to_string())));
    }
}
