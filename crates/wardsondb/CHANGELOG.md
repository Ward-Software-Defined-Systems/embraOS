# Changelog

All notable changes to WardSONDB are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). WardSONDB does not
yet cut versioned releases, so everything sits under **Unreleased** until the
first tagged version.

## [Unreleased]

### Changed

Behavior changes an existing client could observe, most significant first.

- **Concurrent writers of one document no longer lose updates.** A write
  holds the document's shard from the read that decides it to its commit,
  so two writers of one `_id` serialize: a `_rev` that went stale under a
  concurrent writer is now `409 DOCUMENT_CONFLICT` instead of a silent
  overwrite that left the index holding the superseded value's keys, and
  two inserts of one custom `_id` give one `201` and one `409` (previously
  both answered `201`, one document surviving). Bulk inserts check their
  custom ids under the same shards.
- **`_delete_by_query` / `_update_by_query` commit in chunks of 256
  documents** (each chunk one batch of documents and index entries under
  the chunk's write shards) instead of one transaction for the whole
  match set. Every matched document is re-read and re-matched under its
  shard, so a document another writer changed since the scan is left
  alone and the reported count is the documents actually changed at
  commit. A storage error mid-way answers 5xx with the earlier chunks
  applied; nothing is ever half-applied within a chunk.
- **A write that adds is refused while the disk is nearly full**
  (`507 INSUFFICIENT_STORAGE`): an insert, a new collection or index, and
  another database's changes, while the data directory's filesystem has less
  than `--min-free-mb` free (default 256; `0`: no floor), and a replace or an
  update of a document that is there below half of that. A bulk insert and a
  page of another database's changes ask for twice the size of what they
  bring above that; a bulk insert of documents that are there goes on, and a
  page that brings none goes on down to half of the floor. Reads, deletes,
  drops and TTL cleanup go on. With no room left, the fjall engine could answer a
  document of 8 KiB or more with `201` that was gone after a restart.
- **A `$group` counts the documents without its field, whoever answers.** They
  are the group `null` where the documents are read; an index
  (`index_only_aggregate`) and a bitmap column (`bitmap_aggregate`,
  `bitmap_filtered_aggregate`) left them out. Both count them now.
- **A number without a fraction is an integer in a `$group`'s `_id` and in a
  `distinct`'s values, whoever answers.** An index answered `443.0` for `443`,
  and the documents and a bitmap column took `3` and `3.0`, which are one
  value to a filter, for two. Integers from 2^53 on, which an index does not
  tell apart, are answered without one.
- **The bitmap accelerator answers whole or not at all.** It left documents
  out of counts, groups and pages, and no answer said so: those inserted
  after its memory budget was reached, those with a value past
  `--bitmap-max-cardinality`, and, after a restart, every value of a field
  that was new in `--bitmap-fields` and every update since the last
  snapshot. Now a field past the cap is answered without its column
  (`disabled` in `/_stats`) until the bitmaps are rebuilt; over the budget
  the accelerator lets go of its memory and is off until the next start; and
  a snapshot is taken at a start only where nothing was written after it and
  it was made for the same fields under the same cap. It is written once
  nothing was written for a minute, and a database that is written to all the
  time rebuilds at each start. A write that met the beginning or the end of a
  rebuild is no longer counted twice. **An instance over its budget has no
  accelerator any more**: at the automatic 4 GiB that is one of about 37
  million documents with generated ids, which needs a larger
  `--bitmap-memory-mb`.
- **A connection whose caller showed no key is closed after 30 seconds**,
  counted from its start and from each answer; one that sent nothing was
  kept for as long as its caller liked. A connection on which a request was
  let in is not touched. The log line of a refused request no longer carries
  its path.
- **A number is read back as the one that was stored.** The JSON reader's
  exact mode is on. Without it some numbers of many digits, most of them
  very small or very large, came back as their neighbour, and a replicated
  change with one verified nowhere but at its origin.
- **Ids and names with a path separator or a control character are
  refused.** A collection name, document id or index name that is empty,
  `.`, `..`, contains `/` or `\`, or carries a control character is
  `400 INVALID_DOCUMENT` — as a path parameter (checked before any engine
  call) and as a body `_id`, single or bulk. Documents stored earlier under
  such ids stay in their collection and remain reachable by query and
  `_delete_by_query`, but not by path.
- **`/_stats`, `/_metrics` and `/{collection}/storage` fail when a `_meta`
  read fails** instead of answering `0 active policies` or a null time
  window with a `200`; a stored TTL policy that does not parse is a `500`
  naming its collection.
- **The TTL worker discards a policy whose collection is gone** (one WARN
  line) instead of logging an ERROR on every tick forever.
- **Streaming scans: `total_count` is omitted on early-exited filtered
  pages.** Unsorted filtered pages now stop scanning once the page plus one
  probe row is full, so `meta.total_count` appears only when the scan ran to
  natural exhaustion — omitted exactly when `has_more` is `true` (single-page
  results, final pages, `count_only`, sorted queries, and unfiltered pages
  all keep exact counts; unfiltered full-scan pages serve theirs from the
  document counter). Page contents, ordering, offset tiling, and `has_more`
  exactness are unchanged.
- **`meta.docs_scanned` now reports documents actually loaded and parsed.**
  Early-exited pages report the (smaller) number of documents visited before
  the page filled; unfiltered full-scan pages skip `offset` entries without
  parsing them and report only the page window; the three paths that
  previously reported the raw candidate count (indexed, compound-range, and
  `$or`-union materializing pages) now match the rest. `distinct` similarly
  reports documents visited (it stops once `limit` distinct values are
  found) instead of always the collection size.
- **Bitmap-accelerated queries no longer cross-match values of different
  types.** Value bitmaps are now keyed with type tags: an accelerated
  equality scan on the string `"123"` previously also matched documents
  holding the number `123` (and the string `"__null__"` matched `null`);
  bitmap-aggregate `$group` keys now come back with their original types
  instead of being re-guessed (a string `"123"` group returned the number
  `123`). Persisted bitmap snapshots carry a format version — the first
  start after upgrading rebuilds the accelerator from storage once.
- **Bitmap accelerator restart and rebuild correctness.** A snapshot
  that writes came after was loaded all the same, and the documents they
  wrote were silently missing from results; live rebuilds queue concurrent
  writes and drain them before serving instead of racing the position
  counter they were resetting.
- **Mid-scan storage errors now fail the request instead of silently
  truncating results.** Index lookups (including `$in`, which previously
  skipped errored values), and the key scans behind `DELETE` collection/index
  operations, surface engine iteration errors as 500s; a collection drop can
  no longer commit a truncated key removal. Unreachable in healthy
  deployments — this only changes what a failing disk looks like.
- **Numeric `-1` sort direction on `/query` now sorts descending.** It was
  silently accepted and sorted ASCENDING. Clients calibrated to the buggy
  order will see reversed results with no error.
- **Mixed-type sorts use one total cross-type order** — `null < false < true
  < numbers < strings < arrays < objects`, identical to the index key
  encoding (arrays/objects order among themselves by serialized JSON text;
  `-0.0` sorts before `0.0`). Previously values of different types compared
  "equal", which could return HTTP 500 on mixed-type sorts (total-order
  panic), silently skip documents on cursor walks, and make
  `$min`/`$max`/`$collect` pick arbitrary results on mixed-type groups.
  Missing fields still sort before all present values ascending and remain
  distinct from present `null`.
- **Indexed range queries are type-bracketed to match in-memory filtering.**
  `$gt`/`$gte`/`$lt`/`$lte` with an open bound no longer leak other types'
  values out of the index (an indexed `{"$gt": 5}` previously returned
  strings, arrays, and objects; `{"$gt": null}` returned every non-null
  document), and range operators with `null`/array/object operands now match
  nothing on every path — indexed results, counts, and full scans agree.
- **Strict sort-spec validation (new 400s):** a flat-object sort with more
  than one field, an unrecognized direction value, or an empty-object sort is
  rejected with `400 INVALID_QUERY` on both `/query` and the `$sort` stage.
- **`has_more` now appears on offset queries** and is exact on materializing
  paths.
- **Windowed bare pages:** index/bitmap page reads with no residual filter,
  sort, or cursor load only the requested window — `total_count` reports the
  full index/bitmap count while `docs_scanned` is the window size.
- **`scan_strategy` is populated on every `count_only` response**
  (`doc_counter`, `index_eq`, `index_in`, `index_range`, `compound_eq`,
  `compound_range`, `bitmap`, `full_scan`).
- **`$in` counts with duplicate values got smaller** — duplicate values were
  double-counted; they are now deduplicated (a bug fix, but visible to
  clients that relied on the inflated numbers).
- **Request logging is opt-in:** per-request lines land in the log file only
  with `--verbose`; default logging is lifecycle/warn/error only.
- **Bitmap auto-detection no longer creates columns.** It logs a
  recommendation instead; `--bitmap-fields` is the only activation path
  (auto-created columns could silently miss pre-detection documents and
  return short query results).
- **Oversize cursors are omitted rather than emitted.** A page whose boundary
  document's sort values encode past the 4 KiB token cap returns exact
  `has_more` with no `next_cursor` (previously the emitted token was rejected
  with a 400 on replay, making the next page unreachable).
- **Aggregate `$group`/`$collect` serialization failures now return 500**
  instead of silently collapsing the failing groups onto an empty-string key.

### Added

- **Replication of a collection, by signed changes** (`--replication`, off
  by default). A collection enabled for it (`PUT /{collection}/replication`,
  while it is empty) keeps a journal: every write is a change of this
  database's stream for the collection, numbered, naming the hash of the
  change before it, signed with the stream's Ed25519 key, and committed in
  the batch that writes the document and its index entries. A document
  carries the version that last wrote it (`_origin`, `_oseq`), and a change
  names the version it was written over. A write to a replicated
  collection is answered after the engine synced it to the disk, and the
  journal is served only as far as it is synced. Without the flag every
  replication route answers `404 REPLICATION_OFF`, and a collection that
  was replicated takes no write.
  - **Applying** another database's changes is idempotent, and answers
    each as `applied`, `same`, `conflict` (journaled, recorded, the local
    document kept), `unadmitted`, `forked` (its origin wrote two histories:
    the stream is followed no further, and of the second the change's
    number, hash and signature are kept) or `outside` (the collection waits
    for a seal that does not name the change); a gap or a change that does
    not verify stops the batch. A change's document id is held to the rule
    of a client's `_id`.
  - **A place for 1,024 streams** (`streams_max` in the status): a change of
    a further stream is `unadmitted`, but for the one a peer says is its own
    and the ones a waiting seal names. A page that tells of more than twice
    as many, or whose label for a freeze or whose statement of a seal is none
    a database makes, is refused, and none of its changes is taken.
  - **A size for its documents** (`"document_max"` when a collection is
    enabled): a larger one is refused where it is written, and another
    database's is journaled and left out of the documents.
  - **Peers and the replication port** (`--replication-bind`,
    `--replication-port`, `--replication-cert`, `--replication-key`,
    `--replication-client-cert`, `--replication-client-key`;
    `/_replication/peers`). Databases that are each other's peers
    replicate by themselves: each serves its journals over TLS 1.3 to the
    peers it was told to serve, and a puller for each peer and collection
    it was told to read asks for what comes after the place it read to,
    waits at the peer for more and applies it. A peer is known by a
    certificate: it shows that one, or one issued under it. No name is
    looked at, a caller that is no peer does not get past the handshake,
    and a peer is not told of a collection it was not given. Nothing is
    written through the port. A try that lost its connection says why the
    connection ended, where the connection said so (a peer's alert, where
    the peer does not take the puller's certificate), not only that the
    connection is gone. A journal whose reading stops is read again after a
    longer pause each time, as a peer that does not answer is; a page that
    is not in its journal's order is refused, and a peer that answers at once
    with nothing new, again and again, is asked on after a pause. The port
    takes five seconds for a handshake and four certificates beside a
    caller's own, and closes a connection that takes nothing more of an
    answer for 30 seconds.
  - **Append-only collections** (`"append_only": true` when a collection is
    enabled): every change is a new document of its own stream, whose id
    begins with the stream's name; a replace, a partial update and a delete
    are `409 APPEND_ONLY`, and a change of another database that is none
    is journaled and left out of the documents.
  - **Freeze** (`POST /{collection}/replication/freeze`, `/thaw`): a frozen
    collection takes no write of this database's own, and tells its peers
    as held what it held when it was frozen.
  - **Seal** (`POST /{collection}/replication/seal`): a seal names each
    stream's last change that belongs to the collection. A database that
    holds them seals; what it holds past them is taken back out of the
    documents and set aside (`GET /{collection}/replication/discarded`).
    One that holds less takes the changes the seal names and no other,
    and seals when it holds the last. What other databases wrote past it
    is set aside in pieces, however much it is, in an append-only
    collection. A statement is 4 MB at most. Databases that sealed with one seal
    hold the same changes and show one digest.
  - **Rotate** (`POST /{collection}/replication/rotate`): a new stream and
    a new journal id, for a database that was brought back from a copy.
    A reader that meets another journal id than the one it read, or a
    journal that ends before the place it read to, reads from the start.
  - This version records conflicts without resolving them, does not cut
    the journal, and takes no TTL policy on a replicated collection.
- **`--bind <ADDR>`** (default `0.0.0.0`): the address to listen on;
  `127.0.0.1` keeps the server off the network.
- **Cargo features `fjall` and `rocksdb`** (default: both). The engine stays
  a run-time choice via `--storage-engine`; `--no-default-features
  --features fjall` (or `rocksdb`) builds a single-engine binary without the
  other engine's code and C++ toolchain, and the engine left out is refused
  by name at startup. Single-engine builds compile and pass clippy but
  cannot run the test suite, which opens both engines.
- `license = "Apache-2.0"` in the crate manifest.
- **Opaque cursor pagination:** `cursor` request field and `meta.next_cursor`,
  fingerprint-bound to the collection and sort spec; exact `has_more`;
  index-seek resume on `index_sorted` plans and no-sort walks.
- **`--max-body-mb`** (default 64 MiB) replaces the previous 2 MiB framework
  default; overruns return `413 DOCUMENT_TOO_LARGE`.
- **`--bitmap-sample-size`** now takes effect (it was a documented no-op).
- **Sort spec shapes:** array form and single-key object form, with
  `asc`/`desc`/`1`/`-1` directions, accepted uniformly by `/query` and
  `$sort`.
- **`$or` index-union planning (`scan_strategy: "or_union"`):** a `$or` whose
  arms are each individually servable by an index runs one index lookup per
  arm and unions the results instead of scanning the collection. Results are
  identical to full-scan evaluation (same documents, order, pages, and
  counts — arm overlap is deduplicated); one unindexable arm falls back to
  the full scan as before. A partially bitmap-covered `$or` — which
  previously fell back to a full scan — now uses the index union when its
  arms are indexed.

### Fixed

- **A dropped collection takes what was being written to it with it.** A
  write that was under way as the drop read the documents put its own in
  behind it, and the next collection of that name held it. A drop waits for
  the writes that are under way, and no other begins: from the drop's first
  step on the collection is `404 COLLECTION_NOT_FOUND`, and in no list. So it
  is with another database's changes, a freeze, a thaw, a rotation and a seal,
  which could leave the next collection of that name replicated from the next
  start on, and with a replace and an update, whose document was read before
  the drop and written into the next collection, and a delete, which was taken
  off the next one's count. The drop's commit and the end of its count are one
  write for a group by an index beside it. A rebuild of the scan accelerator
  reads a collection whose drop is under way too: where the drop fails the
  collection is there again, and the accelerator answered as if it were empty.
- **Replication is enabled between two writes.** A document that was written
  as its collection was enabled could be in no change, and no other replica
  ever held it. A write that had looked at the collection before and not
  begun is `409 COLLECTION_CHANGED`: nothing of it is written (of an update or
  a delete by a filter, which goes in chunks, no further one), and sent again
  it is a change like any other. Of an enabling and a TTL policy that come at
  once one is refused.
- **A TTL sweep goes by the policy as it is.** The worker read every policy at
  its tick's start, and one that was removed or changed while the sweeps before
  it ran deleted documents by what it had been. So did one that was removed or
  changed while its own collection was swept: the sweep ends there now. One
  whose collection is being dropped is discarded once the drop is over, and not
  where it failed.
- **No query passes over a document that it cannot read.** One by an index or
  by the scan accelerator, and a page of a scan behind a cursor, answered
  without it, as if it had been whole, where a scan of the same collection is an
  error. Each of them is `500 INTERNAL_ERROR` now, and so is a read, a change and
  a delete of such a document: a scan called it `400 INVALID_DOCUMENT`, as if the
  request were at fault. A rebuild of the scan accelerator that meets one leaves
  it off until the next start.
- **Of two requests that make one collection at once one makes it**, and the
  other is `409 COLLECTION_EXISTS`. Both were `201`, and the second set the
  count of its documents back to 0.
- **A bulk insert writes over no document that it could not look up.** An id
  whose read failed was taken for one that is not there. It is an error of
  that document now, as an id that is taken.
- **An index that is made while its collection is written to holds every
  document.** What was written between its look at the documents and its
  registration was not in it, and every query by that index left the document
  out until its next write. The index is kept by every write from its
  beginning, answers once it is whole, and is filled in batches that each ask
  for room. One that an earlier version made beside writes can lack documents
  still: dropped and made again, it holds them all.
- **A query under way while its index is dropped is planned again.** It found
  the index emptied, and answered with nothing, or without its partition, and
  was a `500`.
- **An indexed value that is too long for the fjall engine is
  `400 INVALID_DOCUMENT`.** The library panics on a key past 65,535 bytes: the
  request was a `500`.
- **A collection that is dropped beside inserts leaves nothing in the bitmap
  accelerator.** An insert whose hook ran after the drop's brought its document
  back, into the collection that was made next under the name.
- **An update or a delete by a filter right behind an insert reaches the bitmap
  accelerator in the order of the commits.** It could overtake the insert's own
  hook, and the accelerator kept the document's former state.
- **A collection that is made as a rebuild of the accelerator begins is part of
  it.** It was in none, and an answer from the bitmaps left its documents out.
- **A machine that stopped while a collection or an index was being made
  starts again (fjall).** The library writes a partition's `manifest` before
  its `levels`, and refused the whole data directory where the second was
  missing: "No such file or directory" at every start. Nothing was ever
  written to such a partition, and the start removes it. One that was written
  to, by a segment of its own or by a journal, is refused as before.
- **`_update_by_query` leaves a document's own fields alone and keeps to its
  size limit.** `$set` could put another `_id` into a stored document: it
  then named another id than the one it is found under, and in a replicated
  collection no other database took the change. `_id` and the timestamps are
  kept as a replace keeps them, and a result over 16 MB is
  `413 DOCUMENT_TOO_LARGE`, as a replace's is.
- **`--no-bitmap` holds nothing, and a server without `--bitmap-fields` no
  document.** Every insert took a place in the accelerator's
  position map all the same (about 116 bytes a document with a generated id,
  16 of them for good), and with `--no-bitmap` the values of the first 10,000
  inserts were sampled for a suggestion as well.
- **Two collections that hold a document of the same id are two documents for
  the bitmap accelerator.** It knew a document by its id alone: an update or a
  delete in one collection changed the other's bits.
- **A query that runs while the bitmap accelerator is rebuilt is planned
  again**, where it could be answered from what the rebuild had got to; and a
  collection made in that time does not switch the accelerator on early.
- **A first start that was cut short no longer leaves a data directory that
  is refused.** The `.engine` marker is on the disk whole or not at all, and
  one that an earlier version left empty is written again.
- **Dropping a collection removes its TTL policy** in the same write batch.
  The policy outlived the collection, could not be deleted over the API once
  the collection was gone, and failed the TTL worker every tick; policies
  already orphaned on an existing data directory are discarded on the first
  tick after the upgrade.
- **The auto-generated self-signed certificate is valid for 365 days from
  the day it is generated.** Its expiry was the literal date 2027-03-09, so
  a certificate generated after that date was born expired.
- **A read that outlives `--query-timeout` stops.** The abandoned
  `spawn_blocking` read used to run to the end of its scan for a client
  that had already been answered; every scan loop (full scans, the index
  family, `$or`-union arms, candidate hydration, index-only distinct and
  aggregate) now asks a cancellation token every 1,000 entries and stops
  with the timeout. Writes never carry a token and are never cut short.
- The integration tests no longer race for their listen ports (a dropped
  and re-bound port could be handed to a parallel test).
- **RocksDB deployments no longer accumulate unbounded RSS on Linux.**
  RocksDB's C++ allocations went through glibc malloc (the process-wide
  jemalloc `#[global_allocator]` covers Rust allocations only), hitting
  ptmalloc2's per-thread arena retention under sustained ingest +
  compaction: a live soak ratcheted to 81 GB RSS (~40 GB/day) with ~10 GB
  actually live. `rust-rocksdb` now builds with its `jemalloc` feature,
  which exports jemalloc as the process-wide C allocator so RocksDB's
  allocations release properly (RocksDB LOG header now reads
  `Jemalloc supported: 1`). fjall deployments (pure Rust) were never
  affected.
- **Queries on a missing collection return `404 COLLECTION_NOT_FOUND` on
  every plan shape.** The existence check previously ran only on the
  full-scan path, so `/query`, `/aggregate`, and `/distinct` requests served
  by the bitmap or index-only fast paths answered `200` with empty results
  for collections that don't exist (e.g. just-dropped ones).
- **Single-field queries are no longer served from compound indexes.**
  With no single-field index, an equality/`$in`/range filter on a field was
  answered from an arbitrary compound index leading with it — but compound
  indexes exclude documents missing any of their other component fields, so
  such queries silently dropped those documents (and WHICH compound index
  answered was arbitrary per process, so results could differ across
  restarts). These filters now fall through to the bitmap accelerator or a
  full scan; create a real single-field index for hot paths — doing so is
  no longer misdetected as a duplicate of the compound index.
- **Bitmap-accelerated answers are now collection-scoped.** The accelerator
  shares one position space across all collections, and fully-covered
  filters leaked that: `count_only` could report more matches than the
  collection holds (other collections' documents sharing the value were
  counted), windowed pages reported the cross-collection total and returned
  empty pages with `has_more: true` past the collection's real matches, and
  bitmap-served `$group` counts summed every collection. Single-collection
  deployments were unaffected. Persisted bitmap snapshots move to format v3
  (per-collection membership); the first start after upgrading rebuilds the
  accelerator from storage once.
- **Dropping a collection no longer disables the bitmap accelerator.** The
  drop now surgically removes only the dropped collection's bitmap data —
  every other collection stays accelerated (previously ALL acceleration was
  cleared and nothing re-enabled it until restart). `/_stats` gains
  `scan_accelerator.positions_by_collection` for verifying the scoping.
- Bitmap-accelerated `$or` with partial column coverage returned the
  **intersection** of the covered arms instead of the union; mixed-coverage
  `$or` now falls back to a full scan (fully-covered `$or` keeps
  acceleration).
- Index-only aggregation undercounted collections containing custom `_id`s.
- `GET /_stats` could deadlock the process against concurrent bitmap-column
  writes (recursive read-lock).
- Unseeded/stomped document counters: `count_only` fast-path counts stay
  exact across collection-creation races and restarts.
- Giant `offset` values return an empty page instead of overflowing the page
  arithmetic (debug panic / wrapped page in release).
- Storage write-batch staging failures (missing column family, engine
  mismatch) return a 500 `BackendError` instead of panicking the process.

### Security

- **Dependency refresh clearing the 14 RustSec advisories published since the
  July audit** (none in code the engine calls directly): `rustls` 0.23.41 →
  0.23.46 (4 advisories; the `--tls` path), `rustls-webpki` 0.103.13 →
  0.103.16 and `webpki-roots` 1.0.7 → 1.0.11 (distrusted intermediates),
  `h2` 0.4.15 → 0.4.20, `libz-sys` 1.1.29 → 1.1.31, `zstd-sys` 2.0.16 →
  2.1.2 (same bundled zstd 1.5.7), `quinn-proto` 0.11.16 → 0.11.19 (5; in a
  never-built closure), plus ~120 semver-compatible minors (`aws-lc-rs` 1.19
  / `aws-lc-sys` 0.47 under rustls among them). The seven storage-engine
  pins — fjall 2.11.2, lsm-tree 2.10.4, value-log 1.9.0, rust-rocksdb
  0.46.0, rust-librocksdb-sys 0.42.0+10.10.1, roaring 0.10.12,
  tikv-jemallocator 0.6.1 — did not move, so on-disk formats are untouched.
  `cargo audit`: 0 vulnerabilities across 305 crates. The CI `audit` job
  fails the pipeline again from here on.
- **axum-server 0.7 → 0.8** drops `rustls-pemfile` (RUSTSEC-2025-0134,
  unmaintained) from the dependency tree; TLS configuration and the two
  calls the server makes are unchanged.
- **Dependency updates resolving all 16 open security advisories** (9 high /
  3 moderate / 4 low): `openssl` 0.10.75 → 0.10.81 (8 advisories; dev-only
  dependency), `rustls-webpki` 0.103.9 → 0.103.13 (4; `--tls` mode),
  `aws-lc-sys` 0.38.0 → 0.42.0 (2; `--tls` mode), `lz4_flex` 0.11.5 → 0.11.6
  (1; fjall block decompression), `rand` 0.8.5 → 0.8.7 (1; dev-only). No
  WardSONDB API or behavior changes; the storage-engine crates (fjall,
  RocksDB) are unchanged.

### Performance

- A `$group`-first aggregation pipeline streams the collection through its
  accumulators; the groups are the resident set, not the collection.
- The bitmap `$ne` arm subtracts in place instead of cloning the column's
  exists bitmap first.
- Per-document write locking uses 65,536 shards keyed by (collection, id),
  so a 256-document mutation chunk or a 500-id bulk insert holds under 1% of
  the shard space for its commit.
- Bulk inserts check their custom ids with one multi-get and drop the ones
  that exist in linear time (was one point read per id and a quadratic
  retain).
- `$regex` filters compile once at parse time: the regex-scan benchmark
  dropped 644.8 ms → 27.1 ms (−95.8%).
- Windowed bare pages: deep-offset index page reads dropped
  327.8 ms → 15.2 ms (−95.5%).
- Unfiltered `count_only` is served from document counters: ~335 ms → 0.04 ms
  on a ~100k-doc collection.
- Startup seeding and count fast paths count keys inside the backend without
  materializing entries — no more transient whole-collection RAM spike before
  the listener binds.
- Query/aggregate/distinct responses move result documents instead of
  re-serializing deep clones.
- `$or` over indexed fields no longer full-scans: 398.2 ms → 17.4 ms on the
  two-arm 100k-doc benchmark (~23×); count-only unions count deduped index
  keys with zero document loads.
