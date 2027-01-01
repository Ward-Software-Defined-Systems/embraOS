use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::error::WardsonDbError;

/// One segment of a WardSONDB URL. A `Fixed` segment is the route's own
/// word (`docs`, `query`, `_delete_by_query`, `ttl`, `indexes`, `_bulk`,
/// `aggregate`) and is never checked. A `Collection` or an `Id` is the
/// caller's name and is checked by [`segment_ok`] before it is placed in a
/// URL: reqwest parses the URL with the `url` crate, which removes `..` and
/// `%2e%2e` segments, reads `\` as `/`, and starts a query at `?` and a
/// fragment at `#`, so an id such as `../../soul.invariant/docs/soul`
/// would otherwise reach another collection's document.
#[derive(Debug, Clone, Copy)]
pub enum Segment<'a> {
    Fixed(&'static str),
    Collection(&'a str),
    Id(&'a str),
}

/// The longest name the server stores (`engine/document.rs`).
const SEGMENT_MAX_BYTES: usize = 512;

/// The name grammar: what can stand in a URL path as itself. Unicode
/// letters pass (identity slugs are lowercased Unicode); `/ \ ? # %`,
/// whitespace, control characters, `.` and `..` do not; a collection has no
/// leading `_`, the server's own rule for its reserved routes.
pub fn segment_ok(seg: Segment<'_>) -> Result<()> {
    let (kind, s) = match seg {
        Segment::Fixed(_) => return Ok(()),
        Segment::Collection(s) => ("collection", s),
        Segment::Id(s) => ("document id", s),
    };
    let why = if s.is_empty() {
        Some("it is empty")
    } else if s.len() > SEGMENT_MAX_BYTES {
        Some("it is longer than 512 bytes")
    } else if s == "." || s == ".." {
        Some("it is a dot segment")
    } else if s.chars().any(|c| matches!(c, '/' | '\\' | '?' | '#' | '%')) {
        Some("it contains one of / \\ ? # %")
    } else if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Some("it contains whitespace or a control character")
    } else if kind == "collection" && s.starts_with('_') {
        Some("a collection name cannot start with '_'")
    } else {
        None
    };
    match why {
        None => Ok(()),
        Some(why) => Err(WardsonDbError::InvalidName(format!("{kind} '{s}' is not a valid name: {why}")).into()),
    }
}

/// Recency window for memory search/scan fetches (FIX-2/3/4/6).
///
/// Every windowed fetch over the memory collections goes through
/// `fetch_recent`/`fetch_recent_with_fields` with this limit so the window
/// covers the *most recent* documents (WardSONDB's server default is
/// `limit: 100` in UUIDv7 key order — oldest first — which froze search
/// over the oldest ~100 docs once collections grew past it). `system_status`
/// compares live collection counts against this same constant and raises
/// SEARCH_WINDOW_SATURATED when a collection outgrows it.
pub const MEMORY_FETCH_WINDOW: usize = 10_000;

/// The first read of the collections a tool owns outright — tasks, plans,
/// drafts, definitions, crons, Guardian tools, the migration ledger
/// (`fetch_collection`). They are small by nature, but "small" is not a
/// limit: asked with an empty body the server answers with its default
/// window, the first 100 documents in key order, and the 101st task was
/// invisible to the tool that created it.
pub const TOOL_COLLECTION_WINDOW: usize = 1_000;

/// The most documents the database answers a query with: it cuts a larger
/// `limit` to this without a word (its `--max-query-limit`, which embrad
/// leaves at the default).
const MOST_A_QUERY_GIVES: usize = 100_000;

/// Body for reading the ONE document of a single-document collection
/// (soul, identity, operator profile, config, a session's meta / history /
/// summary): explicit limit, oldest first, so the first document returned
/// is deterministically the canonical one.
pub(crate) fn first_doc_query_body() -> serde_json::Value {
    serde_json::json!({ "limit": 10, "sort": [{"_created_at": "asc"}] })
}

/// Body for a most-recent-first windowed fetch. Sort keys are one-per-array-
/// element (WardSONDB refuses an object with two); `_id` (UUIDv7) breaks sub-second `_created_at`
/// ties so the window edge is a total order.
pub(crate) fn recent_query_body(limit: usize, fields: Option<&[&str]>) -> serde_json::Value {
    let mut body = serde_json::json!({
        "sort": [{"_created_at": "desc"}, {"_id": "desc"}],
        "limit": limit,
    });
    if let Some(fields) = fields {
        body["fields"] = serde_json::json!(fields);
    }
    body
}

/// A window is saturated when it came back full — results past the limit
/// were silently pruned. Callers log this loudly; silent truncation is the
/// defect class the windowed helpers exist to eliminate.
pub(crate) fn window_saturated(returned: usize, limit: usize) -> bool {
    limit > 0 && returned >= limit
}

/// Body for a `count_only` query, optionally filtered. Counts are computed
/// server-side over ALL matching documents — no window, no limit needed.
pub(crate) fn count_query_body(filter: Option<&serde_json::Value>) -> serde_json::Value {
    match filter {
        Some(f) => serde_json::json!({"count_only": true, "filter": f}),
        None => serde_json::json!({"count_only": true}),
    }
}

/// Slow-query observability thresholds. WardSONDB reports per-query cost in
/// the response envelope's `meta` (`duration_ms`, `docs_scanned`,
/// `index_used`); a query at/over `SLOW_QUERY_MS` server-side, or one that
/// scanned `SLOW_QUERY_SCAN_RATIO`× more docs than it returned (floor keeps
/// tiny-collection ratio noise out), warns loudly. An unindexed filter shape
/// on a hot path is the defect class that put 5–8 min knowledge_query
/// latencies into production at 99k edges (`$or` → full scan, 2026-07-04).
const SLOW_QUERY_MS: f64 = 100.0;
const SLOW_QUERY_SCAN_FLOOR: u64 = 1_000;
const SLOW_QUERY_SCAN_RATIO: u64 = 10;

/// Why a query is considered slow, if it is. Pure — unit-tested; `None`
/// when meta fields are absent (older server builds omit them).
pub(crate) fn slow_query_reason(
    duration_ms: Option<f64>,
    docs_scanned: Option<u64>,
    returned: usize,
) -> Option<&'static str> {
    if duration_ms.is_some_and(|d| d >= SLOW_QUERY_MS) {
        return Some("duration");
    }
    if docs_scanned.is_some_and(|s| {
        s >= SLOW_QUERY_SCAN_FLOOR && s >= SLOW_QUERY_SCAN_RATIO * (returned.max(1) as u64)
    }) {
        return Some("scan_ratio");
    }
    None
}

