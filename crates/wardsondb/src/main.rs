#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

mod config;
mod engine;
mod error;
mod index;
mod query;
mod replication;
mod schema;
mod server;

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

use axum_server::accept::DefaultAcceptor;
use axum_server::tls_rustls::RustlsAcceptor;
use config::Config;
use engine::storage::Storage;
use server::callers::{KEYLESS_FOR, Keyless};
use server::metrics::Metrics;
use server::{AppState, build_router};

#[tokio::main]
async fn main() {
    let config = Config::parse();

    // Build logging layers. Per-request lines (wardsondb::requests) are
    // opt-in via --verbose on BOTH sinks: an always-on request log grew
    // without bound on dev (multi-GiB wardsondb.log) and silently filled the
    // 256 MB tmpfs in production. The file sink writes through a
    // non-blocking appender so request handling never does synchronous file
    // I/O on a worker thread.
    let base_filter = &config.log_level;
    let make_filter = |verbose: bool| {
        if verbose {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(base_filter))
        } else {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                EnvFilter::new(format!("{base_filter},wardsondb::requests=off"))
            })
        }
    };

    let terminal_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(make_filter(config.verbose));

    // File layer: non-panicking open — an unwritable --log-file path must
    // not take the server down; warn and run without file logging instead.
    // The guard must stay alive for the life of the process: dropping it
    // stops the background writer thread and flushes buffered lines.
    let (file_layer, _file_log_guard) = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config.log_file)
    {
        Ok(file) => {
            let (writer, guard) = tracing_appender::non_blocking(file);
            let layer = fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_filter(make_filter(config.verbose));
            (Some(layer), Some(guard))
        }
        Err(e) => {
            eprintln!(
                "WARNING: cannot open log file '{}': {e} — continuing without file logging",
                config.log_file
            );
            (None, None)
        }
    };

    tracing_subscriber::registry()
        .with(terminal_layer)
        .with(file_layer)
        .init();

    // Check file descriptor limits
    check_file_descriptor_limit();

    // Open storage
    let data_dir = Path::new(&config.data_dir);
    std::fs::create_dir_all(data_dir).expect("Failed to create data directory");
    let mem_config = engine::storage::MemoryConfig {
        cache_size: config.cache_size_mb * 1024 * 1024,
        max_write_buffer_size: config.write_buffer_mb * 1024 * 1024,
        max_memtable_size: config.memtable_mb * 1024 * 1024,
        flush_workers: config.flush_workers,
        compaction_workers: config.compaction_workers,
    };
    let storage = Storage::open_with_config(data_dir, &config.storage_engine, mem_config)
        .expect("Failed to open database");
    storage.set_min_free(config.min_free_mb.saturating_mul(1024 * 1024));
    info!(data_dir = %config.data_dir, engine = storage.engine_name, min_free_mb = config.min_free_mb, "Database opened");

    // Replication is off unless asked for. A collection that was replicated
    // under an earlier start is then read as before and takes no write.
    storage.replication.set_on(config.replication);
    // What this database shows its peers: read before anything is served,
    // so that a file that does not read stops the start. The pullers show
    // the port's certificate unless they were given one of their own.
    let identity_at = |cert: &Option<String>, key: &Option<String>| match (cert, key) {
        (Some(cert), Some(key)) => Some(Arc::new(
            replication::peers::Identity::load(Path::new(cert), Path::new(key))
                .expect("Failed to load a replication certificate and its key"),
        )),
        _ => None,
    };
    let port_identity = identity_at(&config.replication_cert, &config.replication_key);
    let pullers_identity = identity_at(
        &config.replication_client_cert,
        &config.replication_client_key,
    )
    .or_else(|| port_identity.clone());

    // Configure scan accelerator
    if !config.no_bitmap {
        storage
            .scan_accelerator
            .set_sample_size(config.bitmap_sample_size);

        let bitmap_fields: Vec<String> = config
            .bitmap_fields
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if !bitmap_fields.is_empty() {
            storage
                .scan_accelerator
                .configure_fields(bitmap_fields.clone());
            storage
                .scan_accelerator
                .set_max_cardinality(config.bitmap_max_cardinality);
            storage
                .scan_accelerator
                .set_max_memory_bytes(resolve_bitmap_memory_limit(config.bitmap_memory_mb));

            // Try loading from disk first — but a snapshot is only served if
            // nothing was written after it, and if it was made for these
            // fields: a stale one answers without what came later. On any
            // disagreement, rebuild from storage.
            let loaded =
                storage
                    .scan_accelerator
                    .load_from_disk(data_dir, "_all", storage.opened_at);
            let consistent = loaded && {
                // Per-collection reconcile (F1 upgraded S2-2's total-count
                // check): every collection's membership must match storage's
                // count, and no membership may outlive a dropped collection.
                let expected: std::collections::HashMap<String, u64> = storage
                    .list_collections()
                    .map(|cols| cols.iter().map(|c| (c.name.clone(), c.doc_count)).collect())
                    .unwrap_or_default();
                let ok = storage.scan_accelerator.snapshot_matches(&expected);
                if !ok {
                    warn!(
                        snapshot_docs = storage.scan_accelerator.positions.len(),
                        storage_docs = expected.values().sum::<u64>(),
                        "Bitmap snapshot disagrees with storage (per-collection); rebuilding"
                    );
                }
                ok
            };
            if consistent {
                storage.scan_accelerator.set_ready(true);
                storage.scan_accelerator.hold_to_budget();
            } else {
                // Sets ready itself once the rebuild (+ delta drain) is done.
                rebuild_all_accelerators(&storage);
            }
            info!(fields = ?bitmap_fields, "Scan accelerator configured");
        }
        // With no explicit fields, the profiler samples inserts and logs a
        // --bitmap-fields recommendation; nothing activates without the flag.
    } else {
        storage.scan_accelerator.turn_off();
        info!("Scan accelerator disabled (--no-bitmap)");
    }

    let metrics = Arc::new(Metrics::new());

    // Load API keys from CLI flags and key file
    let api_keys = load_api_keys(&config);
    if !api_keys.is_empty() {
        info!(count = api_keys.len(), "API key authentication enabled");
    }

    let state = Arc::new(AppState {
        storage,
        config: config.clone(),
        started_at: Instant::now(),
        metrics: metrics.clone(),
        api_keys,
    });

    // Spawn periodic stats reporter (every 10 seconds)
    server::metrics::spawn_stats_reporter(metrics.clone(), 10);

    // Spawn bitmap persistence + compaction task (every 60 seconds).
    //
    // A snapshot is of a database at rest: it is written once the sequence
    // is what it was a tick before, so every hook of a commit has run, and
    // under a load that never rests no pass writes one that no start would
    // take. The tick after a long pass comes a full minute later.
    //
    // The persist call and `hold_to_budget` both do unbounded in-memory
    // work, the first with blocking `fs::write`, so they run inside
    // `spawn_blocking` to keep them off the async worker pool.
    if !config.no_bitmap {
        let persist_state = state.clone();
        let data_dir_owned = config.data_dir.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(tokio::time::Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // Skip first immediate tick
            let mut a_tick_ago = None;
            loop {
                tick.tick().await;
                if !persist_state.storage.scan_accelerator.is_ready() {
                    continue;
                }

                let sequence = persist_state.storage.sequence();
                let at_rest = a_tick_ago.replace(sequence) == Some(sequence);
                let persist_task_state = persist_state.clone();
                let dir = std::path::PathBuf::from(&data_dir_owned);
                let persist_result = tokio::task::spawn_blocking(move || {
                    let storage = &persist_task_state.storage;
                    if storage.scan_accelerator.hold_to_budget() || !at_rest {
                        return Ok(());
                    }
                    storage.scan_accelerator.persist_to_disk(
                        &dir,
                        "_all",
                        sequence,
                        &|| storage.sequence(),
                        &|bytes| storage.check_room_for(bytes).is_ok(),
                    )
                })
                .await;

                match persist_result {
                    Ok(Err(e)) => warn!(error = %e, "Failed to persist scan accelerator"),
                    Err(e) => warn!(error = %e, "Persist task panicked"),
                    Ok(Ok(())) => {}
                }

                // Compact if >25% holes from TTL deletes
                if persist_state.storage.scan_accelerator.needs_compaction() {
                    info!("Bitmap position map has >25% holes, triggering compaction rebuild");
                    let compact_state = persist_state.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        rebuild_all_accelerators(&compact_state.storage);
                    })
                    .await;
                }
            }
        });
    }

    // Spawn TTL cleanup worker
    {
        let state_clone = state.clone();
        let ttl_interval = config.ttl_interval;
        tokio::spawn(async move {
            server::ttl_worker::run_ttl_loop(state_clone, ttl_interval).await;
        });
    }

    // A seal the last stop cut short is taken up: beside the service, since
    // it may set much aside.
    if config.replication {
        let state = state.clone();
        tokio::task::spawn_blocking(move || state.storage.complete_waiting_seals());
    }

    // Replication between databases: the pullers read the peers' journals,
    // and the replication port serves this database's to them.
    if let Some(identity) = pullers_identity {
        replication::puller::spawn(state.clone(), identity);
    }
    if let (Some(identity), Some(bind)) = (&port_identity, &config.replication_bind) {
        let address = replication_address(bind, config.replication_port);
        let listener = tokio::net::TcpListener::bind(&address)
            .await
            .expect("Failed to bind the replication port");
        replication::listener::serve(state.clone(), identity, listener)
            .expect("Failed to start the replication port");
        info!(addr = %address, certificate = %identity.fingerprint, "Replication port listening");
    }

    let app = build_router(state);

    let addr = format!("{}:{}", config.bind, config.port);

    if config.verbose {
        info!(log_file = %config.log_file, "Verbose mode: per-request logs shown in terminal and written to file");
    } else {
        info!("Per-request logging disabled (enable with --verbose)");
    }

    if config.tls {
        // rustls only auto-selects its CryptoProvider when exactly one provider
        // feature is enabled process-wide. Dev-dependency feature unification
        // (cargo test / bench / --all-targets builds) can compile rustls with a
        // second provider, which panics here at TLS init. Install ours
        // explicitly so the binary never depends on which cargo invocation
        // produced it.
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .expect("rustls CryptoProvider installed twice");

        let (cert_path, key_path) = resolve_tls_paths(&config);
        let scheme = "https";
        info!(addr = %addr, scheme = scheme, cert = %cert_path, "Starting WardSONDB with TLS");

        let tls_config =
            axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path)
                .await
                .expect("Failed to load TLS certificate/key");

        let bind_addr: std::net::SocketAddr = addr.parse().expect("Invalid bind address");
        axum_server::bind(bind_addr)
            .acceptor(Keyless::over(RustlsAcceptor::new(tls_config), KEYLESS_FOR))
            .serve(app.into_make_service())
            .await
            .expect("Server error");
    } else {
        info!(addr = %addr, "Starting WardSONDB");

        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .and_then(|listener| listener.into_std())
            .expect("Failed to bind address");

        axum_server::from_tcp(listener)
            .expect("Failed to take the listener")
            .acceptor(Keyless::over(DefaultAcceptor::new(), KEYLESS_FOR))
            .serve(app.into_make_service())
            .await
            .expect("Server error");
    }
}

