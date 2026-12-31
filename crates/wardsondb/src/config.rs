use clap::Parser;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "wardsondb",
    version,
    about = "A high-performance JSON document database",
    after_help = "FILE DESCRIPTORS:\n  \
        WardSONDB requires a high file descriptor limit for production use.\n  \
        macOS defaults to 256, Linux to 1024 — both are too low.\n  \
        Set before launching: ulimit -n 65536\n  \
        Example: ulimit -n 65536 && wardsondb --storage-engine rocksdb --tls"
)]
pub struct Config {
    /// Listen port
    #[arg(short, long, default_value = "8080")]
    pub port: u16,

    /// Address to listen on; `127.0.0.1` keeps the server off the network
    #[arg(long, default_value = "0.0.0.0")]
    pub bind: String,

    /// Data directory
    #[arg(short, long, default_value = "./data")]
    pub data_dir: String,

    /// Storage engine: `rocksdb` or `fjall` (required — no default).
    /// The data directory is locked to its first engine via a `.engine` marker
    /// file; switching engines on existing data is a startup error.
    #[arg(long, required = true, value_parser = ["rocksdb", "fjall"])]
    pub storage_engine: String,

    /// Log level: trace|debug|info|warn|error
    #[arg(short, long, default_value = "info")]
    pub log_level: String,

    /// Log file path (written via a non-blocking appender; if the path can't
    /// be opened the server warns and runs without file logging)
    #[arg(long, default_value = "wardsondb.log")]
    pub log_file: String,

    /// Enable per-request logging (terminal AND file). Off by default:
    /// always-on request logs grow without bound over long uptimes.
    #[arg(short, long, default_value_t = false)]
    pub verbose: bool,

    /// Enable TLS (HTTPS)
    #[arg(long, default_value_t = false)]
    pub tls: bool,

    /// Path to PEM certificate file (auto-generated if --tls without this)
    #[arg(long)]
    pub tls_cert: Option<String>,

    /// Path to PEM private key file (auto-generated if --tls without this)
    #[arg(long)]
    pub tls_key: Option<String>,

    /// TTL cleanup interval in seconds
    #[arg(long, default_value = "60")]
    pub ttl_interval: u64,

    /// API key for authentication (can be specified multiple times)
    #[arg(long = "api-key")]
    pub api_keys: Vec<String>,

    /// File containing API keys, one per line (lines starting with # are comments)
    #[arg(long = "api-key-file")]
    pub api_key_file: Option<String>,

    /// Query timeout in seconds (0 = no timeout)
    #[arg(long, default_value = "30")]
    pub query_timeout: u64,

    /// Maximum allowed query `limit` (results clamped silently if exceeded)
    #[arg(long, default_value = "100000")]
    pub max_query_limit: u64,

    /// Maximum HTTP request body size in MiB (bulk inserts must fit within it;
    /// oversized requests get 413 DOCUMENT_TOO_LARGE)
    #[arg(long, default_value = "64")]
    pub max_body_mb: u64,

    /// Make /_metrics endpoint publicly accessible (bypasses auth)
    #[arg(long, default_value_t = false)]
    pub metrics_public: bool,

    /// Cache size in MiB (block + blob cache shared across all partitions)
    #[arg(long, default_value = "64")]
    pub cache_size_mb: u64,

    /// Max write buffer size in MiB (total across all partitions)
    #[arg(long, default_value = "64")]
    pub write_buffer_mb: u64,

    /// Max memtable size in MiB (per partition, triggers flush when exceeded)
    #[arg(long, default_value = "8")]
    pub memtable_mb: u32,

    /// Number of background flush worker threads
    #[arg(long, default_value = "2")]
    pub flush_workers: usize,

    /// Number of background compaction worker threads
    #[arg(long, default_value = "2")]
    pub compaction_workers: usize,

    /// Room in MiB that the data directory's filesystem has to have for a
    /// write that adds to it: below it such a write is a 507, below half of it
    /// a change of a document too, and reads and deletes go on (0 = no floor)
    #[arg(long, default_value = "256")]
    pub min_free_mb: u64,

    /// Comma-separated list of fields to track with bitmap indexes (empty: none;
    /// the log suggests some)
    #[arg(long, default_value = "")]
    pub bitmap_fields: String,

    /// Maximum distinct values per bitmap column before disabling (default: 1000)
    #[arg(long, default_value = "1000")]
    pub bitmap_max_cardinality: u32,

    /// Number of inserts to sample for auto-detection of bitmap fields (default: 10000)
    #[arg(long, default_value = "10000")]
    pub bitmap_sample_size: u32,

    /// Maximum memory for bitmap scan accelerator in MiB (0 = auto: min(4096, 10% system RAM))
    #[arg(long, default_value = "0")]
    pub bitmap_memory_mb: u64,

    /// Disable the scan accelerator entirely
    #[arg(long, default_value_t = false)]
    pub no_bitmap: bool,