/// Warn (target `wardsondb::slowquery`) when the server-reported query cost
/// crosses `slow_query_reason`'s thresholds. Deliberate maintenance
/// full-scans (orphan sweep / dump pages) will trip this — that is honest
/// observability, not noise ("every window is observable").
fn maybe_warn_slow_query(collection: &str, meta: &serde_json::Value, returned: usize) {
    let duration_ms = meta.get("duration_ms").and_then(|v| v.as_f64());
    let docs_scanned = meta.get("docs_scanned").and_then(|v| v.as_u64());
    let Some(reason) = slow_query_reason(duration_ms, docs_scanned, returned) else {
        return;
    };
    tracing::warn!(
        target: "wardsondb::slowquery",
        collection,
        duration_ms = duration_ms.unwrap_or(0.0),
        docs_scanned = docs_scanned.unwrap_or(0),
        returned,
        index_used = meta.get("index_used").and_then(|v| v.as_str()).unwrap_or("none"),
        scan_strategy = meta.get("scan_strategy").and_then(|v| v.as_str()).unwrap_or(""),
        reason,
        "slow WardSONDB query — unindexed filter shape on a hot path?"
    );
}

#[derive(Clone)]
pub struct WardsonDbClient {
    base_url: String,
    http_client: reqwest::Client,
}

#[derive(Debug, Deserialize)]
struct WardsonEnvelope<T> {
    #[allow(dead_code)]
    ok: bool,
    data: T,
    #[serde(default)]
    meta: serde_json::Value,
}

/// The server's answer to [`WardsonDbClient::distinct`].
#[derive(Deserialize)]
struct Distinct {
    values: Vec<serde_json::Value>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
struct CollectionInfo {
    name: String,
    #[serde(default)]
    doc_count: u64,
}

#[derive(Debug, Serialize)]
struct CreateCollectionRequest {
    name: String,
}

#[derive(Debug, Deserialize)]
struct HealthData {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    write_pressure: Option<String>,
    #[serde(default)]
    warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HealthDetail {
    pub up: bool,
    pub status: String,
    pub write_pressure: Option<String>,
    pub warning: Option<String>,
}

/// How long a connection to the database may take to open. The database is
/// a loopback service; a connect that takes longer is a server that is not
/// accepting (#61).
const DB_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a response may stay silent before the request fails: the
/// longest measured query is a maintenance scan of 5 to 8 minutes over
/// 99k edges, and the server answers it in one body at the end, so the
/// idle ceiling is above that. It is not a total timeout; a wedged server
/// is an error after it, not a hang for the life of the process.
const DB_READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// The response when it is a success, else the `Api` error with its status
/// and body: the one status handler of the client (#39).
async fn ensure_ok(resp: reqwest::Response) -> Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Err(WardsonDbError::of(status, body).into())
}

/// `ensure_ok` for an idempotent call: a status in `accepted` (the 404 of
/// a delete, the 409 of a create) is `None`, a success `Some`, the rest the
/// `Api` error.
async fn ensure_ok_or(resp: reqwest::Response, accepted: &[u16]) -> Result<Option<reqwest::Response>> {
    if accepted.contains(&resp.status().as_u16()) {
        return Ok(None);
    }
    ensure_ok(resp).await.map(Some)
}

impl WardsonDbClient {
    /// Create a client from a full URL (Phase 1: embrad passes --wardsondb-url)
    pub fn from_url(url: &str) -> Self {
        Self {
            base_url: url.trim_end_matches('/').to_string(),
            // A loopback API that redirects is a fault: no redirect is
            // followed (`crate::net` has the policy of the other clients).
            http_client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(DB_CONNECT_TIMEOUT)
                .read_timeout(DB_READ_IDLE_TIMEOUT)
                .build()
                .expect("a reqwest client with no redirects builds"),
        }
    }

    /// The client for `url`: over TLS ([`secured`](Self::secured)) for an
    /// `https://` URL, the OS's, and over plain HTTP for any other, a
    /// development run's.
    pub fn for_url(url: &str, ca: &std::path::Path, api_key: &std::path::Path) -> std::result::Result<Self, String> {
        if url.starts_with("https://") { Self::secured(url, ca, api_key) } else { Ok(Self::from_url(url)) }
    }

    /// The OS's client: the database at its own name under `localhost`
    /// (the URL's), resolved to loopback, over TLS verified under the
    /// machine's CA (`ca`) alone, with the database's key (`api_key`, the
    /// file embrad writes) on every request; no redirect is followed. A CA
    /// or a key that cannot be read is said, and no client is made.
    pub fn secured(url: &str, ca: &std::path::Path, api_key: &std::path::Path) -> std::result::Result<Self, String> {
        let authority = embra_common::tls::Authority::from_file(ca).map_err(|e| e.to_string())?;
        let key = embra_common::tls::read_token(api_key).ok_or_else(|| format!("the database's key could not be read at {}", api_key.display()))?;
        let http_client = embra_common::tls::database_client(&authority, embra_common::tls::DATABASE_ADDRESS.ip(), Some(&key))
            .map_err(|e| e.to_string())?
            .connect_timeout(DB_CONNECT_TIMEOUT)
            .read_timeout(DB_READ_IDLE_TIMEOUT)
            .build()
            .map_err(|e| format!("the database's client does not build ({e})"))?;
        Ok(Self { base_url: url.trim_end_matches('/').to_string(), http_client })
    }