/// The replication port's address: an IPv6 address is given with or
/// without its brackets.
fn replication_address(bind: &str, port: u16) -> String {
    match bind.parse::<std::net::IpAddr>() {
        Ok(address) => std::net::SocketAddr::new(address, port).to_string(),
        Err(_) => format!("{bind}:{port}"),
    }
}

fn load_api_keys(config: &Config) -> Vec<String> {
    let mut keys: Vec<String> = config.api_keys.clone();

    if let Some(path) = &config.api_key_file {
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                for line in contents.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty()
                        && !trimmed.starts_with('#')
                        && !keys.contains(&trimmed.to_string())
                    {
                        keys.push(trimmed.to_string());
                    }
                }
            }
            Err(e) => {
                warn!(path = path, error = %e, "Failed to read API key file");
            }
        }
    }

    keys
}

fn resolve_tls_paths(config: &Config) -> (String, String) {
    if let (Some(cert), Some(key)) = (&config.tls_cert, &config.tls_key) {
        return (cert.clone(), key.clone());
    }

    // Auto-generate self-signed certificate
    let tls_dir = Path::new(&config.data_dir).join("tls");
    let cert_path = tls_dir.join("cert.pem");
    let key_path = tls_dir.join("key.pem");

    // Reuse existing certs if already generated
    if cert_path.exists() && key_path.exists() {
        info!("Reusing existing self-signed certificate");
        return (
            cert_path.to_string_lossy().to_string(),
            key_path.to_string_lossy().to_string(),
        );
    }

    info!("Generating self-signed TLS certificate");
    std::fs::create_dir_all(&tls_dir).expect("Failed to create TLS directory");

    let params = self_signed_params();
    let key_pair = rcgen::KeyPair::generate().expect("Failed to generate key pair");
    let cert = params
        .self_signed(&key_pair)
        .expect("Failed to generate self-signed certificate");

    std::fs::write(&cert_path, cert.pem()).expect("Failed to write certificate");
    std::fs::write(&key_path, key_pair.serialize_pem()).expect("Failed to write private key");

    info!(
        cert = %cert_path.display(),
        key = %key_path.display(),
        "Self-signed certificate generated (valid 365 days)"
    );

    (
        cert_path.to_string_lossy().to_string(),
        key_path.to_string_lossy().to_string(),
    )
}