    /// Enable replication: a collection can be replicated, and the
    /// replication routes answer. Without it they answer 404, and a
    /// collection that was replicated before takes no write.
    #[arg(long, default_value_t = false)]
    pub replication: bool,

    /// Address the replication port listens on: where this database
    /// serves its journals to its peers. Without it there is no such
    /// port, and the database is read by none.
    #[arg(long, requires_all = ["replication", "replication_cert", "replication_key"])]
    pub replication_bind: Option<String>,

    /// Port of the replication port
    #[arg(long, default_value = "8081")]
    pub replication_port: u16,

    /// Path to the PEM certificate this database shows on the replication
    /// port and to the peers it reads from. Without it nothing is read
    /// from a peer.
    #[arg(long, requires_all = ["replication", "replication_key"])]
    pub replication_cert: Option<String>,

    /// Path to the PEM private key of that certificate
    #[arg(long, requires_all = ["replication", "replication_cert"])]
    pub replication_key: Option<String>,

    /// Path to the PEM certificate this database shows to the peers it
    /// reads from, where that is another one than the replication port's.
    /// Without it the pullers show `--replication-cert`.
    #[arg(long, requires_all = ["replication", "replication_client_key"])]
    pub replication_client_cert: Option<String>,

    /// Path to the PEM private key of that certificate
    #[arg(long, requires_all = ["replication", "replication_client_cert"])]
    pub replication_client_key: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bind_address_defaults_to_every_interface_and_takes_the_flag() {
        let cfg = Config::try_parse_from(["wardsondb", "--storage-engine", "fjall"]).unwrap();
        assert_eq!(cfg.bind, "0.0.0.0");
        assert_eq!(cfg.port, 8080);

        let cfg = Config::try_parse_from([
            "wardsondb",
            "--storage-engine",
            "fjall",
            "--bind",
            "127.0.0.1",
            "--port",
            "8090",
        ])
        .unwrap();
        assert_eq!(cfg.bind, "127.0.0.1");
        assert_eq!(cfg.port, 8090);
    }

    #[test]
    fn the_replication_port_needs_replication_and_a_certificate_with_its_key() {
        let parse = |more: &[&str]| {
            let base = ["wardsondb", "--storage-engine", "fjall"];
            Config::try_parse_from(base.iter().chain(more).copied())
        };
        let cert = ["--replication-cert", "c.pem"];
        let key = ["--replication-key", "k.pem"];
        let bind = ["--replication-bind", "192.0.2.7"];
        let args = |parts: &[&[&'static str]]| -> Vec<&'static str> { parts.concat() };

        let cfg = parse(&args(&[&["--replication"], &bind, &cert, &key])).unwrap();
        assert_eq!(cfg.replication_bind.as_deref(), Some("192.0.2.7"));
        assert_eq!(cfg.replication_port, 8081);
        assert_eq!(cfg.replication_cert.as_deref(), Some("c.pem"));
        assert_eq!(cfg.replication_key.as_deref(), Some("k.pem"));
        // A certificate and its key without the port: the database reads
        // its peers and is read by none.
        let cfg = parse(&args(&[&["--replication"], &cert, &key])).unwrap();
        assert_eq!(cfg.replication_bind, None);
        // The pullers' own certificate, with or without the port's.
        let client = ["--replication-client-cert", "p.pem"];
        let client_key = ["--replication-client-key", "q.pem"];
        let cfg = parse(&args(&[&["--replication"], &client, &client_key])).unwrap();
        assert_eq!(cfg.replication_client_cert.as_deref(), Some("p.pem"));
        assert_eq!(cfg.replication_client_key.as_deref(), Some("q.pem"));
        assert_eq!(cfg.replication_cert, None);
        parse(&args(&[
            &["--replication"],
            &bind,
            &cert,
            &key,
            &client,
            &client_key,
        ]))
        .unwrap();
        // Each without what it needs.
        for incomplete in [
            args(&[&["--replication"], &client]),
            args(&[&["--replication"], &client_key]),
            args(&[&client, &client_key]),
            args(&[&["--replication"], &bind, &client, &client_key]),
            args(&[&bind, &cert, &key]),
            args(&[&["--replication"], &bind, &key]),
            args(&[&["--replication"], &bind, &cert]),
            args(&[&["--replication"], &bind]),
            args(&[&["--replication"], &cert]),
            args(&[&["--replication"], &key]),
            args(&[&cert, &key]),
        ] {
            assert!(parse(&incomplete).is_err(), "{incomplete:?}");
        }
    }

    #[test]
    fn replication_is_off_unless_the_flag_is_given() {
        let cfg = Config::try_parse_from(["wardsondb", "--storage-engine", "fjall"]).unwrap();
        assert!(!cfg.replication);
        let cfg =
            Config::try_parse_from(["wardsondb", "--storage-engine", "fjall", "--replication"])
                .unwrap();
        assert!(cfg.replication);
    }
}