    /// The URL of a route: every caller's name checked by [`segment_ok`]
    /// before it is joined, so a request is never built from a name the
    /// `url` crate would rewrite.
    fn url(&self, segments: &[Segment<'_>]) -> Result<String> {
        let mut out = self.base_url.clone();
        for seg in segments {
            segment_ok(*seg)?;
            let s = match seg {
                Segment::Fixed(s) => *s,
                Segment::Collection(s) | Segment::Id(s) => *s,
            };
            out.push('/');
            out.push_str(s);
        }
        Ok(out)
    }

    pub async fn health(&self) -> Result<bool> {
        let resp = self
            .http_client
            .get(format!("{}/_health", self.base_url))
            .send()
            .await;
        match resp {
            Ok(r) => Ok(r.status().is_success()),
            Err(_) => Ok(false),
        }
    }

    pub async fn list_collections(&self) -> Result<Vec<String>> {
        Ok(self.fetch_collections().await?.into_iter().map(|c| c.name).collect())
    }

    /// Every collection with its document count, from `GET /_collections`.
    /// The activity feed's sampler reads it; no query body is involved.
    pub async fn list_collections_with_counts(&self) -> Result<Vec<(String, u64)>> {
        Ok(self
            .fetch_collections()
            .await?
            .into_iter()
            .map(|c| (c.name, c.doc_count))
            .collect())
    }

    async fn fetch_collections(&self) -> Result<Vec<CollectionInfo>> {
        let resp = self
            .http_client
            .get(format!("{}/_collections", self.base_url))
            .send()
            .await?;
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<Vec<CollectionInfo>> = resp.json().await?;
        Ok(envelope.data)
    }

    pub async fn create_collection(&self, name: &str) -> Result<()> {
        segment_ok(Segment::Collection(name))?;
        let resp = self
            .http_client
            .post(format!("{}/_collections", self.base_url))
            .json(&CreateCollectionRequest {
                name: name.to_string(),
            })
            .send()
            .await?;
        ensure_ok(resp).await?;
        Ok(())
    }

    /// Whether a collection exists: a 2xx is yes, a 404 is no. Any other
    /// answer is an error, never an absence: a caller that creates on
    /// "absent" or gates on "sealed" must not read a failing server as an
    /// empty one (the replicant check fails closed on it).
    pub async fn collection_exists(&self, name: &str) -> Result<bool> {
        let resp = self
            .http_client
            .get(self.url(&[Segment::Collection(name)])?)
            .send()
            .await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(true);
        }
        if status.as_u16() == 404 {
            return Ok(false);
        }
        let body = resp.text().await.unwrap_or_default();
        Err(WardsonDbError::of(status.as_u16(), body).into())
    }

    /// Drop an entire collection (docs, indexes, and registry entry).
    /// 404 is idempotent success — the ghost-sweep caller retries partially
    /// swept sessions, and a lazily-created `sessions.{name}.summary` may
    /// never have existed at all. Destructive and unrecoverable server-side;
    /// the only sanctioned caller is the boot-time reaped-session sweep
    /// (`migrations::sweep_reaped_sessions`).
    pub async fn drop_collection(&self, name: &str) -> Result<()> {
        let resp = self
            .http_client
            .delete(self.url(&[Segment::Collection(name)])?)
            .send()
            .await?;
        ensure_ok_or(resp, &[404]).await?;
        Ok(())
    }

    pub async fn write(
        &self,
        collection: &str,
        doc: &serde_json::Value,
    ) -> Result<String> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .post(self.url(&[Segment::Collection(collection), Segment::Fixed("docs")])?)
            .json(doc)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Write, started);
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<serde_json::Value> = resp.json().await?;
        let id = envelope.data
            .get("_id")
            .or_else(|| envelope.data.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        Ok(id)
    }