/// The self-signed certificate: `localhost`, `0.0.0.0` and `127.0.0.1` as
/// its names, valid for 365 days from the day it is generated. The date
/// was a literal before (2027-03-09), so a certificate generated after it
/// was born expired.
fn self_signed_params() -> rcgen::CertificateParams {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .expect("Failed to create certificate params");
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress(std::net::IpAddr::V4(
            std::net::Ipv4Addr::new(0, 0, 0, 0),
        )));
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress(std::net::IpAddr::V4(
            std::net::Ipv4Addr::new(127, 0, 0, 1),
        )));
    let (year, month, day) = a_year_from_today();
    params.not_after = rcgen::date_time_ymd(year, month, day);
    params
}

/// The calendar day 365 days from now, UTC, as rcgen's `date_time_ymd`
/// takes it.
fn a_year_from_today() -> (i32, u8, u8) {
    use chrono::Datelike;
    let day = (chrono::Utc::now() + chrono::Duration::days(365)).date_naive();
    (day.year(), day.month() as u8, day.day() as u8)
}

/// Rebuild scan accelerator from all existing collections using batched iteration.
/// Peak memory: ~BATCH_SIZE documents instead of all documents.
fn rebuild_all_accelerators(storage: &Storage) {
    const BATCH_SIZE: usize = 10_000;

    // Hooks queue their deltas from here until finish_rebuild drains them —
    // the maps are cleared and re-filled without live writers in them.
    storage.scan_accelerator.begin_rebuild();

    // Listed behind that: a collection that is made from here on has all of
    // its writes in the queue. One that is being dropped is listed too, as
    // `_meta` has it: its drop is in the queue, or fails, and it is there
    // again with its documents.
    let collections = match storage.collection_names() {
        Ok(c) => c,
        Err(e) => return give_up_the_rebuild(storage, "", &e.to_string()),
    };

    // Re-create columns after the clear
    let fields = storage.scan_accelerator.config_read().bitmap_fields.clone();
    if !fields.is_empty() {
        storage.scan_accelerator.configure_fields(fields);
    }

    let start = std::time::Instant::now();
    let mut total_docs: usize = 0;

    for col in &collections {
        if storage.scan_accelerator.is_over_budget() {
            break; // it holds nothing any more, and says so itself
        }
        let docs_partition = match storage.get_docs_partition(col) {
            Ok(p) => p,
            Err(e) => return give_up_the_rebuild(storage, col, &e.to_string()),
        };
        use engine::backend::StorageBackend;
        let mut batch: Vec<(String, serde_json::Value)> = Vec::with_capacity(BATCH_SIZE);

        // One that is there and does not parse would be in no column, and the
        // answers by them would lack it.
        let mut unread: Option<error::AppError> = None;
        let scan = storage.engine.scan_full(&docs_partition, &mut |_, value| {
            let doc = match engine::document::read_stored(value) {
                Ok(doc) => doc,
                Err(e) => {
                    unread = Some(e);
                    return std::ops::ControlFlow::Break(());
                }
            };
            if let Some(id) = doc.get("_id").and_then(|v| v.as_str()) {
                batch.push((id.to_string(), doc));
            }
            if batch.len() >= BATCH_SIZE {
                total_docs += batch.len();
                storage.scan_accelerator.rebuild_batch(col, &batch);
                batch.clear();
                if storage.scan_accelerator.is_over_budget() {
                    return std::ops::ControlFlow::Break(());
                }
            }
            std::ops::ControlFlow::Continue(())
        });
        if let Some(e) = scan.err().map(error::AppError::from).or(unread) {
            return give_up_the_rebuild(storage, col, &e.to_string());
        }
        if !batch.is_empty() {
            total_docs += batch.len();
            storage.scan_accelerator.rebuild_batch(col, &batch);
        }
    }

    info!(
        docs = total_docs,
        elapsed_ms = start.elapsed().as_millis(),
        "Scan accelerator rebuilt (batched)"
    );
    storage.scan_accelerator.finish_rebuild();
}