    pub async fn read(
        &self,
        collection: &str,
        id: &str,
    ) -> Result<serde_json::Value> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .get(self.url(&[Segment::Collection(collection), Segment::Fixed("docs"), Segment::Id(id)])?)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Read, started);
        if resp.status().as_u16() == 404 {
            return Err(WardsonDbError::DocumentNotFound {
                collection: collection.into(),
                id: id.into(),
            }
            .into());
        }
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<serde_json::Value> = resp.json().await?;
        Ok(envelope.data)
    }

    pub async fn query(
        &self,
        collection: &str,
        query: &serde_json::Value,
    ) -> Result<Vec<serde_json::Value>> {
        Ok(self.query_with_meta(collection, query).await?.0)
    }

    /// `query` that also returns the response envelope's `meta` object.
    /// Callers that page with `meta.next_cursor` (the maintenance scans)
    /// need it; everything else should keep using `query()`. Same status
    /// handling and slow-query warn.
    pub async fn query_with_meta(
        &self,
        collection: &str,
        query: &serde_json::Value,
    ) -> Result<(Vec<serde_json::Value>, serde_json::Value)> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .post(self.url(&[Segment::Collection(collection), Segment::Fixed("query")])?)
            .json(query)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Query, started);
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<Vec<serde_json::Value>> = resp.json().await?;
        maybe_warn_slow_query(collection, &envelope.meta, envelope.data.len());
        Ok((envelope.data, envelope.meta))
    }

    /// Fetch up to `limit` most-recent documents (sorted `_created_at desc,
    /// _id desc`). Logs a saturation warning when the window fills, so
    /// silent truncation can never recur (FIX-1).
    pub async fn fetch_recent(
        &self,
        collection: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        self.fetch_recent_with_fields(collection, limit, None).await
    }

    /// `fetch_recent` with an optional server-side projection (`fields`).
    pub async fn fetch_recent_with_fields(
        &self,
        collection: &str,
        limit: usize,
        fields: Option<&[&str]>,
    ) -> Result<Vec<serde_json::Value>> {
        let body = recent_query_body(limit, fields);
        let docs = self.query(collection, &body).await?;
        if window_saturated(docs.len(), limit) {
            tracing::warn!(
                target: "wardsondb::window",
                collection,
                limit,
                "fetch_recent window saturated — results may be incomplete; raise limit or page"
            );
        }
        Ok(docs)
    }

    /// Every document of a collection a tool owns, in creation order — the
    /// order an empty query body returned them in, without its silent limit
    /// of 100. A collection that fills `TOOL_COLLECTION_WINDOW` is read
    /// again, as far as the database gives it: what lay behind the window
    /// was not there for the tool that had written it, and an older draft or
    /// definition was saved a second time.
    pub async fn fetch_collection(&self, collection: &str) -> Result<Vec<serde_json::Value>> {
        let mut docs = self.query(collection, &recent_query_body(TOOL_COLLECTION_WINDOW, None)).await?;
        if window_saturated(docs.len(), TOOL_COLLECTION_WINDOW) {
            docs = self.fetch_recent(collection, MOST_A_QUERY_GIVES).await?;
        }
        docs.reverse();
        Ok(docs)
    }

    /// Authoritative document count for a collection via `count_only`
    /// (FIX-6). Uses `query_with_options` because the count response's
    /// `data` is an object (`{"count": N}`), not the array `query()`
    /// expects.
    pub async fn count(&self, collection: &str) -> Result<u64> {
        self.count_with_body(collection, count_query_body(None)).await
    }

    /// `count` with a server-side filter — exact matched-document counts at
    /// any scale (windowless maintenance stats ride this).
    pub async fn count_filtered(
        &self,
        collection: &str,
        filter: &serde_json::Value,
    ) -> Result<u64> {
        self.count_with_body(collection, count_query_body(Some(filter))).await
    }

    async fn count_with_body(
        &self,
        collection: &str,
        body: serde_json::Value,
    ) -> Result<u64> {
        let data = self.query_with_options(collection, &body).await?;
        data.get("count").and_then(|v| v.as_u64()).ok_or_else(|| {
            anyhow::anyhow!(
                "count_only response for '{}' missing numeric count",
                collection
            )
        })
    }

    pub async fn update(
        &self,
        collection: &str,
        id: &str,
        doc: &serde_json::Value,
    ) -> Result<()> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .put(self.url(&[Segment::Collection(collection), Segment::Fixed("docs"), Segment::Id(id)])?)
            .json(doc)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Write, started);
        ensure_ok(resp).await?;
        Ok(())
    }

    pub async fn delete(&self, collection: &str, id: &str) -> Result<()> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .delete(self.url(&[Segment::Collection(collection), Segment::Fixed("docs"), Segment::Id(id)])?)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Delete, started);
        ensure_ok(resp).await?;
        Ok(())
    }

    pub async fn stats(&self) -> Result<serde_json::Value> {
        let resp = self
            .http_client
            .get(format!("{}/_stats", self.base_url))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(serde_json::json!({"error": "unavailable"}));
        }
        let envelope: WardsonEnvelope<serde_json::Value> = resp.json().await?;
        Ok(envelope.data)
    }

    pub async fn health_detailed(&self) -> Result<HealthDetail> {
        let resp = self
            .http_client
            .get(format!("{}/_health", self.base_url))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => {
                let envelope: WardsonEnvelope<HealthData> = r.json().await?;
                Ok(HealthDetail {
                    up: true,
                    status: envelope.data.status.unwrap_or_else(|| "healthy".into()),
                    write_pressure: envelope.data.write_pressure,
                    warning: envelope.data.warning,
                })
            }
            Ok(_) => Ok(HealthDetail {
                up: false,
                status: "unreachable".into(),
                write_pressure: None,
                warning: None,
            }),
            Err(_) => Ok(HealthDetail {
                up: false,
                status: "unreachable".into(),
                write_pressure: None,
                warning: None,
            }),
        }
    }

    pub async fn patch_document(
        &self,
        collection: &str,
        id: &str,
        patch: &serde_json::Value,
    ) -> Result<()> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .patch(self.url(&[Segment::Collection(collection), Segment::Fixed("docs"), Segment::Id(id)])?)
            .json(patch)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Write, started);
        ensure_ok(resp).await?;
        Ok(())
    }

    /// Delete every document the filter matches; returns how many.
    ///
    /// The filter is the whole condition, so an empty one matches the whole
    /// collection. Migration v8 is the one caller that passes it, to clear a
    /// diagnostic collection. The cascades that pass `$or` are cold paths:
    /// the server answers that shape with a full scan, and it never goes
    /// into a `query()` on a hot path.
    pub async fn delete_by_query(
        &self,
        collection: &str,
        filter: &serde_json::Value,
    ) -> Result<u64> {
        let started = std::time::Instant::now();
        let url = self.url(&[Segment::Collection(collection), Segment::Fixed("docs"), Segment::Fixed("_delete_by_query")])?;
        let body = serde_json::json!({"filter": filter});
        let resp = self
            .http_client
            .post(&url)
            .json(&body)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Delete, started);
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<serde_json::Value> = resp.json().await?;
        Ok(envelope
            .data
            .get("deleted")
            .and_then(|v| v.as_u64())
            .unwrap_or(0))
    }

    pub async fn set_ttl(
        &self,
        collection: &str,
        retention_days: u64,
        field: &str,
    ) -> Result<()> {
        let url = self.url(&[Segment::Collection(collection), Segment::Fixed("ttl")])?;
        let body = serde_json::json!({"retention_days": retention_days, "field": field});
        let resp = self
            .http_client
            .put(&url)
            .json(&body)
            .send()
            .await?;
        ensure_ok(resp).await?;
        Ok(())
    }

    /// Remove a collection's TTL policy. 404 is success: the policy, or the
    /// collection, is already gone. The reaped-session sweep calls this
    /// BEFORE `drop_collection`: the server keeps a dropped collection's
    /// policy and refuses this route once the collection is gone, and its
    /// TTL worker then logs an error for the ghost on every tick, forever
    /// (Embra#15).
    pub async fn delete_ttl(&self, collection: &str) -> Result<()> {
        let resp = self
            .http_client
            .delete(self.url(&[Segment::Collection(collection), Segment::Fixed("ttl")])?)
            .send()
            .await?;
        ensure_ok_or(resp, &[404]).await?;
        Ok(())
    }

    pub async fn query_with_options(
        &self,
        collection: &str,
        query_body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .post(self.url(&[Segment::Collection(collection), Segment::Fixed("query")])?)
            .json(query_body)
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Query, started);
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<serde_json::Value> = resp.json().await?;
        let returned = envelope.data.as_array().map(|a| a.len()).unwrap_or(1);
        maybe_warn_slow_query(collection, &envelope.meta, returned);
        Ok(envelope.data)
    }

    /// Create an index on a collection. Body shape:
    ///   single-field:  {"name": "...", "field": "..."}
    ///   compound:      {"name": "...", "fields": ["a", "b"]}
    /// Returns Ok(()) on both 2xx and 409 INDEX_EXISTS (idempotent).
    pub async fn create_index(
        &self,
        collection: &str,
        body: &serde_json::Value,
    ) -> Result<()> {
        let resp = self
            .http_client
            .post(self.url(&[Segment::Collection(collection), Segment::Fixed("indexes")])?)
            .json(body)
            .send()
            .await?;
        ensure_ok_or(resp, &[409]).await?;
        Ok(())
    }

    /// Bulk insert documents (max 10,000 per request). Partial-success semantics:
    /// invalid documents are skipped with per-document errors.
    /// Returns the count of successfully inserted documents.
    pub async fn bulk_write(
        &self,
        collection: &str,
        documents: &[serde_json::Value],
    ) -> Result<u64> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .post(self.url(&[Segment::Collection(collection), Segment::Fixed("docs"), Segment::Fixed("_bulk")])?)
            .json(&serde_json::json!({ "documents": documents }))
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Write, started);
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<serde_json::Value> = resp.json().await?;
        // Response shape: { "inserted": <int>, "errors": [...] }
        let inserted = envelope
            .data
            .get("inserted")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        Ok(inserted)
    }

    /// The values `field` has in the documents of `collection`, each once,
    /// and whether the server ended at `limit` of them. Where an index on
    /// that field alone stands, it answers from the index and reads no
    /// document; without one it reads them all.
    pub async fn distinct(&self, collection: &str, field: &str, limit: usize) -> Result<(Vec<serde_json::Value>, bool)> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .post(self.url(&[Segment::Collection(collection), Segment::Fixed("distinct")])?)
            .json(&serde_json::json!({"field": field, "limit": limit}))
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Query, started);
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<Distinct> = resp.json().await?;
        Ok((envelope.data.values, envelope.data.truncated))
    }

    /// Run an aggregation pipeline.
    pub async fn aggregate(
        &self,
        collection: &str,
        pipeline: &serde_json::Value,
    ) -> Result<Vec<serde_json::Value>> {
        let started = std::time::Instant::now();
        let resp = self
            .http_client
            .post(self.url(&[Segment::Collection(collection), Segment::Fixed("aggregate")])?)
            .json(&serde_json::json!({ "pipeline": pipeline }))
            .send()
            .await?;
        crate::activity::db_op(collection, crate::activity::DbVerb::Query, started);
        let resp = ensure_ok(resp).await?;
        let envelope: WardsonEnvelope<Vec<serde_json::Value>> = resp.json().await?;
        Ok(envelope.data)
    }
}