/// A collection could not be read for the rebuild, or (`""`) the list of
/// them. Without it the accelerator would answer as if it were empty: it is
/// off until the next start.
fn give_up_the_rebuild(storage: &Storage, collection: &str, why: &str) {
    warn!(
        collection,
        error = why,
        "The scan accelerator is off until the next start: this collection could not be read for its rebuild"
    );
    storage.scan_accelerator.turn_off();
    storage.scan_accelerator.finish_rebuild();
}

/// Check the OS file descriptor limit and warn if too low.
/// fjall opens file handles for each SST segment and will hit "Too many open files"
/// past ~900K documents if the limit is too low (macOS default: 256, Linux: 1024).
fn check_file_descriptor_limit() {
    const MIN_RECOMMENDED: u64 = 4096;

    let mut rlim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };

    let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
    if ret != 0 {
        warn!("Could not check file descriptor limit (getrlimit failed)");
        return;
    }

    let current = rlim.rlim_cur;
    let max = rlim.rlim_max;

    info!(
        current = current,
        max = max,
        "File descriptor limit (ulimit -n)"
    );

    if current < MIN_RECOMMENDED {
        // Attempt to raise to min(max, MIN_RECOMMENDED)
        let target = if max >= MIN_RECOMMENDED || max == libc::RLIM_INFINITY {
            MIN_RECOMMENDED
        } else {
            max
        };

        let new_rlim = libc::rlimit {
            rlim_cur: target,
            rlim_max: max,
        };
        let raise_ret = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new_rlim) };
        if raise_ret == 0 && target >= MIN_RECOMMENDED {
            info!(
                from = current,
                to = target,
                "Raised file descriptor limit automatically"
            );
        } else {
            warn!(
                current = current,
                recommended = MIN_RECOMMENDED,
                "Low file descriptor limit — fjall may crash with 'Too many open files' \
                 at large document counts. Fix: ulimit -n 65536"
            );
        }
    }
}