#[cfg(test)]
mod secured_client_tests {
    use super::WardsonDbClient;
    use embra_common::tls::test_support::{StandInDatabase, TestCa};

    /// The brain's client reads the machine's CA and the database's key
    /// from embrad's files and sends the key on every request to the
    /// database at its own name; a file it cannot read is said, and no
    /// client is made.
    #[tokio::test]
    async fn the_brains_database_client_reads_embrads_files_and_sends_the_key_to_the_database_alone() {
        let dir = std::env::temp_dir().join(format!("embra-brain-secured-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca = TestCa::new();
        std::fs::write(dir.join("ca.crt"), &ca.pem).unwrap();
        let key = "0123456789abcdef0123456789abcdef";
        std::fs::write(dir.join("wardsondb-api.key"), format!("{key}\n")).unwrap();
        let database = StandInDatabase::start(&ca, "wardsondb.localhost", |_, _| (200, r#"{"ok":true}"#.to_string())).await;
        let url = format!("https://wardsondb.localhost:{}", database.address.port());
        let db = WardsonDbClient::secured(&url, &dir.join("ca.crt"), &dir.join("wardsondb-api.key")).expect("a client");
        assert!(db.health().await.unwrap());
        assert_eq!(database.seen(), [("/_health".to_string(), Some(key.to_string()))]);
        let elsewhere = StandInDatabase::start(&ca, "embra-brain.localhost", |_, _| (200, String::new())).await;
        let wrong = WardsonDbClient::secured(&format!("https://wardsondb.localhost:{}", elsewhere.address.port()), &dir.join("ca.crt"), &dir.join("wardsondb-api.key")).unwrap();
        assert!(!wrong.health().await.unwrap(), "a server under another name is no database");
        assert!(elsewhere.seen().is_empty());
        let no_key = WardsonDbClient::secured(&url, &dir.join("ca.crt"), &dir.join("absent.key")).err().unwrap();
        assert!(no_key.contains("the database's key could not be read at"), "{no_key}");
        assert!(WardsonDbClient::secured(&url, &dir.join("absent.crt"), &dir.join("wardsondb-api.key")).is_err());
        // The URL decides: an https one over TLS with embrad's files, any other plain.
        assert!(WardsonDbClient::for_url(&url, &dir.join("absent.crt"), &dir.join("wardsondb-api.key")).is_err(), "an https URL is read over TLS alone");
        assert!(WardsonDbClient::for_url("http://127.0.0.1:1", &dir.join("absent.crt"), &dir.join("absent.key")).is_ok(), "a plain one needs no file");
        assert_eq!(crate::database_url(None), "https://wardsondb.localhost:8090", "by default the OS's");
        assert_eq!(crate::database_url(Some("http://127.0.0.1:8099")), "http://127.0.0.1:8099");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod status_handler_tests {
    use super::{ensure_ok, ensure_ok_or, WardsonDbError};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn answer(status: u16, body: &str) -> reqwest::Response {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        reqwest::get(server.uri()).await.expect("the mock answers")
    }

    /// #39: a non-2xx is the `Api` error with its status and body; a
    /// success passes through; an accepted status of an idempotent call is
    /// `None`.
    #[tokio::test]
    async fn a_non_2xx_is_an_api_error_with_its_status_and_body() {
        let err = ensure_ok(answer(503, "write pressure").await).await.expect_err("a 503");
        match err.downcast_ref::<WardsonDbError>() {
            Some(WardsonDbError::Api { status, body }) => assert_eq!((*status, body.as_str()), (503, "write pressure")),
            other => panic!("not the Api error: {other:?}"),
        }
        assert_eq!(ensure_ok(answer(200, "fine").await).await.expect("passes").status(), 200);
        assert!(ensure_ok_or(answer(404, "gone").await, &[404]).await.expect("accepted").is_none());
        assert!(ensure_ok_or(answer(200, "fine").await, &[404]).await.expect("passes").is_some());
        assert!(ensure_ok_or(answer(500, "down").await, &[404]).await.is_err());
    }
}

#[cfg(test)]
mod whole_collection_tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A tool's collection is read whole. Past its newest thousand a draft or
    /// a definition was not there, and was saved a second time.
    #[tokio::test]
    async fn a_tools_collection_is_read_past_its_first_thousand() {
        let server = MockServer::start().await;
        let docs = |count: usize| -> Vec<serde_json::Value> { (0..count).rev().map(|n| serde_json::json!({"_id": format!("d{n:05}")})).collect() };
        let asked = |limit: usize| Mock::given(method("POST")).and(path("/drafts/query")).and(body_partial_json(serde_json::json!({"limit": limit})));
        let answer = |docs: Vec<serde_json::Value>| ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": docs, "meta": {}}));
        asked(TOOL_COLLECTION_WINDOW).respond_with(answer(docs(TOOL_COLLECTION_WINDOW))).mount(&server).await;
        asked(MOST_A_QUERY_GIVES).respond_with(answer(docs(1203))).mount(&server).await;
        let found = WardsonDbClient::from_url(&server.uri()).fetch_collection("drafts").await.unwrap();
        assert_eq!((found.len(), found[0]["_id"].as_str(), found[1202]["_id"].as_str()), (1203, Some("d00000"), Some("d01202")), "all of them, the oldest first");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[cfg(test)]
mod window_query_tests {
    //! FIX-1 query-body shape guards. There is no DB mock in this crate, so
    //! the windowed-fetch contract is enforced at the body-builder level:
    //! every windowed fetch must carry an explicit limit and a recency sort
    //! with `_id` tiebreak (one key per sort-array element).
    use super::{recent_query_body, window_saturated};
    use serde_json::json;

    #[test]
    fn recent_body_sorts_created_desc_then_id_desc() {
        let body = recent_query_body(100, None);
        assert_eq!(
            body["sort"],
            json!([{"_created_at": "desc"}, {"_id": "desc"}])
        );
    }

    #[test]
    fn recent_body_carries_exact_limit() {
        let body = recent_query_body(10_000, None);
        assert_eq!(body["limit"], json!(10_000));
    }

    #[test]
    fn recent_body_includes_projection_when_given() {
        let body = recent_query_body(50, Some(&["content", "tags"]));
        assert_eq!(body["fields"], json!(["content", "tags"]));
        let bare = recent_query_body(50, None);
        assert!(bare.get("fields").is_none());
    }

    #[test]
    fn first_doc_body_is_limited_and_oldest_first() {
        let body = super::first_doc_query_body();
        assert_eq!(body["limit"], json!(10));
        assert_eq!(body["sort"], json!([{"_created_at": "asc"}]));
    }

    /// No query leaves this crate without a window. An empty body is not
    /// "everything": the server answers it with its default window, the
    /// first 100 documents in key order — the defect behind the 2026-07
    /// memory search freeze, and behind the 101st task, draft or definition
    /// going invisible. This reads the crate's own source, so a new call
    /// site cannot bring the pattern back unnoticed.
    ///
    /// Use `fetch_collection` / `fetch_recent` for a collection,
    /// `first_doc_query_body()` for a single-document one, or a body of
    /// your own with `limit` and `sort`.
    #[test]
    fn no_query_is_sent_with_an_empty_body() {
        fn visit(dir: &std::path::Path, hits: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, hits);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // Spelled in two pieces so this file does not find itself.
                let empty_body = ["json!(", "{})"].concat();
                let mut from = 0;
                while let Some(found) = text[from..].find(".query") {
                    let start = from + found;
                    from = start + 1;
                    // `.query(`, `.query_with_meta(`, `.query_with_options(`
                    let Some(open) = text[start..].find('(').map(|p| start + p) else {
                        continue;
                    };
                    let name = &text[start + 1..open];
                    if !matches!(name, "query" | "query_with_meta" | "query_with_options") {
                        continue;
                    }
                    // The call's arguments: up to the parenthesis that closes it.
                    let mut depth = 0usize;
                    let mut end = open;
                    for (i, c) in text[open..].char_indices() {
                        match c {
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = open + i;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    if text[open..end].contains(&empty_body) {
                        let line = text[..start].matches('\n').count() + 1;
                        hits.push(format!("{}:{line}", path.display()));
                    }
                }
            }
        }
        let mut hits = Vec::new();
        visit(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut hits,
        );
        assert!(
            hits.is_empty(),
            "queries sent with an empty body (server default: the first 100 \
             documents in key order):\n{}",
            hits.join("\n")
        );
    }

    /// Where a `{`-delimited literal that opens at `open` closes. Braces
    /// inside string literals do not count.
    fn literal_end(text: &str, open: usize) -> usize {
        let bytes = text.as_bytes();
        let (mut depth, mut i) = (0usize, open);
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'"' {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        bytes.len().saturating_sub(1)
    }

    /// The keys a JSON object literal has at its top level.
    fn top_level_keys(literal: &str) -> Vec<&str> {
        let bytes = literal.as_bytes();
        let (mut keys, mut depth, mut i) = (Vec::new(), 0usize, 0usize);
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    let start = i + 1;
                    i = start;
                    while i < bytes.len() && bytes[i] != b'"' {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                    let mut after = i + 1;
                    while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                        after += 1;
                    }
                    if depth == 1 && bytes.get(after) == Some(&b':') {
                        keys.push(&literal[start..i.min(bytes.len())]);
                    }
                }
                b'{' | b'[' | b'(' => depth += 1,
                b'}' | b']' | b')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
        keys
    }

    #[test]
    fn the_keys_of_a_literal_are_read_at_its_top_level_only() {
        let literal = r#"{ "filter": {"limit": 1, "a": "}"}, "fields": ["x"], "limit": n }"#;
        assert_eq!(literal_end(literal, 0), literal.len() - 1);
        assert_eq!(top_level_keys(literal), ["filter", "fields", "limit"]);
    }

    /// The guard above sees an empty body in a call's arguments. A body with
    /// a projection, a filter or a sort and NO `limit` is answered with the
    /// server's default window just the same — `changelog` asked for three
    /// fields of `memory.entries` that way and was given the oldest 100
    /// entries. This reads every JSON object literal of the crate, wherever
    /// it is bound, and asks those shaped like a query for a `limit`.
    #[test]
    fn every_query_body_carries_a_limit() {
        fn visit(dir: &std::path::Path, hits: &mut Vec<String>) {
            // Spelled in two pieces so this file does not find itself.
            let opener = ["json!", "("].concat();
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, hits);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let mut from = 0;
                while let Some(found) = text[from..].find(&opener) {
                    let at = from + found;
                    from = at + opener.len();
                    let rest = text[from..].trim_start();
                    if !rest.starts_with('{') {
                        continue;
                    }
                    let open = text.len() - rest.len();
                    let literal = &text[open..=literal_end(&text, open)];
                    let keys = top_level_keys(literal);
                    let is_query = ["filter", "fields", "sort"].iter().any(|k| keys.contains(k));
                    let bounded = keys.contains(&"limit") || keys.contains(&"count_only");
                    // Two literals have such a key and are no query: an index
                    // specification (`name` + `fields`), and the request that
                    // `delete_by_query` wraps around the caller's filter.
                    let index_spec = keys.contains(&"name");
                    let delete_request =
                        literal.split_whitespace().collect::<String>() == r#"{"filter":filter}"#;
                    if is_query && !bounded && !index_spec && !delete_request {
                        let line = text[..at].matches('\n').count() + 1;
                        hits.push(format!("{}:{line}", path.display()));
                    }
                }
            }
        }
        let mut hits = Vec::new();
        visit(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut hits,
        );
        assert!(
            hits.is_empty(),
            "query bodies without a `limit` (server default: the first 100 \
             documents in key order):\n{}",
            hits.join("\n")
        );
    }

    /// Whether a manifest line makes the vendored crate a dependency: a
    /// plain, dotted (`wardsondb.path = ..`) or quoted key, a dotted table
    /// header, or a renamed dependency on the package.
    fn names_the_database_crate(line: &str) -> bool {
        let line = line.trim();
        if line.starts_with('#') {
            return false;
        }
        let key = line.split(['=', ' ']).next().unwrap_or("").trim_matches('"');
        key == "wardsondb"
            || key.starts_with("wardsondb.")
            || line.contains("dependencies.wardsondb")
            || (line.contains("package") && line.contains("\"wardsondb\""))
    }

    /// The `[[package]]` blocks of a lockfile whose `dependencies` list
    /// names `dep` (as `"dep"` or `"dep <version>"`), by package name. The
    /// lock is what cargo resolved, whatever the manifests spell.
    fn lock_packages_depending_on(lock: &str, dep: &str) -> Vec<String> {
        let mut out = Vec::new();
        for block in lock.split("[[package]]").skip(1) {
            let name = block
                .lines()
                .find_map(|l| l.trim().strip_prefix("name = "))
                .map(|v| v.trim_matches('"').to_string())
                .unwrap_or_default();
            let Some(start) = block.find("dependencies = [") else { continue };
            let deps = &block[start..];
            let deps = &deps[..deps.find(']').unwrap_or(deps.len())];
            let names_it = deps.lines().skip(1).any(|l| {
                let d = l.trim().trim_end_matches(',').trim_matches('"');
                d == dep || d.starts_with(&format!("{dep} "))
            });
            if names_it {
                out.push(name);
            }
        }
        out
    }

    #[test]
    fn a_manifest_line_that_names_the_database_crate_is_recognized() {
        for line in [
            r#"wardsondb = { path = "../wardsondb" }"#,
            r#"wardsondb={ path = "../wardsondb" }"#,
            r#"  wardsondb = "0.9""#,
            r#"wardsondb.path = "../wardsondb""#,
            "wardsondb.workspace = true",
            r#""wardsondb" = { path = "../wardsondb" }"#,
            "[dependencies.wardsondb]",
            "[dev-dependencies.wardsondb]",
            r#"db = { package = "wardsondb", path = "../wardsondb" }"#,
        ] {
            assert!(names_the_database_crate(line), "{line}");
        }
        for line in [
            r#"# wardsondb = { path = "../wardsondb" }"#,
            r#"    "crates/wardsondb","#,
            "# HTTP client (for WardSONDB REST API)",
            r#"reqwest = { version = "0.12" }"#,
            r#"name = "wardsondb-client""#,
            r#"wardsondb-client = "1""#,
        ] {
            assert!(!names_the_database_crate(line), "{line}");
        }
    }

    #[test]
    fn the_lock_reader_finds_a_dependent_package() {
        let lock = r#"
[[package]]
name = "embra-brain"
version = "0.18.0-phase1"
dependencies = [
 "anyhow",
 "reqwest 0.12.28",
]

[[package]]
name = "embra-evil"
version = "0.1.0"
dependencies = [
 "serde",
 "wardsondb",
]

[[package]]
name = "embra-sly"
version = "0.1.0"
dependencies = [
 "wardsondb 0.9.0",
]

[[package]]
name = "wardsondb"
version = "0.9.0"
dependencies = [
 "axum",
]

[[package]]
name = "wardsondb-client"
version = "1.0.0"
"#;
        assert_eq!(lock_packages_depending_on(lock, "wardsondb"), vec!["embra-evil", "embra-sly"]);
        assert!(lock_packages_depending_on(lock, "axum").contains(&"wardsondb".to_string()));
    }

    /// The services reach WardSONDB over REST, through this client. The
    /// vendored crate has a library target and would compile as a
    /// dependency; it would bring the database's allocator and both storage
    /// engines into a service.
    #[test]
    fn no_crate_depends_on_the_database_library() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/");
        let mut manifests = vec![crates.parent().expect("workspace root").join("Cargo.toml")];
        for entry in std::fs::read_dir(crates).unwrap() {
            let dir = entry.unwrap().path();
            if dir.file_name().and_then(|n| n.to_str()) != Some("wardsondb") {
                manifests.push(dir.join("Cargo.toml"));
            }
        }
        let mut hits = Vec::new();
        for manifest in manifests.iter().filter(|m| m.is_file()) {
            let text = std::fs::read_to_string(manifest).unwrap();
            for (n, line) in text.lines().enumerate() {
                if names_the_database_crate(line) {
                    hits.push(format!("{}:{}: {}", manifest.display(), n + 1, line.trim()));
                }
            }
        }
        assert!(manifests.len() > 10, "manifests found: {}", manifests.len());
        assert!(hits.is_empty(), "a crate depends on wardsondb:\n{}", hits.join("\n"));
        // And what cargo resolved, whatever the manifests spell.
        let lock = std::fs::read_to_string(crates.parent().expect("workspace root").join("Cargo.lock"))
            .expect("the workspace lock");
        let dependents: Vec<String> = lock_packages_depending_on(&lock, "wardsondb")
            .into_iter()
            .filter(|n| n != "wardsondb")
            .collect();
        assert!(dependents.is_empty(), "the lock resolves wardsondb into: {dependents:?}");
    }

    #[test]
    fn window_saturated_fires_at_limit_not_below() {
        assert!(!window_saturated(9, 10));
        assert!(window_saturated(10, 10));
        assert!(!window_saturated(0, 0)); // zero-limit guard: never "saturated"
    }

    #[test]
    fn count_body_is_count_only() {
        let body = super::count_query_body(None);
        assert_eq!(body, json!({"count_only": true}));
    }

    #[test]
    fn count_body_includes_filter_when_given() {
        let filter = json!({"promoted_to": {"$ne": null}});
        let body = super::count_query_body(Some(&filter));
        assert_eq!(body["count_only"], json!(true));
        assert_eq!(body["filter"], filter);
    }
}

#[cfg(test)]
mod slow_query_tests {
    //! P5 observability guards: thresholds are pure and unit-enforced here;
    //! the warn itself is a tracing side effect exercised in production.
    use super::slow_query_reason;

    #[test]
    fn slow_query_reason_fires_over_100ms() {
        assert_eq!(slow_query_reason(Some(100.0), None, 10), Some("duration"));
        assert_eq!(slow_query_reason(Some(418.6), Some(99_417), 250), Some("duration"));
        assert_eq!(slow_query_reason(Some(99.9), None, 10), None);
    }

    #[test]
    fn slow_query_reason_fires_on_scan_ratio_above_floor() {
        // 5000 scanned for 20 returned: ratio 250x, above the 1000-doc floor.
        assert_eq!(slow_query_reason(Some(5.0), Some(5_000), 20), Some("scan_ratio"));
        // Zero returned still fires (the no-match full-scan case).
        assert_eq!(slow_query_reason(None, Some(99_417), 0), Some("scan_ratio"));
        // Under the floor: a tiny collection full-scan is not noise-worthy.
        assert_eq!(slow_query_reason(None, Some(500), 3), None);
        // Above the floor but ratio not met (healthy windowed fetch).
        assert_eq!(slow_query_reason(None, Some(1_500), 400), None);
    }

    #[test]
    fn slow_query_reason_silent_when_meta_absent() {
        assert_eq!(slow_query_reason(None, None, 0), None);
    }
}

#[cfg(test)]
mod activity_tap_tests {
    //! The first test that points `WardsonDbClient` at a stub server: the
    //! activity feed counts what the client does, per collection and verb.
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn count_of(
        totals: &embra_common::proto::brain::ActivityTotals,
        collection: &str,
        verb: &str,
    ) -> u64 {
        totals
            .db_by_collection
            .iter()
            .find(|d| d.collection == collection && d.verb == verb)
            .map(|d| d.count)
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn a_write_and_a_query_are_counted_per_collection_and_verb() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/activity.tap/docs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": {"_id": "x"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/activity.tap/query"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": [], "meta": {}})),
            )
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());

        let before = crate::activity::totals();
        db.write("activity.tap", &json!({"a": 1})).await.unwrap();
        db.query("activity.tap", &recent_query_body(1, None)).await.unwrap();
        let after = crate::activity::totals();

        assert_eq!(
            count_of(&after, "activity.tap", "write") - count_of(&before, "activity.tap", "write"),
            1
        );
        assert_eq!(
            count_of(&after, "activity.tap", "query") - count_of(&before, "activity.tap", "query"),
            1
        );
        assert!(after.db_ops - before.db_ops >= 2, "totals count every request");
    }
}

#[cfg(test)]
mod ttl_policy_tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A policy that is already gone, or a collection that is, is not an
    /// error for the sweep; anything else is surfaced with its status.
    #[tokio::test]
    async fn delete_ttl_treats_404_as_success_and_surfaces_other_errors() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/gone/ttl"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/kept/ttl"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok": true, "data": {"deleted": true}, "meta": {}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/broken/ttl"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());