/// Resolve the bitmap memory limit from the CLI flag.
/// 0 = auto: min(4GB, 10% of system RAM).
fn resolve_bitmap_memory_limit(configured_mb: u64) -> u64 {
    if configured_mb > 0 {
        let bytes = configured_mb * 1024 * 1024;
        info!(
            bitmap_memory_mb = configured_mb,
            "Bitmap memory budget set (explicit)"
        );
        return bytes;
    }
    let four_gb: u64 = 4 * 1024 * 1024 * 1024;
    let budget = match system_ram_bytes() {
        Some(ram) => std::cmp::min(four_gb, ram / 10),
        None => four_gb,
    };
    info!(
        bitmap_memory_mb = budget / (1024 * 1024),
        "Bitmap memory budget set (auto)"
    );
    budget
}

/// Detect total system RAM in bytes.
fn system_ram_bytes() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        use std::mem;
        let mut size: u64 = 0;
        let mut len = mem::size_of::<u64>();
        let mut mib: [libc::c_int; 2] = [libc::CTL_HW, libc::HW_MEMSIZE];
        let ret = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                &mut size as *mut u64 as *mut libc::c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if ret == 0 && size > 0 {
            return Some(size);
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(contents) = std::fs::read_to_string("/proc/meminfo") {
            for line in contents.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    let rest = rest.trim();
                    if let Some(kb_str) = rest.strip_suffix("kB")
                        && let Ok(kb) = kb_str.trim().parse::<u64>()
                    {
                        return Some(kb * 1024);
                    }
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::storage::MemoryConfig;

    /// The collections are listed once the rebuild has begun. One that is
    /// made before that and behind the list was in no part of the
    /// accelerator: its hooks ran before the maps were emptied, and nobody
    /// read it.
    #[test]
    fn a_rebuild_lists_the_collections_once_it_has_begun() {
        use std::sync::atomic::Ordering;
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        let accelerator = &storage.scan_accelerator;
        accelerator.configure_fields(vec!["kind".to_string()]);
        accelerator.set_ready(true);
        storage.create_collection("early").unwrap();
        let go = accelerator.before_a_hook.the_next();
        std::thread::scope(|scope| {
            // A rebuild begins once the hooks under way are through.
            let doc = serde_json::json!({"kind": "x"});
            scope.spawn(|| storage.insert_document("early", doc).unwrap());
            accelerator.before_a_hook.wait_for_one();
            scope.spawn(|| rebuild_all_accelerators(&storage));
            while accelerator.is_ready() {
                std::thread::yield_now();
            }
            storage.create_collection("late").unwrap();
            let mut batch = storage.write_batch();
            batch
                .insert(
                    &storage.get_docs_partition("late").unwrap(),
                    b"d",
                    br#"{"_id": "d", "kind": "x"}"#,
                )
                .unwrap();
            storage.commit_batch(batch).unwrap();
            go.store(true, Ordering::Release);
        });
        for collection in ["early", "late"] {
            let held = accelerator.count_by_field(collection, "kind", None);
            assert_eq!(held, Some(vec![("sx".to_string(), 1)]), "{collection}");
        }
    }

    /// A collection whose drop is under way is read for the rebuild as well.
    /// Where the drop fails the collection is there again, and the
    /// accelerator, which answers for the whole of it, held none of its
    /// documents.
    #[test]
    fn a_rebuild_holds_a_collection_whose_drop_fails_beside_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        let accelerator = &storage.scan_accelerator;
        accelerator.configure_fields(vec!["kind".to_string()]);
        accelerator.set_ready(true);
        for name in ["kept", "goes"] {
            storage.create_collection(name).unwrap();
            let doc = serde_json::json!({"kind": "x"});
            storage.insert_document(name, doc).unwrap();
        }
        // As a drop has it until its commit.
        storage.dropping.write().insert("kept".to_string());
        storage.collections.write().remove("kept");
        rebuild_all_accelerators(&storage);
        storage.dropping.write().remove("kept");
        let held = |name: &str| accelerator.count_by_field(name, "kind", None);
        assert_eq!(held("kept"), Some(vec![("sx".to_string(), 1)]));
        // One whose drop goes through is taken out behind the rebuild.
        storage.drop_collection("goes").unwrap();
        assert_eq!(held("goes"), Some(vec![]));
    }

    /// A document that does not parse is in no column. A rebuild that passed
    /// over it left an accelerator that answered without it, and for the whole
    /// of its collection: it is off, and a scan says what does not read.
    #[test]
    fn a_rebuild_that_cannot_read_a_document_leaves_the_accelerator_off() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        let accelerator = &storage.scan_accelerator;
        accelerator.configure_fields(vec!["kind".to_string()]);
        storage.create_collection("c").unwrap();
        for id in ["d0", "d1"] {
            let doc = serde_json::json!({"_id": id, "kind": "x"});
            storage.insert_document("c", doc).unwrap();
        }
        rebuild_all_accelerators(&storage);
        assert!(accelerator.is_ready());
        let mut batch = storage.write_batch();
        let docs = storage.get_docs_partition("c").unwrap();
        batch.insert(&docs, b"d1", b"{\"kind\": \"x").unwrap();
        storage.commit_batch(batch).unwrap();
        rebuild_all_accelerators(&storage);
        assert!(!accelerator.is_ready());
        let by_kind = serde_json::json!({"filter": {"kind": "x"}});
        let by_kind = serde_json::from_value(by_kind).unwrap();
        let by_kind = query::parser::parse_query(by_kind, 100, "c").unwrap();
        let answer = query::executor::execute_query(&storage, "c", &by_kind);
        assert!(matches!(answer, Err(error::AppError::Internal(_))));
    }

    /// The self-signed certificate's window ends a year from the day it is
    /// generated, never on a date written into the source.
    #[test]
    fn the_self_signed_certificate_is_valid_for_a_year_from_today() {
        let before = a_year_from_today();
        let params = self_signed_params();
        let after = a_year_from_today();
        let ends_on = |(y, m, d): (i32, u8, u8)| rcgen::date_time_ymd(y, m, d);
        // `before` and `after` differ only across a midnight between them.
        assert!(
            params.not_after == ends_on(before) || params.not_after == ends_on(after),
            "not_after {:?} is not a year from today",
            params.not_after
        );
        assert!(params.not_after > rcgen::date_time_ymd(2027, 3, 9) || before.0 < 2026);
        assert_eq!(params.subject_alt_names.len(), 3);
    }

    #[test]
    fn the_replication_ports_address_takes_an_ipv6_address_with_or_without_brackets() {
        assert_eq!(replication_address("192.0.2.7", 8081), "192.0.2.7:8081");
        assert_eq!(replication_address("::", 8081), "[::]:8081");
        assert_eq!(
            replication_address("2001:db8::7", 8081),
            "[2001:db8::7]:8081"
        );
        assert_eq!(replication_address("[::]", 8081), "[::]:8081");
        assert_eq!(
            replication_address("replica-one.example", 3),
            "replica-one.example:3"
        );
    }
}