        assert!(db.delete_ttl("gone").await.is_ok(), "404 is success");
        assert!(db.delete_ttl("kept").await.is_ok());
        let err = db.delete_ttl("broken").await.unwrap_err().to_string();
        assert!(err.contains("500"), "the status is in the error: {err}");
    }
}

#[cfg(test)]
mod name_grammar_tests {
    //! A collection or document id reaches a URL only as itself. The
    //! `url` crate would rewrite a traversal id onto another collection's
    //! document (the review's H0); the client refuses it before any request.
    use super::*;
    use wiremock::MockServer;

    #[tokio::test]
    async fn a_traversal_id_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let id = "../../soul.invariant/docs/soul";
        for result in [
            db.delete("tasks", id).await.map(|_| ()),
            db.read("memory.semantic", id).await.map(|_| ()),
            db.update("memory.semantic", id, &serde_json::json!({})).await.map(|_| ()),
            db.patch_document("memory.semantic", id, &serde_json::json!({})).await.map(|_| ()),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("document id") && err.contains("is not a valid name"), "{err}");
        }
        for result in [
            db.collection_exists("../soul.invariant").await.map(|_| ()),
            db.drop_collection("a#b").await,
            db.create_collection("a b").await,
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("collection") && err.contains("is not a valid name"), "{err}");
        }
        assert!(server.received_requests().await.unwrap_or_default().is_empty(), "nothing was sent");
    }

    #[test]
    fn a_collection_with_a_separator_or_a_fragment_is_refused() {
        for bad in ["a/b", "a#b", "a?b", "a\\b", "a%2eb", " a", "a b", "a\tb", "", ".", "..", "_collections"] {
            assert!(segment_ok(Segment::Collection(bad)).is_err(), "{bad:?} should be refused");
        }
        for bad in ["a/b", "../x", "", ".", "..", "a\nb", "a?b", "a#b"] {
            assert!(segment_ok(Segment::Id(bad)).is_err(), "{bad:?} should be refused");
        }
        // The route's own words are never checked.
        assert!(segment_ok(Segment::Fixed("_delete_by_query")).is_ok());
        let long = "x".repeat(SEGMENT_MAX_BYTES + 1);
        assert!(segment_ok(Segment::Id(&long)).is_err());
    }

    #[test]
    fn every_name_the_brain_writes_passes() {
        for id in [
            "soul", "config", "summary", "user", "learning", "current", "identity",
            "seed_core_docs_map", "embraOS", "0199abcd-0000-7000-8000-000000000000", "état_civil", "_id_is_fine_for_a_document",
        ] {
            assert!(segment_ok(Segment::Id(id)).is_ok(), "{id}");
        }
        for coll in [
            "memory.entries", "memory.semantic", "memory.edges", "soul.invariant", "guardian.tools",
            "config.system", "tools.turn_trace", "sessions.code-review-debug_v11.meta", "sessions.main.history",
            "system.migrations", "activity.tap",
        ] {
            assert!(segment_ok(Segment::Collection(coll)).is_ok(), "{coll}");
        }
    }
}

#[cfg(test)]
mod collection_exists_tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A failing server is an error, not an absent collection: the soul
    /// gates and the replicant check read `Err` as "fail closed".
    #[tokio::test]
    async fn a_server_error_on_collection_exists_is_an_error_not_an_absence() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/present")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("GET")).and(path("/absent")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
        Mock::given(method("GET")).and(path("/broken")).respond_with(ResponseTemplate::new(500).set_body_string("boom")).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        assert!(db.collection_exists("present").await.unwrap());
        assert!(!db.collection_exists("absent").await.unwrap());
        let err = db.collection_exists("broken").await.unwrap_err().to_string();
        assert!(err.contains("500") && err.contains("boom"), "{err}");
    }
}
