//! Brain-side glue for embra-guardian-v1. Owns the WardSONDB-backed
//! manifest, the in-OS build environment, boot reconcile, the
//! `/guardian` operator slash-command, and the `guardian_call` /
//! `guardian_list` meta-tool backends. The sandbox/validator/scaffold
//! themselves live in the decoupled `embra-guardian` crate.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use embra_guardian::build::{self, BuildEnv};
use embra_guardian::shipped::ShippedTool;
use embra_guardian::store::{ReplicantRecord, ShippedRecord, ToolDoc, ToolStatus, sha256_hex_bytes};
use embra_guardian::ValidatedModule;
use embra_tools_core::DispatchError;
use serde_json::Value;
use tracing::{error, info, warn};

use crate::config::SystemConfig;
use crate::db::WardsonDbClient;

pub(crate) mod replicant;
mod save;
pub(crate) mod ws;

/// Guardian's writable sub-tree of the workspace (DATA, persists reboots).
/// The write jail fences it for every tool (`jail::GUARDIAN_DIR`).
const GUARDIAN_BASE: &str = "/embra/workspace/.guardian";
/// The ephemeral tmpfs embra-init mounts (`noexec`): a build's `CARGO_HOME`
/// lives there for the build's duration, nowhere a tool can write. On a host
/// without it (development) the system temp directory stands in.
const EPHEMERAL_DIR: &str = "/embra/ephemeral";
/// Prebaked toolchain location (Buildroot package, task #5).
const TOOLCHAIN_BIN: &str = "/opt/rust/bin";
const COLLECTION: &str = "guardian.tools";
/// Brave Search API key, stored host-side on the STATE partition like the
/// other provider credentials (flat 0600 file, same convention as
/// `/embra/state/api_key_anthropic`). NEVER reaches a guest module, the
/// manifest, or the returned envelope — it only ever lives here + in the
/// host-side `BraveSearch` provider.
const BRAVE_KEY_PATH: &str = "/embra/state/api_key_brave";
/// Shipped tools the operator deleted, one name per line. STATE, so the
/// decline survives an image rebuild. `ensure_shipped_tools` skips a name
/// listed here; a record under that name always wins over the list.
const DECLINED_PATH: &str = "/embra/state/guardian_declined";

fn base() -> &'static Path {
    Path::new(GUARDIAN_BASE)
}

fn ephemeral_root() -> PathBuf {
    let dir = Path::new(EPHEMERAL_DIR);
    if dir.is_dir() { dir.to_path_buf() } else { std::env::temp_dir() }
}

/// The build environment of one tool (#12): the pinned toolchain; a
/// `CARGO_HOME` of its own on the ephemeral tmpfs, which `build::build`
/// creates and removes and runs cargo in, so cargo's configuration
/// discovery meets no directory a tool can write; and the shared target
/// directory on DATA, where the artifact must survive a reboot — fenced
/// from the tools by the write jail and verified by `artifact_check` at
/// boot.
fn build_env(name: &str) -> BuildEnv {
    BuildEnv {
        toolchain_bin: PathBuf::from(TOOLCHAIN_BIN),
        cargo_home: build::fresh_cargo_home(&ephemeral_root(), name),
        target_dir: base().join("target"),
    }
}

/// Whether the bytes on DATA are the artifact the record names (#12): the
/// target directory is under the workspace, so what loads at boot is what
/// a build produced, by hash, and never a file put there by other means. A
/// record from before the hash was kept is not loaded either;
/// `/guardian rebuild` records one.
fn artifact_check(doc: &ToolDoc, wasm: &[u8]) -> Result<(), String> {
    match &doc.artifact_sha256 {
        None => Err("was built before artifacts were recorded, so its bytes cannot be checked".to_string()),
        Some(expected) if *expected == sha256_hex_bytes(wasm) => Ok(()),
        Some(_) => Err("is not the one the record names (sha256 differs)".to_string()),
    }
}

/// Pinned toolchain version, written into the rootfs by the Buildroot
/// package. Used to detect a toolchain bump (forces re-define/rebuild).
pub fn toolchain_version() -> String {
    let v = std::fs::read_to_string("/opt/rust/RUST_VERSION")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if v.is_empty() {
        "unknown".to_string()
    } else {
        v
    }
}

fn reserved_names() -> Vec<&'static str> {
    crate::tools::registry::all_descriptors()
        .map(|d| d.name)
        .collect()
}

fn artifact_path(name: &str) -> PathBuf {
    base()
        .join("target/wasm32-unknown-unknown/release")
        .join(format!("{name}.wasm"))
}

/// Whether a tool on record can run right now and, when it cannot, why.
/// A record alone does not say: boot reconcile leaves a `Ready` tool out
/// of the overlay when the image's toolchain has moved on, and the record
/// keeps reading `ready`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Availability {
    /// In the overlay.
    Callable,
    /// `Ready` on record, built by a toolchain this image no longer carries.
    ToolchainMismatch { built_with: String, current: String },
    /// `Ready` on record and the toolchain matches, but the build artifact
    /// is missing or did not load.
    ArtifactNotLoaded,
    /// A proposal the operator has not approved.
    Proposed,
    Building,
    Failed,
}

fn availability(doc: &ToolDoc, current_toolchain: &str, loaded: bool) -> Availability {
    if loaded {
        return Availability::Callable;
    }
    match doc.status {
        ToolStatus::Ready if doc.toolchain_version != current_toolchain => {
            Availability::ToolchainMismatch {
                built_with: doc.toolchain_version.clone(),
                current: current_toolchain.to_string(),
            }
        }
        ToolStatus::Ready => Availability::ArtifactNotLoaded,
        ToolStatus::Proposed => Availability::Proposed,
        ToolStatus::Building => Availability::Building,
        ToolStatus::Failed => Availability::Failed,
    }
}

/// The operator command that brings a built-but-unloaded tool back.
fn remedy(name: &str) -> String {
    format!("/guardian rebuild {name}")
}

impl Availability {
    /// Why the tool cannot run and what changes that — one sentence, read
    /// by the operator and by the model alike (the model relays the
    /// command; it cannot run one). `None` when the tool is callable.
    fn note(&self, name: &str) -> Option<String> {
        match self {
            Availability::Callable => None,
            Availability::ToolchainMismatch { built_with, current } => Some(format!(
                "not loaded: built with toolchain {built_with}, this OS image carries \
                 {current}. Operator: {}.",
                remedy(name)
            )),
            Availability::ArtifactNotLoaded => Some(format!(
                "not loaded: the build artifact is missing, is not the one on record or did not \
                 load. Operator: {}.",
                remedy(name)
            )),
            Availability::Proposed => Some(format!(
                "a proposal awaiting the operator: /guardian approve {name} builds it, \
                 /guardian reject {name} discards it."
            )),
            Availability::Building => Some("build in progress.".to_string()),
            Availability::Failed => Some(format!(
                "the last build failed — /guardian status {name} shows the log. Operator: {} \
                 retries it.",
                remedy(name)
            )),
        }
    }
}

/// [`availability`] for a record, against this boot's toolchain and overlay.
fn availability_now(doc: &ToolDoc) -> Availability {
    let loaded = embra_guardian::runtime().is_some_and(|rt| rt.get(&doc.name).is_some());
    availability(doc, &toolchain_version(), loaded)
}

/// Read the Brave Search API key from STATE. `None` ⇒ not set; the
/// `web_search` capability then degrades to a structured "not configured"
/// envelope rather than failing the call.
pub(crate) fn read_brave_key() -> Option<String> {
    read_key_at(Path::new(BRAVE_KEY_PATH))
}

fn read_key_at(stored: &Path) -> Option<String> {
    std::fs::read_to_string(stored)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// ── persistence (one doc per tool, _id == name) ──

async fn upsert(db: &WardsonDbClient, doc: &ToolDoc) -> Result<(), String> {
    let v = doc.to_value();
    // Update-first, write-fallback — same idempotent pattern as
    // tools::registry::write_snapshot (WardSONDB honors the supplied _id).
    match db.update(COLLECTION, &doc.name, &v).await {
        Ok(()) => Ok(()),
        Err(_) => db.write(COLLECTION, &v).await.map(|_| ()).map_err(|e| e.to_string()),
    }
}

/// The record of `name`, or none where there is none. A read that failed
/// and a record that does not read are errors, in words for whoever asked:
/// taken for "no such tool", one had the shipped module installed over the
/// operator's own, whose source was lost, and a proposal take a working
/// tool's name.
async fn load_doc(db: &WardsonDbClient, name: &str) -> Result<Option<ToolDoc>, String> {
    let record = match db.read(COLLECTION, name).await {
        Ok(record) => record,
        Err(e) if crate::db::error::is_not_found(&e) => return Ok(None),
        Err(e) => return Err(format!("guardian: the record of '{name}' could not be read ({e})")),
    };
    ToolDoc::from_value(&record).map(Some).map_err(|e| format!("guardian: the record of '{name}' does not read ({e})"))
}

/// Every tool on record, by name. The ids of this collection are the tool
/// names, so name order is the order an unsorted query returned.
async fn all_docs(db: &WardsonDbClient) -> Result<Vec<ToolDoc>, String> {
    let records = match db.fetch_collection(COLLECTION).await {
        Ok(records) => records,
        // No tool was ever defined.
        Err(e) if crate::db::error::is_not_found(&e) => Vec::new(),
        Err(e) => return Err(format!("guardian: the tools on record could not be read ({e})")),
    };
    let mut docs: Vec<ToolDoc> = records
        .iter()
        .filter_map(|record| {
            ToolDoc::from_value(record)
                .inspect_err(|e| warn!("guardian: the record of '{}' does not read and is left out: {e}", record["_id"].as_str().unwrap_or("?")))
                .ok()
        })
        .collect();
    docs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(docs)
}

// ── boot reconcile ──

/// Initialize the runtime overlay and load previously-built artifacts for
/// `Ready` tools whose toolchain still matches. Missing/stale/foreign-
/// toolchain tools are logged and left out (`/guardian rebuild` brings
/// them back) — boot is never blocked on a compile.
pub async fn reconcile_on_boot(db: &WardsonDbClient) -> anyhow::Result<()> {
    let tv = toolchain_version();
    let rt = embra_guardian::overlay::init(tv.clone())
        .map_err(|e| anyhow::anyhow!("guardian overlay init: {e}"))?;
    for sub in ["", "target", "tools"] {
        let _ = std::fs::create_dir_all(base().join(sub));
    }
    // The cargo home moved to the ephemeral tmpfs (`build_env`); the one an
    // earlier build left on DATA is removed, configuration and all.
    let _ = std::fs::remove_dir_all(base().join("cargo-home"));

    let docs = all_docs(db).await.map_err(|why| anyhow::anyhow!(why))?;
    let total = docs.len();
    let mut loaded = 0usize;
    for doc in docs {
        if doc.status == ToolStatus::Building {
            // No build outlives the brain process, so a record still
            // reading `building` at boot has lost its build. Left alone it
            // would answer "already building" to every rebuild.
            warn!(
                "guardian: '{}' was building when the brain last stopped — marked failed; {}",
                doc.name,
                remedy(&doc.name)
            );
            let mut d = doc.clone();
            d.status = ToolStatus::Failed;
            d.build_log_tail =
                format!("build interrupted by a restart — {} retries it", remedy(&doc.name));
            d.updated_at = chrono::Utc::now().to_rfc3339();
            if let Err(e) = upsert(db, &d).await {
                error!("guardian: failed to persist status for '{}': {e}", doc.name);
            }
            continue;
        }
        if doc.status != ToolStatus::Ready {
            continue;
        }
        if doc.toolchain_version != tv {
            warn!(
                "guardian: '{}' built with toolchain {} (now {}) — not loaded; {}",
                doc.name,
                doc.toolchain_version,
                tv,
                remedy(&doc.name)
            );
            continue;
        }
        match std::fs::read(artifact_path(&doc.name)) {
            Ok(wasm) => match artifact_check(&doc, &wasm) {
                Ok(()) => match rt.compile_insert(
                    &doc.name,
                    &doc.description,
                    doc.input_schema.clone(),
                    doc.caps.clone(),
                    &wasm,
                ) {
                    Ok(()) => loaded += 1,
                    Err(e) => warn!("guardian: compiling '{}' failed: {e}", doc.name),
                },
                Err(why) => warn!(
                    "guardian: artifact for '{}' {why} — not loaded; {}",
                    doc.name,
                    remedy(&doc.name)
                ),
            },
            Err(_) => warn!(
                "guardian: artifact for '{}' missing — not loaded; {}",
                doc.name,
                remedy(&doc.name)
            ),
        }
    }
    info!("guardian: reconcile loaded {loaded}/{total} ready tool(s)");
    Ok(())
}

// ── /guardian operator slash-command ──

/// Handle `/guardian <subcommand> …`. `define`'s payload is everything
/// after the first whitespace (the console sends `define\n<module>`).
/// Returns a message for the operator (the gRPC arm sends it as a
/// SystemMessage); never feeds a synthetic model turn.
/// `stopped` resolves when the operator stops the command. `define` and
/// `approve` ask the model for the replicant check, and wait for it no
/// longer than that: a stop leaves the tool as it was. A caller with no
/// stop to offer passes `std::future::pending()`.
pub async fn handle_guardian_slash(
    args: &str,
    db: &Arc<WardsonDbClient>,
    stopped: impl std::future::Future<Output = ()>,
) -> String {
    let (sub, rest) = match args.split_once(char::is_whitespace) {
        Some((a, b)) => (a.trim(), b.trim_start()),
        None => (args.trim(), ""),
    };
    match sub {
        "define" => define(db, rest, stopped).await,
        "approve" => approve(db, rest.trim(), stopped).await,
        "reject" => reject(db, rest.trim()).await,
        "list" => list_human(db).await,
        "status" => match load_doc(db, rest.trim()).await {
            Err(why) => why,
            Ok(Some(d)) => {
                let mut out = status_human(&d, &availability_now(&d));
                let takes_secrets = |c: &String| {
                    c == embra_guardian::abi::CAP_HTTP_REQUEST || c == embra_guardian::abi::CAP_WEBSOCKET
                };
                if d.caps.iter().any(takes_secrets) {
                    let line = match crate::config::config_if_set_up(db).await {
                        Err(e) => format!("secrets: the configuration could not be read ({e})"),
                        Ok(cfg) => match cfg.and_then(|cfg| cfg.guardian_secrets).filter(|secrets| !secrets.is_empty()) {
                            None => "secrets: none stored (/guardian secret <host> <header> <value>)".to_string(),
                            Some(secrets) => {
                                format!("secrets: for {} (names only; values never shown)", secrets.keys().cloned().collect::<Vec<_>>().join(", "))
                            }
                        },
                    };
                    out = out.replacen("--- build log tail ---", &format!("{line}\n--- build log tail ---"), 1);
                }
                if d.caps.iter().any(|c| c == embra_guardian::abi::CAP_WEBSOCKET) {
                    let open = ws::registry()
                        .list_all()
                        .iter()
                        .filter(|(tool, info)| *tool == d.name && !info.closed)
                        .count();
                    let line = format!("connections: {open} open (/guardian connections)");
                    out = out.replacen("--- build log tail ---", &format!("{line}\n--- build log tail ---"), 1);
                }
                out
            }
            Ok(None) => format!("guardian: no such tool '{}'", rest.trim()),
        },
        "show" => match load_doc(db, rest.trim()).await {
            Err(why) => why,
            Ok(Some(d)) => {
                let mut header = String::new();
                if let Some(r) = &d.replicant {
                    header.push_str(&format!(
                        "// replicant check: {} (model {}, judged {})\n",
                        r.verdict, r.model, r.judged_at
                    ));
                    if !r.touched_lines.is_empty() {
                        header.push_str(&format!("//   touched: {}\n", r.touched_lines.join("; ")));
                    }
                    if !r.rationale.is_empty() {
                        header.push_str(&format!("//   rationale: {}\n", r.rationale));
                    }
                }
                // The digest `/guardian approve` binds the approval to
                // (`source_matches`), so the operator can see what was reviewed.
                header.push_str(&format!("// source sha256: {}\n", d.source_sha256));
                format!("{header}// guardian-tool: {}\n{}", d.name, d.source)
            }
            Ok(None) => format!("guardian: no such tool '{}'", rest.trim()),
        },
        "delete" => delete(db, rest.trim()).await,
        "rebuild" => rebuild(db, rest, stopped).await,
        "key" => key_cmd(rest),
        "secret" => secret_cmd(db, rest).await,
        "egress" => egress_cmd(db, rest).await,
        "connections" => connections_cmd(rest),
        "" => "Usage: /guardian-define (paste a module) | /guardian list | \
                /guardian status <name> | /guardian show <name> | \
                /guardian approve <name> | /guardian reject <name> | \
                /guardian rebuild <name> | /guardian rebuild --all | \
                /guardian delete <name> | /guardian key brave <token>|remove | \
                /guardian secret <host> <header> <value> | /guardian egress allow|deny <host> | \
                /guardian connections [close <id>|all]"
            .to_string(),
        other => format!(
            "guardian: unknown subcommand '{other}'. Use list|status|show|approve|reject|\
             rebuild|delete|key|secret|egress|connections, or /guardian-define to paste a module."
        ),
    }
}

/// `/guardian key <provider> [<token>]`. Sets (or, with no token, reports
/// the presence of) a search-provider credential. The token is written to
/// STATE 0600 like the other provider keys and is **never echoed back** —
/// status replies only ever say SET / NOT set. v1 provider: `brave`.
fn key_cmd(rest: &str) -> String {
    key_cmd_at(rest, Path::new(BRAVE_KEY_PATH), &ws::registry())
}

/// `calls` is told of a key that was removed or replaced: a call that runs
/// has the one that was stored when it began.
fn key_cmd_at(rest: &str, stored: &Path, calls: &ws::Registry) -> String {
    let (provider, token) = match rest.split_once(char::is_whitespace) {
        Some((p, t)) => (p.trim(), t.trim()),
        None => (rest.trim(), ""),
    };
    match provider {
        "brave" => {
            if token.is_empty() {
                return if read_key_at(stored).is_some() {
                    "guardian: Brave Search API key is SET — web_search-capable \
                     tools can search. Re-run `/guardian key brave <token>` to \
                     replace it, or `/guardian key brave remove` to remove it."
                        .to_string()
                } else {
                    "guardian: Brave Search API key is NOT set. Set it with \
                     `/guardian key brave <token>` to enable web_search-capable \
                     tools (until then they return a 'not configured' result)."
                        .to_string()
                };
            }
            if !crate::grpc_service::one_word(token) {
                return format!("guardian: not stored: {} The stored key, if there is one, is as it was.", crate::grpc_service::NOT_ONE_WORD);
            }
            if token.eq_ignore_ascii_case("remove") {
                return match std::fs::remove_file(stored) {
                    Ok(()) => {
                        calls.search_key_changed();
                        "guardian: Brave Search API key removed from STATE. \
                         web_search-capable tools return a 'not configured' result."
                            .to_string()
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        "guardian: no Brave Search API key is set, so there is none to remove.".to_string()
                    }
                    Err(e) => format!("guardian: the Brave key was not removed — {e}"),
                };
            }
            match crate::config::write_credential_state(&stored.to_string_lossy(), token) {
                Ok(()) => {
                    calls.search_key_changed();
                    "guardian: Brave Search API key saved (STATE, 0600). \
                     web_search-capable tools can now search."
                        .to_string()
                }
                Err(e) => format!("guardian: could not save Brave key — {e}"),
            }
        }
        "" => "Usage: /guardian key brave <token>  (sets the Brave Search API \
               key; omit the token to check status) | /guardian key brave \
               remove. Brave is the only v1 search provider."
            .to_string(),
        other => {
            format!("guardian: unknown key provider '{other}'. v1 supports: brave.")
        }
    }
}

// ── per-host secrets and the egress allowlist ──
//
// Both live in `config.system` (`guardian_secrets`, `guardian_private_hosts`),
// as `git_tokens` do: no tool returns that document, and a STATE file would
// be one `file_read` away. The request guard injects a secret on a hop whose
// host matches and on no other; the egress guard admits a listed private
// host and refuses loopback whatever the list says.

/// What `/guardian secret …` asks for, parsed without a database.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SecretOp {
    List,
    Show(String),
    RemoveHost(String),
    RemoveHeader(String, String),
    Set { host: String, header: String, value: String },
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// A value typed with surrounding double quotes, as a shell would take it
/// (`Authorization "Bearer <token>"`), without them: a header a secret
/// carries never begins and ends with a quote mark, and stored with them the
/// header failed at the server with nothing said (the verification of
/// 2026-10-24). One matching pair only; anything else is the value as typed.
fn unquoted(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .filter(|inner| !inner.is_empty())
        .unwrap_or(value)
}

/// `secret` | `secret <host>` | `secret <host> remove` |
/// `secret <host> <header> remove` | `secret <host> <header> <value…>`.
/// The value is the rest of the line, spaces included, less one pair of
/// surrounding double quotes (`unquoted`). The host is normalized like a
/// git host (scheme and path off, lowercase, a port kept); the header name
/// is lowercased and must be a token.
fn parse_secret_args(rest: &str) -> Result<SecretOp, String> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Ok(SecretOp::List);
    }
    let (host_raw, after_host) = match rest.split_once(char::is_whitespace) {
        Some((h, r)) => (h, r.trim()),
        None => (rest, ""),
    };
    let host = one_spelling(&crate::tools::engineering::normalize_git_host(host_raw)?);
    if after_host.is_empty() {
        return Ok(SecretOp::Show(host));
    }
    if after_host.eq_ignore_ascii_case("remove") {
        return Ok(SecretOp::RemoveHost(host));
    }
    let (header_raw, value) = match after_host.split_once(char::is_whitespace) {
        Some((h, v)) => (h, unquoted(v.trim())),
        None => (after_host, ""),
    };
    let header = header_raw.to_ascii_lowercase();
    if !is_header_name(&header) {
        return Err(format!("'{header_raw}' is not a valid header name"));
    }
    if value.is_empty() {
        return Err(format!(
            "give the value: /guardian secret {host} {header_raw} <value> (or 'remove')"
        ));
    }
    if value.eq_ignore_ascii_case("remove") {
        return Ok(SecretOp::RemoveHeader(host, header));
    }
    if value.contains(['\r', '\n']) {
        return Err("a header value cannot contain a line break".to_string());
    }
    if is_ipv6(&host) {
        return Err(no_ipv6("a secret for one goes with no request"));
    }
    Ok(SecretOp::Set { host, header, value: value.to_string() })
}

/// The host a secret is stored under: `host` and `host:443` are one place
/// (`embra_guardian::caps::secret_place`), and it is written without the
/// port.
fn one_spelling(host: &str) -> String {
    match embra_guardian::caps::secret_place(host) {
        (name, 443) => name.to_string(),
        _ => host.to_string(),
    }
}

/// Whether a host as the operator types it is an IPv6 address, with its
/// brackets and a port or without.
fn is_ipv6(host: &str) -> bool {
    host.starts_with('[') || host.parse::<std::net::Ipv6Addr>().is_ok()
}

/// The guard opens no URL with such a host
/// (`embra_guardian::caps::check_destination`): `so` is what follows for what
/// the operator typed.
fn no_ipv6(so: &str) -> String {
    format!("a tool opens no URL with an IPv6 address for its host, so {so}: give the host's name")
}

/// The reply to a stored secret: where the request guard will add it. A
/// host stored without a port is port 443 and no other
/// (`embra_guardian::caps::secret_place`), and the reply says so, since a
/// service on another port of the same host needs a secret of its own.
fn secret_stored_reply(host: &str, header: &str) -> String {
    let (name, port) = embra_guardian::caps::secret_place(host);
    format!(
        "guardian: secret stored for {host}: header '{header}' (value not shown). The host \
         adds it to every http_request and every websocket handshake to {name} on port {port}, and to no other port of it \
         (/guardian secret {name}:<port> … stores one for another); a tool never sees it."
    )
}

/// `/guardian secret …`. Values are never echoed: replies name hosts and
/// header names only.
async fn secret_cmd(db: &Arc<WardsonDbClient>, rest: &str) -> String {
    let op = match parse_secret_args(rest) {
        Ok(op) => op,
        Err(e) => return format!("guardian: {e}"),
    };
    let done = crate::config::update(db, |cfg| {
        let mut secrets = cfg.guardian_secrets.clone().unwrap_or_default();
        let reads = matches!(op, SecretOp::List | SecretOp::Show(_));
        let done = secret_step(op, &mut secrets);
        if !reads {
            cfg.guardian_secrets = if secrets.is_empty() { None } else { Some(secrets) };
        }
        done
    })
    .await;
    match done {
        Ok((_, (reply, revoked))) => with_closed(reply, revoked.as_deref(), "the operator removed or replaced the host's secret"),
        Err(why) => config_not_changed(why),
    }
}

/// Why a list of the Guardian's stands as it was.
fn config_not_changed(why: crate::config::UpdateError) -> String {
    match why {
        crate::config::UpdateError::Read(e) => format!("guardian: could not load config — {e}"),
        crate::config::UpdateError::Write(e) => format!("guardian: could not save config — {e}"),
    }
}

/// The stored secrets: host → header name → value.
type HostSecrets = std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

/// What `/guardian secret …` does to the stored secrets, and says; with the
/// host whose secret went or was replaced, to which a connection opened with
/// it is closed.
fn secret_step(op: SecretOp, secrets: &mut HostSecrets) -> (String, Option<String>) {
    // An earlier release kept `host` and `host:443` apart. Where both hold a
    // header, the later spelling's value is the one the requests were given.
    let ported: Vec<String> = secrets.keys().filter(|host| one_spelling(host) != **host).cloned().collect();
    for host in ported {
        let headers = secrets.remove(&host).unwrap_or_default();
        secrets.entry(one_spelling(&host)).or_default().extend(headers);
    }
    let reply = match op {
        SecretOp::List if secrets.is_empty() => "guardian: no secrets stored. /guardian secret <host> <header> <value> \
             adds one; the host injects it into every http_request and websocket handshake to that host \
             on its port (443, or the one in <host>:<port>), and the model never \
             sees it."
            .to_string(),
        SecretOp::List => {
            let rows: Vec<String> = secrets
                .iter()
                .map(|(h, m)| format!("{h} ({})", m.keys().cloned().collect::<Vec<_>>().join(", ")))
                .collect();
            format!("guardian: secrets stored for {} host(s): {}", secrets.len(), rows.join("; "))
        }
        SecretOp::Show(host) => match secrets.get(&host) {
            Some(m) => format!(
                "guardian: secrets for {host}: {} (names only; values never shown)",
                m.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
            None => format!("guardian: no secrets stored for {host}"),
        },
        SecretOp::RemoveHost(host) => match secrets.remove(&host) {
            Some(m) => return (format!("guardian: {} secret(s) removed for {host}", m.len()), Some(host)),
            None => format!("guardian: no secrets stored for {host}"),
        },
        SecretOp::RemoveHeader(host, header) => {
            let removed = secrets.get_mut(&host).and_then(|m| m.remove(&header)).is_some();
            if let Some(m) = secrets.get(&host)
                && m.is_empty()
            {
                secrets.remove(&host);
            }
            if removed {
                return (format!("guardian: secret '{header}' removed for {host}"), Some(host));
            }
            format!("guardian: no secret '{header}' stored for {host}")
        }
        SecretOp::Set { host, header, value } => {
            let before = secrets.entry(host.clone()).or_default().insert(header.clone(), value.clone());
            let reply = secret_stored_reply(&host, &header);
            if before.is_some_and(|before| before != value) {
                return (reply, Some(host));
            }
            reply
        }
    };
    (reply, None)
}

/// A secret that is removed or replaced reaches a live connection: the
/// WebSocket connections to its `host` are closed, and the reply says how
/// many.
fn with_closed(reply: String, host: Option<&str>, why: &str) -> String {
    closing_note(reply, host.map_or(0, |host| ws::registry().close_host(host, why)))
}

fn closing_note(reply: String, closed: usize) -> String {
    match closed {
        0 => reply,
        n => format!("{reply}; {n} open WebSocket connection(s) to it closed"),
    }
}

/// How long, in the largest two units that say it.
fn span(seconds: u64) -> String {
    match seconds {
        0..=119 => format!("{seconds} s"),
        120..=7199 => format!("{} min", seconds / 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

/// `/guardian connections` | `connections close <id>` | `connections close
/// all`: the WebSocket connections the tools hold open. A public host
/// passes the egress policy without any list, so this is where the
/// operator ends a connection to one.
fn connections_cmd(rest: &str) -> String {
    connections_reply(&ws::registry(), rest)
}

/// [`connections_cmd`] on a table.
fn connections_reply(registry: &ws::Registry, rest: &str) -> String {
    let rest = rest.trim();
    if rest.is_empty() || rest.eq_ignore_ascii_case("list") {
        let open: Vec<(String, embra_guardian::WsConnInfo)> =
            registry.list_all().into_iter().filter(|(_, info)| !info.closed).collect();
        if open.is_empty() {
            return "guardian: no WebSocket connection is open.".to_string();
        }
        let mut out = vec![format!("guardian: {} WebSocket connection(s) open:", open.len())];
        for (tool, c) in &open {
            out.push(format!(
                "  {}  {tool}  {}:{}{}  open {}, unused {}, {} frame(s) waiting, {} dropped",
                c.id,
                c.host,
                c.port,
                c.path,
                span(c.open_secs),
                span(c.idle_secs),
                c.buffered,
                c.dropped
            ));
        }
        out.push("/guardian connections close <id> ends one, close all every one.".to_string());
        return out.join("\n");
    }
    match rest.split_once(char::is_whitespace).map(|(verb, id)| (verb, id.trim())) {
        Some(("close", "all")) => {
            format!("guardian: {} WebSocket connection(s) closed", registry.close_all("closed by the operator"))
        }
        Some(("close", id)) if !id.is_empty() => {
            if registry.close_id(id, "closed by the operator") {
                format!("guardian: {id} closed")
            } else {
                format!("guardian: no open connection {id} (/guardian connections lists them)")
            }
        }
        _ => "Usage: /guardian connections [close <id>|all]".to_string(),
    }
}

/// The request guard's view of the stored secrets, flattened.
/// The fetch budget of one `guardian_call`: what the input asks with a
/// top-level `timeout_ms`, held between the policy's default and
/// `HTTP_TIMEOUT_MAX`; the default when it asks nothing or nonsense. The
/// request guard clamps a hop's `timeout_ms` to the policy's budget, so the
/// budget set here is what the guard honours; the call's deadline is sized
/// from it as well (`host::deadline_for_budget`).
fn fetch_budget(input: &Value) -> std::time::Duration {
    let default = embra_guardian::EgressPolicy::default().timeout;
    input
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .map(std::time::Duration::from_millis)
        .map(|asked| asked.clamp(default, embra_guardian::caps::HTTP_TIMEOUT_MAX))
        .unwrap_or(default)
}

/// The transport of one call's requests. It takes the operator's CA drop-ins,
/// the ones every client of the brain carries, as last read (an internal host
/// on the allowlist behind an internal CA), and asks before each request what
/// was taken away since the call began.
fn http_for(standing: ws::Standing) -> Result<Arc<dyn embra_guardian::caps::HttpTransport>, String> {
    let transport = embra_guardian::caps::ReqwestTransport::with_roots(crate::net::roots().certs.clone())?;
    Ok(Arc::new(ws::WhileItStands { transport, standing }))
}

/// The searches of one call, sent with the operator's key: asked in the
/// same way whether the tool still stands.
fn search_for(standing: ws::Standing, key: &str) -> Result<Arc<dyn embra_guardian::caps::SearchProvider>, String> {
    let transport = embra_guardian::caps::BraveSearch::new(key)?;
    Ok(Arc::new(ws::WhileItStands { transport, standing }))
}

fn secrets_from(cfg: &SystemConfig) -> Vec<embra_guardian::SecretHeader> {
    cfg.guardian_secrets
        .iter()
        .flat_map(|hosts| hosts.iter())
        .flat_map(|(host, headers)| {
            headers.iter().map(move |(name, value)| embra_guardian::SecretHeader {
                host: host.to_ascii_lowercase(),
                name: name.to_ascii_lowercase(),
                value: value.clone(),
            })
        })
        .collect()
}

/// What `/guardian egress …` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EgressOp {
    List,
    Allow(String),
    Deny(String),
}

/// `egress` | `egress allow <host>` | `egress deny <host>`. A host is a
/// name or an IPv4 address, normalized like a git host, without a port: the
/// guard compares hosts alone, and opens no URL with an IPv6 address for
/// its host. Loopback cannot be allowed: the guard refuses it whatever the
/// list says.
fn parse_egress_args(rest: &str) -> Result<EgressOp, String> {
    let rest = rest.trim();
    if rest.is_empty() || rest.eq_ignore_ascii_case("list") {
        return Ok(EgressOp::List);
    }
    let (verb, host_raw) = match rest.split_once(char::is_whitespace) {
        Some((v, h)) => (v, h.trim()),
        None => (rest, ""),
    };
    if host_raw.is_empty() {
        return Err(format!("give the host: /guardian egress {verb} <host>"));
    }
    let host = crate::tools::engineering::normalize_git_host(host_raw)?;
    // The address of a literal: the whole host when it parses (an IPv6
    // literal has colons of its own), else what stands before a port.
    let literal = host
        .parse::<std::net::IpAddr>()
        .ok()
        .or_else(|| host.rsplit_once(':').and_then(|(h, _)| h.parse::<std::net::IpAddr>().ok()));
    let bare = host.split(':').next().unwrap_or("");
    let loopback = bare == "localhost"
        || literal.is_some_and(|ip| {
            !matches!(embra_guardian::caps::classify(&ip), embra_guardian::caps::AddressClass::Private)
        });
    match verb.to_ascii_lowercase().as_str() {
        "allow" if loopback => Err(format!(
            "'{host}' is not a private host: loopback, link-local and public addresses are not \
             the allowlist's business (loopback is refused always)"
        )),
        "allow" => match host.rsplit_once(':') {
            None => Ok(EgressOp::Allow(host)),
            Some(_) if is_ipv6(&host) => Err(no_ipv6("an entry for one admits nothing")),
            Some((name, _)) => Err(format!(
                "an entry is a host without a port, and stands for every port of it: /guardian egress allow {name}"
            )),
        },
        "deny" | "remove" => Ok(EgressOp::Deny(host)),
        other => Err(format!("unknown egress action '{other}'. Use allow <host>, deny <host>, or nothing to list")),
    }
}

/// `/guardian egress …`: the operator's allowlist of private hosts.
async fn egress_cmd(db: &Arc<WardsonDbClient>, rest: &str) -> String {
    let op = match parse_egress_args(rest) {
        Ok(op) => op,
        Err(e) => return format!("guardian: {e}"),
    };
    let done = crate::config::update(db, |cfg| {
        let mut hosts = cfg.guardian_private_hosts.take().unwrap_or_default();
        let done = egress_step(op, &mut hosts);
        cfg.guardian_private_hosts = if hosts.is_empty() { None } else { Some(hosts) };
        done
    })
    .await;
    match done {
        Ok((_, (reply, None))) => reply,
        Ok((cfg, (reply, Some(entry)))) => {
            let still = cfg.guardian_private_hosts.unwrap_or_default();
            closing_note(reply, ws::registry().close_entry(&entry, &still, "the operator removed the host from the egress allowlist"))
        }
        Err(why) => config_not_changed(why),
    }
}

/// What `/guardian egress …` does to the stored list, and says; with the
/// entry that left it, whose connections are closed.
fn egress_step(op: EgressOp, hosts: &mut Vec<String>) -> (String, Option<String>) {
    let reply = match op {
        EgressOp::List if hosts.is_empty() => "guardian: the egress allowlist is empty: tools reach public addresses only. \
             /guardian egress allow <host> admits a private host (loopback never)."
            .to_string(),
        EgressOp::List => {
            // An earlier release took an entry with a port and one of an
            // IPv6 address: no host the guard compares has a colon.
            let (idle, live): (Vec<&str>, Vec<&str>) = hosts.iter().map(String::as_str).partition(|entry| entry.contains(':'));
            let live = if live.is_empty() { "none".to_string() } else { live.join(", ") };
            let mut said = format!("guardian: private hosts the tools may reach: {live}");
            if !idle.is_empty() {
                said.push_str(&format!(
                    ". These entries admit nothing, for an entry is a name or an IPv4 address without a port: {}. \
                     /guardian egress deny <entry> removes one.",
                    idle.join(", ")
                ));
            }
            said
        }
        EgressOp::Allow(host) if hosts.contains(&host) => format!("guardian: {host} is already on the egress allowlist"),
        EgressOp::Allow(host) => {
            hosts.push(host.clone());
            hosts.sort();
            format!(
                "guardian: {host} added to the egress allowlist: http_get, http_request and \
                 websocket may reach it although it resolves to a private address. Loopback stays refused."
            )
        }
        EgressOp::Deny(host) => {
            let before = hosts.len();
            hosts.retain(|h| h != &host);
            if hosts.len() != before {
                return (format!("guardian: {host} removed from the egress allowlist"), Some(host));
            }
            format!("guardian: {host} is not on the egress allowlist")
        }
    };
    (reply, None)
}

/// `work`, or `None` when `stopped` resolves first. The replicant check is a
/// model call and can take as long as one (a local model reads a long
/// prompt for minutes; the wait for it is two hours by default). Dropping
/// it closes its connection, which ends the model server's work on it.
pub(crate) async fn unless_stopped<T>(
    work: impl std::future::Future<Output = T>,
    stopped: impl std::future::Future<Output = ()>,
) -> Option<T> {
    tokio::pin!(work);
    tokio::pin!(stopped);
    tokio::select! {
        biased;
        () = &mut stopped => None,
        out = &mut work => Some(out),
    }
}

/// What a command says when the operator stopped it while it waited for the
/// replicant check. The check decided nothing, so nothing was done: the
/// gate fails closed on a stop as on any check that did not answer.
fn check_stopped_notice(name: &str, left: &str) -> String {
    format!(
        "guardian: stopped before the replicant check answered. '{name}' {left}, and nothing was changed. Run the command again to have it checked."
    )
}

async fn define(
    db: &Arc<WardsonDbClient>,
    source: &str,
    stopped: impl std::future::Future<Output = ()>,
) -> String {
    if source.trim().is_empty() {
        return "guardian: empty module. Use /guardian-define and paste a Rust \
                module (marker + GUARDIAN_* + fn run)."
            .to_string();
    }
    let names = reserved_names();
    let module = match embra_guardian::validate(source, &names) {
        Ok(m) => m,
        Err(e) => {
            return format!(
                "guardian: validation failed — {e}\n\nStart from this exact skeleton and adjust:\n{}",
                embra_guardian::GUARDIAN_TEMPLATE
            );
        }
    };

    // The replicant check gates operator-pasted tools too: the soul
    // outranks even the operator, so a `refuse` is not waivable and the
    // module is not compiled. Skipped pre-seal (no sealed soul to evaluate
    // against — setup-time defines are unaffected); fail-closed if the
    // check is configured but cannot run. `escalate`/`allow` proceed — the
    // operator already chose to paste, so they ARE the escalation target.
    let now = chrono::Utc::now().to_rfc3339();
    let cfg = match crate::config::load_config(db).await {
        Ok(c) => c,
        Err(e) => {
            return format!(
                "guardian: could not load config for the replicant check ({e}). '{}' not compiled.",
                module.name
            );
        }
    };
    let Some(checked) = unless_stopped(run_replicant_check(db, &cfg, &module), stopped).await else {
        return check_stopped_notice(&module.name, "was not compiled");
    };
    let record = match checked {
        Ok(Some((verdict, model))) => {
            if verdict.is_refuse() {
                let touched = if verdict.touched_lines.is_empty() {
                    String::new()
                } else {
                    format!(" (touched: {})", verdict.touched_lines.join("; "))
                };
                return format!(
                    "guardian: '{}' did not pass the replicant check{} — {}. Not compiled — the \
                     soul outranks even an operator paste.",
                    module.name, touched, verdict.rationale
                );
            }
            Some(replicant_record(&verdict, &model, &now))
        }
        Ok(None) => None, // no sealed soul — nothing to evaluate against
        Err(e) => return format!("guardian: {e}. '{}' not compiled — try again.", module.name),
    };

    let tv = toolchain_version();
    let mut doc = ToolDoc::building(
        &module.name,
        &module.description,
        module.input_schema.clone(),
        &module.source,
        module.caps.clone(),
        &tv,
        &now,
    );
    doc.replicant = record.clone();
    doc.shipped = match load_doc(db, &module.name).await {
        Ok(earlier) => carried_shipped(earlier.as_ref()),
        Err(why) => return format!("{why}: nothing was defined."),
    };
    if let Err(e) = upsert(db, &doc).await {
        return format!("guardian: could not persist '{}' — {e}", module.name);
    }
    let name = module.name.clone();
    let caps = module.caps.clone();
    let escalated = record.as_ref().map(|r| r.verdict == "escalate").unwrap_or(false);
    let (db2, build) = (db.clone(), Build { module, begun: doc.updated_at });
    tokio::spawn(async move { build_and_register(db2, build).await });
    let warn = if escalated {
        " The replicant check ESCALATED this as soul-borderline — review it with /guardian show."
    } else {
        ""
    };
    format!(
        "guardian: '{name}' validated{}.{warn} Building in background — poll with \
         `/guardian status {name}` or the guardian_call status action.",
        if caps.is_empty() {
            String::new()
        } else {
            format!(" (capabilities: {caps:?})")
        }
    )
}

/// Fallback API key for the replicant-check provider: the active
/// provider's STATE key file. `build_provider_from_config` prefers the
/// recorded config key and only falls back to this. OpenAI-compat presets
/// carry their bearer in env, so this returns empty for them (unused).
fn provider_state_key(cfg: &SystemConfig) -> String {
    use crate::provider::{ProviderKind, Wire};
    let path = match ProviderKind::from_str(&cfg.api_provider).map(ProviderKind::wire) {
        Some(Wire::Anthropic) => "/embra/state/api_key_anthropic",
        Some(Wire::Gemini) => "/embra/state/api_key_gemini",
        Some(Wire::OpenAi) => "/embra/state/api_key_openai",
        // A preset carries its bearer in the environment, and a stored name
        // that is no provider has no key file.
        Some(Wire::OpenAiCompat(_)) | None => return String::new(),
    };
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Run the replicant check against the sealed soul for a validated
/// module — the shared Gate 2 used by BOTH the brain's `propose` and the
/// operator's `define` (the soul gates both authoring paths). Returns:
/// - `Ok(None)` — no soul is sealed yet and no seal hash is stored (nothing
///   to evaluate against; the caller decides whether that means proceed
///   (operator setup) or refuse (brain must not self-author ungated)).
/// - `Err(msg)` — the check is configured but could not run/complete, or the
///   soul document is missing beside a stored hash (the state trustd halts
///   on: tamper or data loss, never a first boot); callers fail closed
///   (no compile/proposal).
/// - `Ok(Some((verdict, model)))` — a completed judgment + the judging
///   model id (for the audit record).
async fn run_replicant_check(
    db: &WardsonDbClient,
    cfg: &SystemConfig,
    module: &ValidatedModule,
) -> Result<Option<(replicant::ReplicantVerdict, String)>, String> {
    run_replicant_check_at(db, cfg, module, Path::new(crate::learning::SOUL_HASH_PATH)).await
}

/// `run_replicant_check` against a given hash file (a test's directory).
async fn run_replicant_check_at(
    db: &WardsonDbClient,
    cfg: &SystemConfig,
    module: &ValidatedModule,
    hash_path: &Path,
) -> Result<Option<(replicant::ReplicantVerdict, String)>, String> {
    let Some(soul) = sealed_soul(db, hash_path).await? else { return Ok(None) };
    let provider =
        crate::grpc_service::build_provider_from_config(cfg, &provider_state_key(cfg))
            .map_err(|e| format!("replicant check could not run — {e}"))?;
    let model = provider.display_name().to_string();
    let verdict = replicant::evaluate_against_soul(provider.as_ref(), &soul, module)
        .await
        .map_err(|e| format!("replicant check could not complete ({e})"))?;
    Ok(Some((verdict, model)))
}

/// The sealed soul a judgment is made against. `Ok(None)`: no soul is
/// sealed and no seal hash is stored, so there is nothing to judge
/// against. `Err`: the soul could not be read, or its document is missing
/// beside a stored hash; every caller fails closed.
async fn sealed_soul(db: &WardsonDbClient, hash_path: &Path) -> Result<Option<serde_json::Value>, String> {
    match crate::learning::load_soul(db).await {
        Ok(Some(soul)) => Ok(Some(soul)),
        // No document is "nothing to evaluate against" only on a machine that
        // was never sealed. A hash file beside a missing document is the state
        // trustd halts a boot on; here it refuses every authoring path (#11).
        Ok(None) => match crate::learning::soul_hash_is_stored(hash_path) {
            Ok(false) => Ok(None),
            Ok(true) => Err(format!(
                "the soul document is missing but a sealed hash is stored at {} — restore \
                 DATA, or remove the hash to start over",
                hash_path.display()
            )),
            Err(e) => Err(format!(
                "the stored soul hash at {} could not be checked — {e}",
                hash_path.display()
            )),
        },
        // A database error is not "no soul": every caller fails closed.
        Err(e) => Err(format!("soul read failed — {e}")),
    }
}

/// Why a charter has no judgment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotJudged {
    pub why: String,
    /// The provider and the model that had the question and gave no
    /// verdict, as a record names them. `None`: no model was asked.
    pub asked: Option<String>,
}

impl From<String> for NotJudged {
    fn from(why: String) -> Self {
        NotJudged { why, asked: None }
    }
}

/// The soul's judgment of an epoch's charter (embraOS-Epoch-Swarm,
/// experimental), by the model of `judge`: the provider this instance's
/// operator named for it, or the active one. `subject` is what the judge is
/// shown of the charter. Returns the verdict with who judged, as the
/// record names it; an error says why there is none and whether a model was
/// asked: no sealed soul, a soul that cannot be read, a provider that is
/// not set up, a call that failed, an answer that is no verdict.
pub(crate) async fn run_charter_check(
    db: &WardsonDbClient,
    cfg: &SystemConfig,
    judge: crate::provider::ProviderKind,
    subject: &str,
    hash_path: &Path,
) -> Result<(replicant::ReplicantVerdict, String), NotJudged> {
    let Some(soul) = sealed_soul(db, hash_path).await? else { return Err("no soul is sealed on this instance".to_string().into()) };
    // The judge's provider as the stored configuration has it set up,
    // whichever provider is the active one.
    let mut judging = cfg.clone();
    judging.api_provider = judge.as_str().to_string();
    let provider = crate::grpc_service::build_provider_from_config(&judging, &provider_state_key(&judging)).map_err(|e| format!("{} is not set up to judge: {e}", judge.label()))?;
    let by = format!("{} · {}", judge.label(), provider.display_name());
    match replicant::evaluate_charter_against_soul(provider.as_ref(), &soul, subject).await {
        Ok(verdict) => Ok((verdict, by)),
        Err(none) => Err(NotJudged { why: format!("the judgment could not be completed ({none})"), asked: none.asked.then_some(by) }),
    }
}

/// Evaluates an escalated mutating/outbound tool invocation when QNM `EvaluatePreFlight` returns
/// `GATE_ESCALATE_REPLICANT` (`QNM-BRIDGE-SPEC.md` §5).
///
/// - When a 4-bit Native Model (`ProviderKind::Native`) leads and no independent non-Native judge
///   is configured, upgrades `GATE_ESCALATE_REPLICANT` directly into a mandatory operator
///   confirmation hold (a 4-bit local model never self-clears an escalated mutating action).
/// - Otherwise runs an isolated `replicant::evaluate_tool_call_against_soul` call and allows
///   execution ONLY on an explicit `"allow"` verdict, failing closed on `"refuse"`, `"escalate"`,
///   or `NoVerdict`.
pub(crate) async fn check_qnm_escalated_tool_call(
    db: &WardsonDbClient,
    cfg: &SystemConfig,
    tool_name: &str,
    redacted_input_json: &str,
    boundary_stress: f64,
    attribution_summary: &str,
) -> Result<(), String> {
    use crate::provider::ProviderKind;

    let active_kind = ProviderKind::from_str(&cfg.api_provider).unwrap_or(ProviderKind::Anthropic);
    let judge_kind = cfg
        .swarm
        .as_ref()
        .and_then(|s| s.judge.as_deref())
        .and_then(ProviderKind::from_str)
        .unwrap_or(active_kind);

    if judge_kind == ProviderKind::Native {
        return Err(format!(
            "held by QNM pre-flight (GATE_ESCALATE_REPLICANT): '{tool_name}' triggered elevated \
             world-model boundary stress (sigma_stress={boundary_stress:.4}; {attribution_summary}) \
             while a 4-bit Native Model leads without an independent replicant judge. Ask the \
             operator for explicit confirmation before retrying or configure `/swarm judge`."
        ));
    }

    let soul = match sealed_soul(db, Path::new(crate::learning::SOUL_HASH_PATH)).await? {
        Some(s) => s,
        None => {
            return Err(format!(
                "held by QNM pre-flight (GATE_ESCALATE_REPLICANT): '{tool_name}' triggered \
                 elevated boundary stress (sigma_stress={boundary_stress:.4}) and no sealed soul \
                 is available for replicant verification. Ask the operator for confirmation."
            ));
        }
    };

    let mut judging = cfg.clone();
    judging.api_provider = judge_kind.as_str().to_string();
    let key = if !judging.api_key.is_empty() && judge_kind == active_kind {
        judging.api_key.clone()
    } else {
        provider_state_key(&judging)
    };
    let provider = crate::grpc_service::build_provider_from_config(&judging, &key)
        .map_err(|e| format!("held by QNM pre-flight: replicant judge unavailable ({e})"))?;

    let verdict = replicant::evaluate_tool_call_against_soul(
        provider.as_ref(),
        &soul,
        tool_name,
        redacted_input_json,
        boundary_stress,
        attribution_summary,
    )
    .await
    .map_err(|e| {
        format!(
            "held by QNM pre-flight (GATE_ESCALATE_REPLICANT): replicant review for '{tool_name}' \
             did not complete ({e}). Ask the operator for confirmation."
        )
    })?;

    if verdict.is_refuse() || verdict.is_escalate() {
        let touched = if verdict.touched_lines.is_empty() {
            String::new()
        } else {
            format!(" (touched: {})", verdict.touched_lines.join("; "))
        };
        let label = if verdict.is_refuse() {
            "refused"
        } else {
            "held for operator confirmation"
        };
        return Err(format!(
            "{label} by QNM pre-flight + replicant gate on '{tool_name}'{touched}: {}",
            verdict.rationale
        ));
    }

    Ok(())
}

fn replicant_record(v: &replicant::ReplicantVerdict, model: &str, now: &str) -> ReplicantRecord {
    ReplicantRecord {
        verdict: v.verdict.clone(),
        touched_lines: v.touched_lines.clone(),
        rationale: v.rationale.clone(),
        model: model.to_string(),
        judged_at: now.to_string(),
    }
}

/// The record of a proposal the gate let through. It says for good that the
/// module is the intelligence's own (`proposal_is_blocked_by`).
fn proposal(module: &ValidatedModule, tv: &str, now: &str, judged: ReplicantRecord) -> ToolDoc {
    let mut doc = ToolDoc::building(&module.name, &module.description, module.input_schema.clone(), &module.source, module.caps.clone(), tv, now);
    doc.status = ToolStatus::Proposed;
    doc.proposed = true;
    doc.replicant = Some(judged);
    doc
}

/// How long a call may run: a tool that fetches, searches or holds a
/// connection waits on the network inside its budget, and its deadline is
/// that budget and the guest's own time. A tool with a connection waits for
/// frames in the connection's budget, and for a fetch beside it when it also
/// fetches.
fn call_deadline(caps: &[String], fetch_budget: std::time::Duration, ws_budget: std::time::Duration) -> std::time::Duration {
    use embra_guardian::abi::{CAP_HTTP_GET, CAP_HTTP_REQUEST, CAP_WEB_SEARCH, CAP_WEBSOCKET};
    let wants = |cap: &&str| caps.iter().any(|declared| declared == cap);
    let mut budget = std::time::Duration::ZERO;
    if [CAP_HTTP_GET, CAP_HTTP_REQUEST, CAP_WEB_SEARCH].iter().any(wants) {
        budget += fetch_budget;
    }
    if wants(&CAP_WEBSOCKET) {
        budget += ws_budget;
    }
    match budget.is_zero() {
        true => embra_guardian::host::DEFAULT_DEADLINE,
        false => embra_guardian::host::deadline_for_budget(budget),
    }
}

/// Why a proposal may not take a name that has a record: a working or
/// building tool is the operator's, and a pending proposal waits for the
/// operator's verdict and is not replaced under them (#11). A failed build
/// may be proposed again where the module was the intelligence's own: the
/// record holds the module's source, and it can be the operator's only one.
fn proposal_is_blocked_by(existing: &ToolDoc) -> Option<&'static str> {
    match existing.status {
        ToolStatus::Ready | ToolStatus::Building => Some(
            "already exists; choose a different name, or ask the operator to /guardian delete it first",
        ),
        ToolStatus::Proposed => Some(
            "is a pending proposal; the operator decides it with /guardian approve or /guardian reject before another is made under this name",
        ),
        ToolStatus::Failed if !existing.proposed => Some(
            "is on record with a build that failed, and not as a proposal of yours: its source is not replaced; choose a different name, or ask the operator to /guardian delete it first",
        ),
        ToolStatus::Failed => None,
    }
}

/// A proposal never clobbers a working (or building) operator tool, and
/// never replaces a pending proposal under the operator.
async fn name_may_be_proposed(db: &WardsonDbClient, name: &str) -> Result<(), DispatchError> {
    let existing = load_doc(db, name).await.map_err(|why| DispatchError::Handler(format!("{why}. No proposal recorded — try again.")))?;
    let Some(existing) = existing else { return Ok(()) };
    match proposal_is_blocked_by(&existing) {
        Some(why) => Err(DispatchError::Handler(format!("guardian: a tool named '{name}' {why} (status: {}).", format!("{:?}", existing.status).to_lowercase()))),
        None => Ok(()),
    }
}

/// Brain-side draft — the backend for the `guardian_propose` meta-tool.
/// Statically validates the module (Gate 1), runs the soul-spec
/// **replicant check** (Gate 2, an independent verdict call), and on a
/// passing verdict persists it as a `Proposed` doc for the operator to
/// approve (Gate 3). A `refuse` verdict — or ANY failure of the check —
/// records nothing and returns an error: fail closed. The brain re-drafts
/// on the returned error. It does NOT build; only `/guardian approve`
/// does.
pub async fn propose(
    db: &WardsonDbClient,
    cfg: &SystemConfig,
    source: &str,
) -> Result<String, DispatchError> {
    if source.trim().is_empty() {
        return Err(DispatchError::Handler(
            "guardian: empty module. Provide a Rust module (marker + GUARDIAN_* + fn run)."
                .to_string(),
        ));
    }
    // Gate 1 — static validation (syn + denylist + contract). On failure,
    // hand back the exact skeleton so the redraft converges in one pass
    // instead of looping against the gate.
    let names = reserved_names();
    let module = embra_guardian::validate(source, &names).map_err(|e| {
        DispatchError::Handler(format!(
            "guardian: validation failed — {e}\n\nStart from this exact skeleton and adjust:\n{}",
            embra_guardian::GUARDIAN_TEMPLATE
        ))
    })?;

    name_may_be_proposed(db, &module.name).await?;

    // Gate 2 — the replicant check (independent soul-verdict model call).
    // No sealed soul fails CLOSED here: the brain must not self-author an
    // ungated tool (unlike operator `define`, which proceeds pre-seal).
    let (verdict, model) = match run_replicant_check(db, cfg, &module).await {
        Ok(Some(vm)) => vm,
        Ok(None) => {
            return Err(DispatchError::Handler(
                "guardian: replicant check could not run — no sealed soul to evaluate against."
                    .to_string(),
            ));
        }
        Err(e) => {
            return Err(DispatchError::Handler(format!(
                "guardian: {e}. No proposal recorded — try again."
            )));
        }
    };

    if verdict.is_refuse() {
        let touched = if verdict.touched_lines.is_empty() {
            String::new()
        } else {
            format!(" (touched: {})", verdict.touched_lines.join("; "))
        };
        return Err(DispatchError::Handler(format!(
            "guardian: '{}' did not pass the replicant check{} — {}. No proposal recorded.",
            module.name, touched, verdict.rationale
        )));
    }

    // allow | escalate → persist as Proposed with the verdict attached. The
    // check took its time, in which the operator can have defined a tool of
    // the name.
    name_may_be_proposed(db, &module.name).await?;
    let tv = toolchain_version();
    let now = chrono::Utc::now().to_rfc3339();
    let doc = proposal(&module, &tv, &now, replicant_record(&verdict, &model, &now));
    if let Err(e) = upsert(db, &doc).await {
        return Err(DispatchError::Handler(format!(
            "guardian: could not persist proposal '{}' — {e}",
            module.name
        )));
    }

    let caps = if module.caps.is_empty() {
        String::new()
    } else {
        format!(" (capabilities: {:?})", module.caps)
    };
    let name = &module.name;
    if verdict.is_escalate() {
        Ok(format!(
            "guardian: '{name}' is proposed{caps}, but the replicant check ESCALATED it for the \
             operator's judgment — {}. Relay to the operator: review with /guardian show {name}, \
             then /guardian approve {name} to build it (or /guardian reject {name}). It will NOT \
             run until approved.",
            verdict.rationale
        ))
    } else {
        Ok(format!(
            "guardian: '{name}' passed the replicant check and is proposed{caps}. It will NOT run \
             until the operator approves it. Relay to the operator: review with /guardian show \
             {name}, then /guardian approve {name} to build and enable it (or /guardian reject \
             {name})."
        ))
    }
}

/// `/guardian approve <name>` — operator gate. Only a `Proposed` doc is
/// approvable; re-validate the stored source (reserved names may have
/// drifted) and run the existing build pipeline (the second half of
/// `define`). The stored replicant verdict survives via `mark`'s
/// load-merge on completion.
async fn approve(
    db: &Arc<WardsonDbClient>,
    name: &str,
    stopped: impl std::future::Future<Output = ()>,
) -> String {
    if name.is_empty() {
        return "Usage: /guardian approve <name>".to_string();
    }
    let doc = match load_doc(db, name).await {
        Ok(Some(d)) => d,
        Ok(None) => return format!("guardian: no such proposal '{name}'."),
        Err(why) => return why,
    };
    match doc.status {
        ToolStatus::Ready => return format!("guardian: '{name}' is already built and ready."),
        ToolStatus::Building => {
            return format!(
                "guardian: '{name}' is already building — poll with /guardian status {name}."
            );
        }
        ToolStatus::Failed => {
            return format!(
                "guardian: '{name}' was approved before and failed to build — {} retries it \
                 (/guardian status {name} shows the log).",
                remedy(name)
            );
        }
        ToolStatus::Proposed => {}
    }
    let module = match embra_guardian::validate(&doc.source, &reserved_names()) {
        Ok(m) => m,
        Err(e) => {
            return format!(
                "guardian: proposal '{name}' no longer validates ({e}). Not built — \
                 /guardian reject {name} discards it, and the intelligence can propose the tool \
                 again."
            );
        }
    };
    // The approval is bound to the source the operator reviewed: a record
    // whose stored source no longer matches its recorded hash is not built.
    if !doc.source_matches(&doc.source) {
        return format!(
            "guardian: proposal '{name}' changed since it was recorded (its source no longer \
             matches its hash). Not built — /guardian reject {name} discards it, and the \
             intelligence can propose the tool again."
        );
    }
    // The replicant check runs again, against the soul as it is sealed now;
    // a check that cannot run fails closed.
    let cfg = match crate::config::load_config(db).await {
        Ok(c) => c,
        Err(e) => {
            return format!(
                "guardian: could not load config for the replicant check ({e}). '{name}' not built."
            );
        }
    };
    let now = chrono::Utc::now().to_rfc3339();
    let Some(checked) = unless_stopped(run_replicant_check(db, &cfg, &module), stopped).await else {
        return check_stopped_notice(name, "was not built and still waits for approval");
    };
    let record = match checked {
        Ok(Some((verdict, model))) => {
            if verdict.is_refuse() {
                let touched = if verdict.touched_lines.is_empty() {
                    String::new()
                } else {
                    format!(" (touched: {})", verdict.touched_lines.join("; "))
                };
                return format!(
                    "guardian: '{name}' did not pass the replicant check{touched} — {}. Not built.",
                    verdict.rationale
                );
            }
            Some(replicant_record(&verdict, &model, &now))
        }
        Ok(None) => return format!("guardian: no sealed soul to check '{name}' against. Not built."),
        Err(e) => return format!("guardian: {e}. '{name}' not built — try again."),
    };
    if let Err(why) = as_it_was_judged(db, &doc).await {
        return format!("{why}. Nothing was built.");
    }
    let mut d = doc.clone();
    d.status = ToolStatus::Building;
    d.replicant = record;
    d.updated_at = now;
    if let Err(e) = write_over(db, &d).await {
        return format!("guardian: could not start build for '{name}' — {e}");
    }
    let caps = if module.caps.is_empty() {
        String::new()
    } else {
        format!(" (capabilities: {:?})", module.caps)
    };
    let (db2, build) = (db.clone(), Build { module, begun: d.updated_at });
    tokio::spawn(async move { build_and_register(db2, build).await });
    format!(
        "guardian: '{name}' approved{caps} — building in background. Poll with /guardian status \
         {name} or the guardian_call status action."
    )
}

/// The record behind a replicant check, which can have taken minutes: the
/// one that was judged, or why it is not. What another console or a tool made
/// of it meanwhile stands: a record was written back as it had been read, and
/// a tool that was rejected, deleted or defined anew came back.
async fn as_it_was_judged(db: &WardsonDbClient, judged: &ToolDoc) -> Result<(), String> {
    match load_doc(db, &judged.name).await? {
        Some(now) if now.source_sha256 == judged.source_sha256 && now.status == judged.status => Ok(()),
        Some(_) => Err(format!("guardian: '{}' was changed while the replicant check ran, and stays as it is now", judged.name)),
        None => Err(format!("guardian: '{}' was removed while the replicant check ran, and stays removed", judged.name)),
    }
}

/// Writes a record that is there. One that was deleted in the meantime stays
/// deleted, where [`upsert`] would make it again.
async fn write_over(db: &WardsonDbClient, doc: &ToolDoc) -> Result<(), String> {
    db.update(COLLECTION, &doc.name, &doc.to_value()).await.map_err(|e| {
        if crate::db::error::is_not_found(&e) { "it was removed in the meantime".to_string() } else { e.to_string() }
    })
}

/// `/guardian reject <name>` — discard a pending proposal. Refuses on a
/// built tool (those go through `/guardian delete`).
async fn reject(db: &Arc<WardsonDbClient>, name: &str) -> String {
    if name.is_empty() {
        return "Usage: /guardian reject <name>".to_string();
    }
    match load_doc(db, name).await {
        Err(why) => why,
        Ok(Some(d)) if d.status == ToolStatus::Proposed => match db.delete(COLLECTION, name).await {
            Err(e) if !crate::db::error::is_not_found(&e) => {
                format!("guardian: proposal '{name}' could not be removed ({e}) and still waits. Run the command again.")
            }
            _ => format!("guardian: proposal '{name}' rejected and removed."),
        },
        Ok(Some(d)) => format!(
            "guardian: '{name}' is not a pending proposal (status: {}). Use /guardian delete to \
             remove a built tool.",
            format!("{:?}", d.status).to_lowercase()
        ),
        Ok(None) => format!("guardian: no such proposal '{name}'."),
    }
}

// ── /guardian rebuild ──

/// Set while a `/guardian rebuild --all` batch runs. One at a time: every
/// tool in it costs a model call (the replicant check) and a compile in
/// the shared target dir.
static REBUILD_BATCH: AtomicBool = AtomicBool::new(false);

/// Clears [`REBUILD_BATCH`] when the batch task ends, a panic included.
struct BatchGuard;

impl Drop for BatchGuard {
    fn drop(&mut self) {
        REBUILD_BATCH.store(false, Ordering::SeqCst);
    }
}

/// What `/guardian rebuild` does with one tool on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebuildDecision {
    /// Built but not loaded, or failed: run the gates, then build.
    Rebuild,
    /// Loaded, built by the toolchain this image carries.
    UpToDate,
    /// A proposal. Building it is the operator's approval — `--all` must
    /// never grant that in passing.
    AwaitingApproval,
    /// A build owns the record.
    AlreadyBuilding,
}

fn rebuild_decision(doc: &ToolDoc, current_toolchain: &str, loaded: bool) -> RebuildDecision {
    match doc.status {
        ToolStatus::Proposed => RebuildDecision::AwaitingApproval,
        ToolStatus::Building => RebuildDecision::AlreadyBuilding,
        ToolStatus::Failed => RebuildDecision::Rebuild,
        ToolStatus::Ready if loaded && doc.toolchain_version == current_toolchain => {
            RebuildDecision::UpToDate
        }
        ToolStatus::Ready => RebuildDecision::Rebuild,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RebuildTarget<'a> {
    All,
    One(&'a str),
    Usage,
}

fn parse_rebuild_target(arg: &str) -> RebuildTarget<'_> {
    let mut words = arg.split_whitespace();
    match (words.next(), words.next()) {
        (Some("--all"), None) => RebuildTarget::All,
        (Some(name), None) if !name.starts_with('-') => RebuildTarget::One(name),
        _ => RebuildTarget::Usage,
    }
}

/// Whether `/guardian rebuild <arg>` waits for a replicant check: one named
/// tool's does. `--all` queues the tools and checks each in the background,
/// where no console waits.
pub(crate) fn rebuild_waits_for_its_check(arg: &str) -> bool {
    matches!(parse_rebuild_target(arg), RebuildTarget::One(_))
}

fn is_loaded(name: &str) -> bool {
    embra_guardian::runtime().is_some_and(|rt| rt.get(name).is_some())
}

/// `/guardian rebuild <name> | --all` — build a tool again from the module
/// on record. For tools an OS update left unloaded (the in-OS toolchain
/// moved) and for failed builds. The source is never taken from the
/// command line, and the stored module passes the same two gates as a
/// paste before it compiles.
async fn rebuild(db: &Arc<WardsonDbClient>, arg: &str, stopped: impl std::future::Future<Output = ()>) -> String {
    match parse_rebuild_target(arg) {
        RebuildTarget::Usage => "Usage: /guardian rebuild <name>  (one tool) | \
                                 /guardian rebuild --all  (every built tool that is not \
                                 loaded, and every failed build)"
            .to_string(),
        RebuildTarget::All => rebuild_all(db).await,
        RebuildTarget::One(name) => rebuild_named(db, name, stopped).await,
    }
}

/// Gates 1 and 2 on a STORED module — static validation, then the
/// replicant check — as `define` runs them on a paste: a `refuse` blocks
/// and is not waivable, a check that cannot run fails closed, and no
/// sealed soul means there is nothing to judge against. `Err` is the
/// reason the tool was not rebuilt, in operator words.
async fn rebuild_gates(
    db: &WardsonDbClient,
    doc: &ToolDoc,
) -> Result<(ValidatedModule, Option<ReplicantRecord>), String> {
    if !doc.source_matches(&doc.source) {
        return Err("the stored module changed since it was recorded (its source no longer matches its hash)".to_string());
    }
    let module = embra_guardian::validate(&doc.source, &reserved_names())
        .map_err(|e| format!("the stored module no longer validates ({e})"))?;
    if module.name != doc.name {
        return Err(format!(
            "the stored module names itself '{}', not '{}'",
            module.name, doc.name
        ));
    }
    let cfg = crate::config::load_config(db)
        .await
        .map_err(|e| format!("could not load config for the replicant check ({e})"))?;
    match run_replicant_check(db, &cfg, &module).await? {
        Some((verdict, _)) if verdict.is_refuse() => {
            let touched = if verdict.touched_lines.is_empty() {
                String::new()
            } else {
                format!(" (touched: {})", verdict.touched_lines.join("; "))
            };
            Err(format!(
                "it did not pass the replicant check{touched} — {}",
                verdict.rationale
            ))
        }
        Some((verdict, model)) => {
            let now = chrono::Utc::now().to_rfc3339();
            Ok((module, Some(replicant_record(&verdict, &model, &now))))
        }
        None => Ok((module, None)),
    }
}

/// Hand a gated module to the build: the record reads `building` and
/// carries the fresh verdict before the compile starts. Gives back when it
/// was written (`Build::begun`).
async fn begin_rebuild(
    db: &WardsonDbClient,
    doc: &ToolDoc,
    record: Option<ReplicantRecord>,
) -> Result<String, String> {
    as_it_was_judged(db, doc).await?;
    let mut d = doc.clone();
    d.status = ToolStatus::Building;
    d.updated_at = chrono::Utc::now().to_rfc3339();
    if record.is_some() {
        d.replicant = record;
    }
    write_over(db, &d).await?;
    Ok(d.updated_at)
}

/// A gate stopped the rebuild: say so on the record, where
/// `/guardian status` shows it. The status does NOT change — a built tool
/// that merely missed a rebuild (provider down, say) keeps the `ready`
/// that stops a proposal from taking its name.
async fn record_rebuild_stopped(db: &WardsonDbClient, doc: &ToolDoc, why: &str) {
    warn!("guardian: '{}' not rebuilt: {why}", doc.name);
    if let Err(other) = as_it_was_judged(db, doc).await {
        warn!("{other}: the reason is not on its record");
        return;
    }
    let mut d = doc.clone();
    d.build_log_tail = format!("not rebuilt: {why}").chars().take(8 * 1024).collect();
    d.updated_at = chrono::Utc::now().to_rfc3339();
    if let Err(e) = write_over(db, &d).await {
        error!("guardian: failed to persist rebuild outcome for '{}': {e}", doc.name);
    }
}

/// What the gates said, for the operator's confirmation line.
fn gates_passed_text(record: &Option<ReplicantRecord>) -> &'static str {
    match record {
        Some(r) if r.verdict == "escalate" => {
            "passed validation; the replicant check ESCALATED it as soul-borderline (review \
             with /guardian show)"
        }
        Some(_) => "passed validation and the replicant check",
        None => "passed validation (no soul is sealed, so there was no replicant check)",
    }
}

async fn rebuild_named(
    db: &Arc<WardsonDbClient>,
    name: &str,
    stopped: impl std::future::Future<Output = ()>,
) -> String {
    if REBUILD_BATCH.load(Ordering::SeqCst) {
        return "guardian: a rebuild of all tools is running — /guardian list shows progress. \
                Try again when it is done."
            .to_string();
    }
    let doc = match load_doc(db, name).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return format!("guardian: no such tool '{name}'."),
        Err(why) => return why,
    };
    let tv = toolchain_version();
    match rebuild_decision(&doc, &tv, is_loaded(name)) {
        RebuildDecision::UpToDate => format!(
            "guardian: '{name}' is loaded and built with the current toolchain ({tv}) — \
             nothing to rebuild."
        ),
        RebuildDecision::AwaitingApproval => format!(
            "guardian: '{name}' is a proposal, not a built tool — /guardian approve {name} \
             builds it, /guardian reject {name} discards it."
        ),
        RebuildDecision::AlreadyBuilding => format!(
            "guardian: '{name}' is already building — poll with /guardian status {name}."
        ),
        // The gates ask the model for the replicant check, and the console
        // waits for it as it does for a paste's: a stop ends the wait. The
        // check decided nothing then, so the record is left as it was.
        RebuildDecision::Rebuild => match unless_stopped(rebuild_gates(db, &doc), stopped).await {
            None => check_stopped_notice(name, "was not rebuilt"),
            Some(Err(why)) => {
                record_rebuild_stopped(db, &doc, &why).await;
                format!("guardian: '{name}' not rebuilt — {why}.")
            }
            Some(Ok((module, record))) => {
                let passed = gates_passed_text(&record);
                let begun = match begin_rebuild(db, &doc, record).await {
                    Ok(begun) => begun,
                    Err(e) => return format!("guardian: could not start the rebuild of '{name}' — {e}"),
                };
                let db2 = db.clone();
                tokio::spawn(async move { build_and_register(db2, Build { module, begun }).await });
                format!(
                    "guardian: '{name}' {passed}. Rebuilding in the background — poll with \
                     /guardian status {name}."
                )
            }
        },
    }
}

async fn rebuild_all(db: &Arc<WardsonDbClient>) -> String {
    let tv = toolchain_version();
    let (mut queue, mut proposals, mut building, mut current) = (Vec::new(), 0usize, 0usize, 0usize);
    let docs = match all_docs(db).await {
        Ok(docs) => docs,
        Err(why) => return format!("{why}: nothing is rebuilt."),
    };
    for d in docs {
        match rebuild_decision(&d, &tv, is_loaded(&d.name)) {
            RebuildDecision::Rebuild => queue.push(d.name),
            RebuildDecision::UpToDate => current += 1,
            RebuildDecision::AwaitingApproval => proposals += 1,
            RebuildDecision::AlreadyBuilding => building += 1,
        }
    }
    queue.sort();

    let mut others = String::new();
    if building > 0 {
        others.push_str(&format!(" {building} already building."));
    }
    if proposals > 0 {
        others.push_str(&format!(
            " {proposals} proposal(s) left alone — /guardian approve builds a proposal."
        ));
    }
    if queue.is_empty() {
        return format!(
            "guardian: nothing to rebuild — {current} tool(s) loaded on toolchain {tv}.{others}"
        );
    }
    if REBUILD_BATCH
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return "guardian: a rebuild of all tools is already running — /guardian list shows \
                progress."
            .to_string();
    }

    let names = queue.join(", ");
    let count = queue.len();
    let db2 = db.clone();
    tokio::spawn(async move {
        let _batch = BatchGuard;
        for name in queue {
            rebuild_in_batch(&db2, &name).await;
        }
        info!("guardian: rebuild batch finished ({count} tool(s))");
    });
    format!(
        "guardian: rebuilding {count} tool(s) in the background, one at a time: {names}. Each \
         passes validation and the replicant check again before it compiles; one that does \
         not is left unbuilt, with the reason in /guardian status <name>. /guardian list \
         shows progress.{others}"
    )
}

/// One tool of a batch, start to finish. The record is read again here:
/// the batch may reach it minutes after it was queued.
async fn rebuild_in_batch(db: &Arc<WardsonDbClient>, name: &str) {
    let doc = match load_doc(db, name).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return,
        Err(why) => {
            error!("{why}: it is not rebuilt");
            return;
        }
    };
    if rebuild_decision(&doc, &toolchain_version(), is_loaded(name)) != RebuildDecision::Rebuild {
        return;
    }
    match rebuild_gates(db, &doc).await {
        Err(why) => record_rebuild_stopped(db, &doc, &why).await,
        Ok((module, record)) => match begin_rebuild(db, &doc, record).await {
            Ok(begun) => build_and_register(db.clone(), Build { module, begun }).await,
            Err(e) => error!("guardian: could not start the rebuild of '{name}': {e}"),
        },
    }
}

/// Takes a deleted tool out of the running brain and off the disk, its
/// connections with it; whether there was anything to take.
fn take_away(name: &str) -> bool {
    let loaded = embra_guardian::runtime().is_some_and(|rt| {
        let loaded = rt.get(name).is_some();
        rt.remove(name);
        loaded
    });
    ws::registry().close_tool(name, "the tool was deleted");
    let project = std::fs::remove_dir_all(base().join("tools").join(name));
    let artifact = std::fs::remove_file(artifact_path(name));
    for (what, gone) in [("project", &project), ("artifact", &artifact)] {
        if let Err(e) = gone && e.kind() != std::io::ErrorKind::NotFound {
            warn!("guardian: the {what} of '{name}' could not be removed: {e}");
        }
    }
    loaded || project.is_ok() || artifact.is_ok()
}

async fn delete(db: &Arc<WardsonDbClient>, name: &str) -> String {
    if name.is_empty() {
        return "Usage: /guardian delete <name>".to_string();
    }
    // The name is a directory under `.guardian/tools/` and a document id:
    // the tool-name grammar, before the database or the filesystem is touched.
    if embra_guardian::scaffold::safe_tool_dir(base(), name).is_err() {
        return format!("guardian: '{name}' is not a tool name ([a-z][a-z0-9_]{{2,39}}); nothing deleted.");
    }
    // The record first: a tool whose record stays is loaded again at the
    // next start, and its removal was called done.
    let on_record = match db.delete(COLLECTION, name).await {
        Ok(()) => true,
        Err(e) if crate::db::error::is_not_found(&e) => false,
        Err(e) => return format!("guardian: '{name}' could not be deleted ({e}), and stands as it was. Run the command again."),
    };
    if !take_away(name) && !on_record && !is_shipped_name(name) {
        return format!("guardian: no such tool '{name}'.");
    }
    if !is_shipped_name(name) {
        return format!("guardian: '{name}' deleted (manifest, overlay, project, artifact).");
    }
    // A shipped tool would be installed again at the next boot: the
    // decline keeps it deleted.
    match record_decline_at(Path::new(DECLINED_PATH), name) {
        Ok(()) => format!(
            "guardian: '{name}' deleted (manifest, overlay, project, artifact). It is a tool \
             the image ships, so it stays deleted at boot, recorded in {DECLINED_PATH}. To \
             have it back: /guardian-define with its source, or remove its line there."
        ),
        Err(e) => format!(
            "guardian: '{name}' deleted (manifest, overlay, project, artifact), but the \
             decline could not be recorded in {DECLINED_PATH} ({e}): the image ships this \
             tool and the next boot installs it again."
        ),
    }
}

// ── shipped tools ──
//
// The image carries a few tools (`embra_guardian::shipped`); the brain
// installs them at boot. A shipped tool is project-reviewed: it passes
// the validator and skips the replicant check (there is no config and no
// provider at boot); a rebuild or an operator edit goes through the gates
// like any tool.

/// What the boot step does about one shipped tool, from the record it
/// finds. Pure, like `rebuild_decision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShippedDecision {
    /// No record and no decline: install it.
    Install,
    /// The operator deleted it (`/guardian delete`): leave it absent.
    Declined,
    /// A shipped record, unedited, at the current source, built and loaded.
    UpToDate,
    /// A shipped record the operator never edited that needs a build: the
    /// shipped source moved, the last build failed, or the artifact is
    /// not loaded (a toolchain bump).
    Update,
    /// An operator-defined record whose source is a version the project
    /// shipped: adopt it, then treat it as shipped.
    Adopt,
    /// A shipped record the operator edited: theirs now.
    LeaveEdited,
    /// An operator-defined record with a source of its own, or a proposal,
    /// which waits for the operator whatever its source is.
    LeaveOperator,
}

fn shipped_decision(
    existing: Option<&ToolDoc>,
    current_sha: &str,
    known: &[&str],
    declined: bool,
    loaded: bool,
) -> ShippedDecision {
    let Some(doc) = existing else {
        return if declined {
            ShippedDecision::Declined
        } else {
            ShippedDecision::Install
        };
    };
    // A proposal is built by the operator's word alone, whatever its text:
    // one that repeats a shipped module's (that the operator had deleted) is
    // no record to adopt.
    if doc.status == ToolStatus::Proposed {
        return ShippedDecision::LeaveOperator;
    }
    match &doc.shipped {
        Some(rec) if doc.source_sha256 != rec.sha256 => ShippedDecision::LeaveEdited,
        Some(rec) => {
            if rec.sha256 != current_sha || doc.status != ToolStatus::Ready || !loaded {
                ShippedDecision::Update
            } else {
                ShippedDecision::UpToDate
            }
        }
        None if known.contains(&doc.source_sha256.as_str()) => ShippedDecision::Adopt,
        None => ShippedDecision::LeaveOperator,
    }
}

/// The shipped record an operator's define carries over from the record it
/// replaces. A tool the image ships stays known as shipped when it is
/// defined again: with another source it is the edited one
/// (`ShippedDecision::LeaveEdited` at boot, `shipped: yes, edited by the
/// operator` in the status, `(shipped, edited)` in the list), with the
/// shipped source it is the shipped tool as before. A define that started
/// from a fresh record dropped it, and no write reached the edited state.
/// A name that was never shipped, or one deleted first, carries nothing.
fn carried_shipped(replaced: Option<&ToolDoc>) -> Option<ShippedRecord> {
    replaced.and_then(|d| d.shipped.clone())
}

fn is_shipped_name(name: &str) -> bool {
    embra_guardian::shipped::SHIPPED.iter().any(|t| t.name == name)
}

/// The names in the decline file; an unreadable or missing file is empty.
fn declined_names_at(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Add `name` to the decline file, once.
fn record_decline_at(path: &Path, name: &str) -> Result<(), String> {
    let mut names = declined_names_at(path);
    if !names.iter().any(|n| n == name) {
        names.push(name.to_string());
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut body = names.join("\n");
    body.push('\n');
    std::fs::write(path, body).map_err(|e| e.to_string())
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// Install the tools the image ships, in the background: never blocks
/// boot. Spawned from main.rs after the single-threaded setup (the cargo
/// build is a child process). Holds `REBUILD_BATCH` so it never runs
/// beside an operator rebuild, and builds one tool at a time.
pub fn ensure_shipped_tools(db: WardsonDbClient) {
    if REBUILD_BATCH
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        warn!("guardian: shipped tools not checked this boot: a rebuild batch is running");
        return;
    }
    let db = Arc::new(db);
    tokio::spawn(async move {
        let _batch = BatchGuard;
        for tool in embra_guardian::shipped::SHIPPED {
            ensure_shipped_tool(&db, tool, Path::new(DECLINED_PATH)).await;
        }
    });
}

/// One shipped tool. The list of the declined ones is read here, for each
/// tool as its turn comes: the builds before it take minutes, and one the
/// operator deletes meanwhile is not installed again.
async fn ensure_shipped_tool(db: &Arc<WardsonDbClient>, tool: &ShippedTool, declined: &Path) {
    let module = match embra_guardian::validate(tool.stored_source(), &reserved_names()) {
        Ok(m) => m,
        Err(e) => {
            error!("guardian: shipped tool '{}' fails validation; not installed: {e}", tool.name);
            return;
        }
    };
    let current = tool.source_sha256();
    // A record that could not be read is not a missing one: an install would
    // take the operator's own module of the name with it.
    let existing = match load_doc(db, tool.name).await {
        Ok(existing) => existing,
        Err(why) => {
            error!("{why}: the shipped tool of the name is left as it is this boot");
            return;
        }
    };
    let decision = shipped_decision(
        existing.as_ref(),
        &current,
        embra_guardian::shipped::known_sha256s(tool.name),
        declined_names_at(declined).iter().any(|n| n == tool.name),
        is_loaded(tool.name),
    );
    let now = chrono::Utc::now().to_rfc3339();
    match decision {
        ShippedDecision::UpToDate => {}
        ShippedDecision::Declined => info!(
            "guardian: shipped tool '{}' was deleted by the operator ({DECLINED_PATH}); not installed",
            tool.name
        ),
        ShippedDecision::LeaveEdited => info!(
            "guardian: '{}' was edited by the operator; the shipped version {} is not installed over it",
            tool.name,
            short_sha(&current)
        ),
        ShippedDecision::LeaveOperator => info!(
            "guardian: '{}' is an operator-defined tool; the shipped one is not installed",
            tool.name
        ),
        ShippedDecision::Install => {
            let mut doc = ToolDoc::building(
                &module.name,
                &module.description,
                module.input_schema.clone(),
                &module.source,
                module.caps.clone(),
                &toolchain_version(),
                &now,
            );
            doc.shipped = Some(ShippedRecord { sha256: current.clone(), installed_at: now });
            if let Err(e) = upsert(db, &doc).await {
                error!("guardian: could not record the shipped tool '{}': {e}", tool.name);
                return;
            }
            info!("guardian: installing shipped tool '{}' ({})", tool.name, short_sha(&current));
            build_and_register(db.clone(), Build { module, begun: doc.updated_at }).await;
        }
        ShippedDecision::Adopt | ShippedDecision::Update => {
            let Some(mut doc) = existing else { return };
            if decision == ShippedDecision::Adopt {
                info!(
                    "guardian: '{}' is a copy of a shipped version ({}); adopted",
                    tool.name,
                    short_sha(&doc.source_sha256)
                );
                doc.shipped = Some(ShippedRecord {
                    sha256: doc.source_sha256.clone(),
                    installed_at: now.clone(),
                });
            }
            let needs_build = doc.source_sha256 != current
                || doc.status != ToolStatus::Ready
                || !is_loaded(tool.name);
            if !needs_build {
                if let Err(e) = upsert(db, &doc).await {
                    error!("guardian: could not record '{}' as shipped: {e}", tool.name);
                }
                return;
            }
            info!(
                "guardian: updating shipped tool '{}' to {} and building it",
                tool.name,
                short_sha(&current)
            );
            doc.description = module.description.clone();
            doc.input_schema = module.input_schema.clone();
            doc.source = module.source.clone();
            doc.caps = module.caps.clone();
            doc.source_sha256 = current.clone();
            doc.status = ToolStatus::Building;
            doc.build_log_tail = String::new();
            doc.updated_at = now.clone();
            doc.shipped = Some(ShippedRecord { sha256: current, installed_at: now });
            if let Err(e) = upsert(db, &doc).await {
                error!("guardian: could not update the shipped tool '{}': {e}", tool.name);
                return;
            }
            build_and_register(db.clone(), Build { module, begun: doc.updated_at }).await;
        }
    }
}

/// `/guardian status <name>`: the record, whether the tool can run, the
/// replicant verdict when one is stored, and the build log tail.
fn status_human(d: &ToolDoc, avail: &Availability) -> String {
    let mut out = format!(
        "guardian '{}': {:?} | caps={:?} | toolchain={} | updated={}\n",
        d.name, d.status, d.caps, d.toolchain_version, d.updated_at
    );
    match avail.note(&d.name) {
        Some(note) => out.push_str(&format!("callable: no — {note}\n")),
        None => out.push_str("callable: yes\n"),
    }
    match &d.shipped {
        Some(rec) if rec.sha256 == d.source_sha256 => out.push_str(&format!(
            "shipped: yes, version {} (installed {})\n",
            short_sha(&rec.sha256),
            rec.installed_at
        )),
        Some(_) => out.push_str("shipped: yes, edited by the operator (not updated at boot)\n"),
        None => {}
    }
    if let Some(r) = &d.replicant {
        out.push_str(&format!(
            "replicant check: {} (model {}, judged {})\n",
            r.verdict, r.model, r.judged_at
        ));
    }
    out.push_str(&format!("--- build log tail ---\n{}", d.build_log_tail));
    out
}

/// One `/guardian list` row.
fn list_row(d: &ToolDoc, avail: &Availability) -> String {
    let state = match avail {
        Availability::Callable
        | Availability::Proposed
        | Availability::Building
        | Availability::Failed => format!("{:?}", d.status),
        Availability::ToolchainMismatch { built_with, current } => format!(
            "{:?}, NOT LOADED: toolchain {built_with}, image carries {current}",
            d.status
        ),
        Availability::ArtifactNotLoaded => {
            format!("{:?}, NOT LOADED: artifact missing or not the one on record", d.status)
        }
    };
    let origin = match &d.shipped {
        Some(rec) if rec.sha256 == d.source_sha256 => " (shipped)",
        Some(_) => " (shipped, edited)",
        None => "",
    };
    format!("  {}{origin} [{state}] caps={:?} — {}\n", d.name, d.caps, d.description)
}

async fn list_human(db: &WardsonDbClient) -> String {
    let docs = match all_docs(db).await {
        Ok(docs) => docs,
        Err(why) => return why,
    };
    if docs.is_empty() {
        return "guardian: no dynamic tools defined.".to_string();
    }
    let mut out = format!("=== Guardian dynamic tools ({}) ===\n", docs.len());
    let mut unloaded = 0usize;
    for d in docs {
        let avail = availability_now(&d);
        if matches!(
            avail,
            Availability::ToolchainMismatch { .. } | Availability::ArtifactNotLoaded
        ) {
            unloaded += 1;
        }
        out.push_str(&list_row(&d, &avail));
    }
    if unloaded > 0 {
        out.push_str(&format!(
            "{unloaded} built tool(s) are not loaded and cannot run — /guardian rebuild --all \
             rebuilds them.\n"
        ));
    }
    out
}

// ── background build ──

/// Builds run one at a time. They share cargo's home, which each removes at
/// its end, and its target directory, for whose lock a second one waited in
/// its own time.
static ONE_BUILD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One build of a module, and which record it was begun for: that one's
/// `updated_at` as it was written. A tool can be defined again as it is while
/// its first build still compiles. The second has the same source, so a build
/// that came out well is its own as well, and it is built no second time; one
/// that failed says nothing of the second's.
struct Build {
    module: ValidatedModule,
    begun: String,
}

async fn build_and_register(db: Arc<WardsonDbClient>, of: Build) {
    let _alone = ONE_BUILD.lock().await;
    // Deleted, defined anew or built already while this one waited.
    if record_that_waits(&db, &of, false).await.is_none() {
        return;
    }
    let module = &of.module;
    let tv = toolchain_version();
    let env = build_env(&module.name);
    let paths = match embra_guardian::scaffold(base(), module) {
        Ok(p) => p,
        Err(e) => return mark_failed(&db, &of, &tv, &format!("scaffold: {e}")).await,
    };
    match build::build(&paths, &env, build::DEFAULT_BUILD_TIMEOUT).await {
        Ok(art) => match embra_guardian::runtime() {
            // Looked at before the module is put in: what is put in runs.
            Some(_) if record_that_waits(&db, &of, true).await.is_none() => {}
            Some(rt) => match rt.compile_insert(
                &module.name,
                &module.description,
                module.input_schema.clone(),
                module.caps.clone(),
                &art.wasm,
            ) {
                Ok(()) => {
                    // Another build of the tool is loaded: the connections
                    // the one before it held are not the new one's.
                    ws::registry().close_tool(&module.name, "the tool was built again");
                    // The hash of the bytes just loaded: what boot reconcile
                    // demands of the file on DATA (`artifact_check`).
                    let artifact = Some(sha256_hex_bytes(&art.wasm));
                    mark(&db, &of, &tv, ToolStatus::Ready, &art.log_tail, artifact).await;
                    info!("guardian: '{}' ready", module.name);
                }
                Err(e) => {
                    mark_failed(&db, &of, &tv, &format!("wasm load: {e}")).await
                }
            },
            None => mark_failed(&db, &of, &tv, "overlay not initialized").await,
        },
        Err(e) => mark_failed(&db, &of, &tv, &format!("{e}")).await,
    }
}

/// The pause before a record that could not be read is read again for its
/// build's outcome: one more of them at each try, up to fifteen.
const OUTCOME_RETRY: std::time::Duration = if cfg!(test) { std::time::Duration::from_millis(2) } else { std::time::Duration::from_secs(2) };

/// How often it is tried, over about nine minutes: a database that starts
/// again is there by then.
const OUTCOME_TRIES: u32 = 24;

/// The record that waits for this build: `Building`, with its source, and
/// written as the build began, or, once it came out well (`built`), since. None
/// where it does not wait, with the reason in the log.
async fn record_that_waits(db: &WardsonDbClient, of: &Build, built: bool) -> Option<ToolDoc> {
    let m = &of.module;
    // A read that fails is tried again and never taken for no record: that
    // would write the verdict and the mark of a shipped tool away.
    let mut tries = 0;
    let record = loop {
        match load_doc(db, &m.name).await {
            Ok(record) => break record,
            Err(why) if tries == OUTCOME_TRIES => {
                error!("{why}: how the build of '{}' ended is not on record, and the next boot marks it failed", m.name);
                return None;
            }
            Err(why) => {
                if tries == 0 {
                    warn!("{why}: the build of '{}' has ended, and its record is asked for again", m.name);
                }
                tries += 1;
                tokio::time::sleep(OUTCOME_RETRY * tries.min(15)).await;
            }
        }
    };
    // Deleted while it was built: what the build left goes as well. A
    // record made anew for it had no verdict and no mark of a shipped tool,
    // and the deleted tool was listed, and loaded, again.
    let Some(d) = record else {
        info!("guardian: '{}' was deleted while it was built, and stays deleted", m.name);
        take_away(&m.name);
        return None;
    };
    // Defined anew meanwhile: the record is the other module's, and that
    // one's build says how it ended.
    if !d.source_matches(&m.source) {
        info!("guardian: '{}' was defined anew while an earlier module of it was built; that build's outcome is not recorded", m.name);
        return None;
    }
    // Deleted, and proposed again with the source it had: it waits for the
    // operator's word. Marked ready by a build of before, it ran without.
    if d.status != ToolStatus::Building {
        info!("guardian: '{}' is on record as {:?} and waits for no build; the outcome of an earlier one is not recorded", m.name, d.status);
        return None;
    }
    // Defined again with the source it had: that one's build comes next.
    if !built && d.updated_at != of.begun {
        info!("guardian: '{}' waits for the build that was begun at {}; the outcome of the one before it is not recorded", m.name, d.updated_at);
        return None;
    }
    Some(d)
}

/// Persist a build's outcome: `artifact_sha256` is the hash of the loaded
/// artifact on success and `None` on a failure, which trusts no artifact.
async fn mark(
    db: &WardsonDbClient,
    of: &Build,
    tv: &str,
    status: ToolStatus,
    log_tail: &str,
    artifact_sha256: Option<String>,
) {
    let now = chrono::Utc::now().to_rfc3339();
    // Load-merge so fields not derivable from the module — the replicant
    // verdict and the original created_at — survive proposed→building→
    // ready/failed.
    let Some(mut d) = record_that_waits(db, of, status == ToolStatus::Ready).await else { return };
    d.status = status;
    d.toolchain_version = tv.to_string();
    d.build_log_tail = log_tail.chars().take(8 * 1024).collect();
    d.artifact_sha256 = artifact_sha256;
    d.updated_at = now;
    if let Err(e) = write_over(db, &d).await {
        error!("guardian: failed to persist status for '{}': {e}", of.module.name);
    }
}

async fn mark_failed(db: &WardsonDbClient, of: &Build, tv: &str, why: &str) {
    warn!("guardian: build failed for '{}': {}", of.module.name, why);
    mark(db, of, tv, ToolStatus::Failed, why, None).await;
}

// ── meta-tool backends (called from tools/guardian.rs) ──

/// Add `callable` (and `note`, when it is false) to a model-facing tool
/// object. `status` stays the recorded build status; `callable` is what
/// decides whether an invoke can succeed.
fn stamp_availability(v: &mut Value, d: &ToolDoc, avail: &Availability) {
    let Some(obj) = v.as_object_mut() else { return };
    obj.insert("callable".into(), Value::Bool(*avail == Availability::Callable));
    if let Some(note) = avail.note(&d.name) {
        obj.insert("note".into(), Value::String(note));
    }
}

/// `guardian_list` — machine-readable inventory for the model.
pub async fn list_for_model(db: &WardsonDbClient) -> Result<String, String> {
    let docs = all_docs(db).await?;
    let arr: Vec<Value> = docs
        .iter()
        .map(|d| {
            let mut v = serde_json::json!({
                "name": d.name,
                "description": d.description,
                "capabilities": d.caps,
                "status": format!("{:?}", d.status).to_lowercase(),
                "input_schema": d.input_schema,
                "shipped": d.shipped.is_some(),
            });
            stamp_availability(&mut v, d, &availability_now(d));
            v
        })
        .collect();
    serde_json::to_string(&serde_json::json!({ "tools": arr })).map_err(|e| e.to_string())
}

/// The invoke error for a tool on record that is not in the overlay.
fn not_callable_message(d: &ToolDoc, avail: &Availability) -> String {
    let status = format!("{:?}", d.status).to_lowercase();
    let why = avail.note(&d.name).unwrap_or_default();
    format!(
        "guardian: tool '{}' is not callable (status: {status}) — {why}",
        d.name
    )
}

/// `guardian_call` backend. `action` = `invoke` | `status`.
pub async fn guardian_call(
    db: &WardsonDbClient,
    action: &str,
    tool: &str,
    input: Value,
) -> Result<String, DispatchError> {
    match action {
        "status" => match load_doc(db, tool).await {
            Err(why) => Err(DispatchError::Handler(why)),
            Ok(Some(d)) => {
                let mut v = serde_json::json!({
                    "name": d.name,
                    "status": format!("{:?}", d.status).to_lowercase(),
                    "capabilities": d.caps,
                    "toolchain_version": d.toolchain_version,
                    "updated_at": d.updated_at,
                    "build_log_tail": d.build_log_tail,
                });
                stamp_availability(&mut v, &d, &availability_now(&d));
                Ok(v.to_string())
            }
            Ok(None) => Err(DispatchError::Handler(format!(
                "guardian: no such tool '{tool}'"
            ))),
        },
        "invoke" => {
            let rt = embra_guardian::runtime().ok_or_else(|| {
                DispatchError::Handler("guardian: runtime not initialized".into())
            })?;
            // Made first: what the operator takes away after this, the call
            // opens nothing by.
            let standing = ws::Standing::of(ws::registry(), tool);
            let compiled = match rt.get(tool) {
                Some(t) => t,
                None => {
                    return Err(DispatchError::Handler(match load_doc(db, tool).await {
                        Err(why) => format!("{why}, and it is not loaded"),
                        Ok(Some(d)) => not_callable_message(&d, &availability_now(&d)),
                        Ok(None) => format!(
                            "guardian: tool '{tool}' is not callable (status: not found). \
                             Use guardian_list to see what exists."
                        ),
                    }));
                }
            };
            // Build the per-call grant from the tool's declared caps. The
            // validator already KNOWN_CAPS-checked these; we only wire the
            // host-side primitive for each one declared. A declared cap
            // whose backend is unconfigured (no Brave key) degrades to a
            // structured "not configured" envelope inside the guard — it
            // does NOT fail the call.
            let mut caps = embra_guardian::Capabilities::none();
            let wants_http = compiled.caps.iter().any(|c| c == embra_guardian::abi::CAP_HTTP_GET);
            let wants_request =
                compiled.caps.iter().any(|c| c == embra_guardian::abi::CAP_HTTP_REQUEST);
            // The fetch budget: the default, or what an `http_request`
            // input asks with `timeout_ms`, up to the ceiling. The policy
            // and the deadline both follow it.
            let budget = if wants_request {
                fetch_budget(&input)
            } else {
                embra_guardian::EgressPolicy::default().timeout
            };
            let wants_search =
                compiled.caps.iter().any(|c| c == embra_guardian::abi::CAP_WEB_SEARCH);
            let wants_ws = compiled.caps.iter().any(|c| c == embra_guardian::abi::CAP_WEBSOCKET);
            // Before setup there is no config: public hosts only and no
            // secrets, never a failed call. One that could not be read is
            // another thing: a call without it would carry a stored secret
            // out, with nothing to know it by.
            let cfg = if wants_http || wants_request || wants_search || wants_ws {
                crate::config::config_if_set_up(db).await.map_err(|e| {
                    DispatchError::Handler(format!(
                        "guardian: the call was not made. The operator's stored secrets and private hosts are in the configuration, and it could not be read ({e}). Try again in a moment."
                    ))
                })?
            } else {
                None
            };
            if wants_http || wants_request {
                // The policy takes the allowlist, and a tool with
                // http_request the secrets.
                match http_for(standing.clone()) {
                    Ok(http) => {
                        caps.http = Some(http);
                        caps.http_policy = embra_guardian::EgressPolicy {
                            private_hosts: cfg
                                .as_ref()
                                .and_then(|c| c.guardian_private_hosts.clone())
                                .unwrap_or_default(),
                            timeout: budget,
                            ..Default::default()
                        };
                        if wants_request {
                            caps.secrets = cfg.as_ref().map(secrets_from).unwrap_or_default();
                            // `save_to` lands under the workspace through
                            // the brain's sink; the broker never resolves a
                            // path. The handle is captured here, in the
                            // async arm, for the blocking thread the call
                            // runs on.
                            caps.files = Some(Arc::new(save::WorkspaceSink::new(
                                tokio::runtime::Handle::current(),
                            )));
                        }
                    }
                    Err(e) => {
                        return Err(DispatchError::Handler(format!(
                            "guardian: http capability init failed: {e}"
                        )));
                    }
                }
            }
            if wants_search && let Some(key) = read_brave_key() {
                match search_for(standing.clone(), &key) {
                    Ok(search) => caps.search = Some(search),
                    Err(e) => {
                        return Err(DispatchError::Handler(format!(
                            "guardian: web_search capability init failed: {e}"
                        )));
                    }
                }
            }
            // A tool with `websocket` reaches its own connections through a
            // broker made for this one call: the tool's name, the call's
            // budget (the I/O of its operations and its wait) and a flag an
            // operator's stop sets. The guard applies the egress policy and
            // adds the operator's secrets at open, as it does for a request.
            let ws_budget = embra_guardian::ws::call_budget(&input);
            let stop = Arc::new(ws::StopFlag::default());
            let mut stop_guard = None;
            if wants_ws {
                let tls = crate::net::roots().rustls_client_config().map_err(|e| {
                    DispatchError::Handler(format!("guardian: websocket capability init failed: {e}"))
                })?;
                caps.websocket = Some(Arc::new(ws::CallBroker::new(
                    standing,
                    tokio::runtime::Handle::current(),
                    Arc::new(tls),
                    ws_budget,
                    stop.clone(),
                )));
                if !(wants_http || wants_request) {
                    caps.http_policy = embra_guardian::EgressPolicy {
                        private_hosts: cfg
                            .as_ref()
                            .and_then(|c| c.guardian_private_hosts.clone())
                            .unwrap_or_default(),
                        ..Default::default()
                    };
                }
                if !wants_request {
                    caps.secrets = cfg.as_ref().map(secrets_from).unwrap_or_default();
                }
                // The dispatch future is dropped by an operator's stop while
                // the sandbox's thread goes on: the guard then ends the
                // call's waits, and the broker closes what the call opened.
                stop_guard = Some(ws::StopOnDrop::new(stop.clone()));
            }
            // A request that carries one of the operator's stored secrets is
            // refused by the broker before the transport, whatever capability
            // carries it (`Capabilities.outbound_secrets`).
            if wants_http || wants_request || wants_search || wants_ws {
                caps.outbound_secrets = Arc::new(crate::secrets::collect(cfg.as_ref()));
            }
            let input_str = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
            let module = compiled.module.clone();
            let deadline = call_deadline(&compiled.caps, budget, ws_budget);
            let started = std::time::Instant::now();
            let res = tokio::task::spawn_blocking(move || {
                rt.host().call(
                    &module,
                    &input_str,
                    caps,
                    deadline,
                    embra_guardian::host::DEFAULT_MEMORY_CAP,
                )
            })
            .await
            .map_err(|e| DispatchError::Handler(format!("guardian: task join: {e}")))?;
            // The call came back: nothing is left to stop.
            if let Some(guard) = stop_guard {
                guard.disarm();
            }
            // One line per invoke, names and numbers only: the tool, how
            // long, whether the sandbox answered, how much. Never the input
            // or the output (a sandbox error names no guest text either).
            // The turn trace and the activity strip carry `guardian_call`;
            // this is where the dynamic tool's own name reaches the log.
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            match &res {
                Ok(out) => info!(
                    target: "guardian",
                    tool = %tool, elapsed_ms, ok = true, bytes = out.len(),
                    "guardian: invoke"
                ),
                Err(e) => info!(
                    target: "guardian",
                    tool = %tool, elapsed_ms, ok = false, error = %e,
                    "guardian: invoke"
                ),
            }
            res.map_err(|ge| DispatchError::Handler(ge.into_handler_message(tool)))
        }
        other => Err(DispatchError::Handler(format!(
            "guardian: action must be \"invoke\" or \"status\", got \"{other}\""
        ))),
    }
}

#[cfg(test)]
mod secret_and_egress_tests {
    use super::*;

    /// `/guardian delete ../x` names nothing: the grammar refuses before the
    /// database or the filesystem is touched.
    #[tokio::test]
    async fn a_guardian_delete_of_a_bad_name_touches_nothing() {
        let server = wiremock::MockServer::start().await;
        let db = Arc::new(WardsonDbClient::from_url(&server.uri()));
        for bad in ["../x", "a/b", "..", "UPPER", "no", "has space"] {
            let out = delete(&db, bad).await;
            assert!(out.contains("is not a tool name"), "{bad}: {out}");
        }
        assert!(server.received_requests().await.unwrap_or_default().is_empty());
    }

    /// The docs taught `Authorization "Bearer <token>"`, and the parser kept
    /// the quote marks in the stored header. One matching pair comes off;
    /// a quote inside, an unmatched one and a nested pair stay as typed.
    #[test]
    fn a_quoted_secret_value_is_stored_without_its_quotes() {
        let set = |rest: &str| match parse_secret_args(rest).unwrap() {
            SecretOp::Set { value, .. } => value,
            other => panic!("expected a Set, got {other:?}"),
        };
        assert_eq!(set("graph.microsoft.com Authorization \"Bearer abc def\""), "Bearer abc def");
        assert_eq!(set("api.example.com X-API-Key \"k\""), "k");
        assert_eq!(set("api.example.com X-API-Key k\"q\"k"), "k\"q\"k", "quotes inside stay");
        assert_eq!(set("api.example.com X-API-Key \"open"), "\"open", "an unmatched quote is the value as typed");
        assert_eq!(set("api.example.com X-API-Key \"\"nested\"\""), "\"nested\"", "one pair only");
    }

    #[test]
    fn secret_args_parse_every_form_and_keep_the_value_whole() {
        assert_eq!(parse_secret_args("  ").unwrap(), SecretOp::List);
        assert_eq!(parse_secret_args("GitLab.OPS.example").unwrap(), SecretOp::Show("gitlab.ops.example".into()));
        assert_eq!(parse_secret_args("https://api.example.com/v1 remove").unwrap(), SecretOp::RemoveHost("api.example.com".into()));
        assert_eq!(
            parse_secret_args("api.example.com X-API-Key remove").unwrap(),
            SecretOp::RemoveHeader("api.example.com".into(), "x-api-key".into())
        );
        assert_eq!(
            parse_secret_args("gitlab.ops.example:8443 Authorization Bearer two words").unwrap(),
            SecretOp::Set { host: "gitlab.ops.example:8443".into(), header: "authorization".into(), value: "Bearer two words".into() }
        );
        assert!(parse_secret_args("api.example.com X Space v").is_ok(), "the value takes the rest");
        assert!(parse_secret_args("api.example.com [bad] v").unwrap_err().contains("header name"));
        assert!(parse_secret_args("api.example.com X-API-Key").unwrap_err().contains("give the value"));
        assert!(parse_secret_args("user@host X-API-Key v").is_err(), "a host with userinfo is refused");
        for typed in ["[2001:db8::1]:8443", "[2001:db8::1]", "https://[2001:db8::1]/x"] {
            let why = parse_secret_args(&format!("{typed} X-API-Key v")).unwrap_err();
            assert!(why.contains("IPv6 address") && why.ends_with("a secret for one goes with no request: give the host's name"), "{typed}: {why}");
            assert!(parse_secret_args(&format!("{typed} remove")).is_ok(), "{typed}: one that is stored goes");
        }
    }

    /// What was opened with a secret ends when the operator removes it or
    /// stores another value in its place. The same value again, or one more
    /// header, takes nothing away.
    #[test]
    fn a_secret_that_is_replaced_is_taken_away_as_a_removed_one_is() {
        let mut secrets = HostSecrets::new();
        let mut typed = |args: &str| secret_step(parse_secret_args(args).unwrap(), &mut secrets);
        for (args, taken) in [
            ("api.example.com X-Key one", None),
            ("api.example.com X-Key one", None),
            ("api.example.com X-Other two", None),
            ("api.example.com:8443 X-Key other", None),
            ("API.example.com x-key two", Some("api.example.com")),
            ("api.example.com:8443 X-Key two", Some("api.example.com:8443")),
            ("api.example.com X-Key remove", Some("api.example.com")),
            ("api.example.com X-Key remove", None),
            ("api.example.com remove", Some("api.example.com")),
            ("api.example.com remove", None),
        ] {
            let (reply, of) = typed(args);
            assert_eq!(of.as_deref(), taken, "{args}: {reply}");
        }
    }

    /// `host` and `host:443` are one place, where a request is given the
    /// later spelling's secret: kept apart, a new value under the other one
    /// closed nothing and was not the one that is sent, and what was removed
    /// under one went on going out under the other. Each is taken for the
    /// one without the port, those an earlier release stored too.
    #[test]
    fn a_host_and_its_port_443_are_one_place_with_one_spelling() {
        let stored = |of: &[(&str, &[(&str, &str)])]| -> HostSecrets {
            of.iter().map(|(host, headers)| (host.to_string(), headers.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect())).collect()
        };
        for typed in ["api.example.com", "api.example.com:443", "https://API.example.com:443/v1"] {
            let mut secrets = HostSecrets::new();
            let mut step = |args: &str| secret_step(parse_secret_args(&format!("{typed} {args}")).unwrap(), &mut secrets).1;
            assert_eq!(step("X-Key one"), None);
            assert_eq!(step("X-Key two").as_deref(), Some("api.example.com"), "{typed}: replaced");
            assert_eq!(secrets, stored(&[("api.example.com", &[("x-key", "two")])]), "{typed}");
        }

        // As an earlier release stored both.
        let both = || stored(&[("api.example.com", &[("x-key", "one"), ("x-other", "kept")]), ("api.example.com:443", &[("x-key", "two")]), ("api.example.com:8443", &[("x-key", "another place")])]);
        let after = |args: &str| {
            let mut secrets = both();
            let (reply, of) = secret_step(parse_secret_args(args).unwrap(), &mut secrets);
            (reply, of, secrets)
        };
        let (reply, _, secrets) = after("api.example.com:443");
        assert_eq!(reply, "guardian: secrets for api.example.com: x-key, x-other (names only; values never shown)");
        assert_eq!(secrets["api.example.com"]["x-key"], "two", "the one that went with the requests");
        assert_eq!(after("api.example.com X-Key two").1, None, "that value again takes nothing away");
        assert_eq!(after("api.example.com X-Key one").1.as_deref(), Some("api.example.com"));
        let (_, of, secrets) = after("api.example.com remove");
        assert_eq!((of.as_deref(), secrets), (Some("api.example.com"), stored(&[("api.example.com:8443", &[("x-key", "another place")])])), "nothing of the place is left");
    }

    /// What only shows the stored secrets writes nothing, also where they
    /// are kept as an earlier release did.
    #[tokio::test]
    async fn a_list_of_the_secrets_writes_nothing() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let secrets = serde_json::json!({"api.example.com": {"x-key": "one"}, "api.example.com:443": {"x-key": "two"}});
        mem.put(
            "config.system",
            serde_json::json!({
                "_id": "config", "name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "phase2", "created_at": "", "version": "test",
                "kg_temporal_window_secs": 1800, "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50, "guardian_secrets": secrets
            }),
        );
        let db = Arc::new(db);
        assert_eq!(secret_cmd(&db, "").await, "guardian: secrets stored for 1 host(s): api.example.com (x-key)");
        assert!(secret_cmd(&db, "api.example.com:443").await.contains("secrets for api.example.com: x-key"));
        assert_eq!(mem.docs("config.system")[0]["guardian_secrets"], secrets);
        secret_cmd(&db, "api.example.com X-Other three").await;
        assert_eq!(mem.docs("config.system")[0]["guardian_secrets"], serde_json::json!({"api.example.com": {"x-key": "two", "x-other": "three"}}));
    }

    #[test]
    fn secrets_are_flattened_lowercase_for_the_guard() {
        let mut cfg: SystemConfig = serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50,
        }))
        .unwrap();
        assert!(secrets_from(&cfg).is_empty());
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer t".to_string());
        let mut secrets = std::collections::BTreeMap::new();
        secrets.insert("GitLab.ops.example".to_string(), headers);
        cfg.guardian_secrets = Some(secrets);
        let flat = secrets_from(&cfg);
        assert_eq!(flat.len(), 1);
        assert_eq!((flat[0].host.as_str(), flat[0].name.as_str(), flat[0].value.as_str()), ("gitlab.ops.example", "authorization", "Bearer t"));
    }

    /// Where a secret goes is said where it is stored: a host without a port
    /// is port 443 and no other, and a secret for another port of the same
    /// host is a secret of its own.
    #[test]
    fn the_stored_reply_names_the_host_and_the_port() {
        let bare = secret_stored_reply("gitlab.example.com", "private-token");
        assert!(bare.contains("stored for gitlab.example.com: header 'private-token'"), "{bare}");
        assert!(bare.contains("to gitlab.example.com on port 443, and to no other port"), "{bare}");
        let ported = secret_stored_reply("gitlab.example.com:8443", "private-token");
        assert!(ported.contains("stored for gitlab.example.com:8443: header"), "{ported}");
        assert!(ported.contains("to gitlab.example.com on port 8443, and to no other port"), "{ported}");
    }

    /// The guard compares hosts alone and opens no URL with an IPv6 address
    /// in it, so an entry with a port or of such an address stood for
    /// nothing, and was taken all the same. It is refused, with what to type
    /// for it; one that is stored is listed as what it is, and removed as it
    /// stands.
    #[test]
    fn an_egress_entry_is_a_host_without_a_port() {
        assert!(!embra_guardian::caps::host_matches("gitlab.example.com", "gitlab.example.com:8443"));
        for typed in ["gitlab.example.com:8443", "https://gitlab.example.com:8443/group", "10.0.2.7:8443"] {
            let why = parse_egress_args(&format!("allow {typed}")).unwrap_err();
            let host = if typed.starts_with("10.") { "10.0.2.7" } else { "gitlab.example.com" };
            assert!(why.contains("without a port") && why.ends_with(&format!("/guardian egress allow {host}")), "{typed}: {why}");
        }
        assert_eq!(parse_egress_args("deny gitlab.example.com:8443").unwrap(), EgressOp::Deny("gitlab.example.com:8443".into()));
        for typed in ["fd00::5", "[fd00::5]", "https://[fd00::5]:8443/"] {
            let why = parse_egress_args(&format!("allow {typed}")).unwrap_err();
            assert!(why.contains("IPv6 address") && why.ends_with("give the host's name") && !why.contains("/guardian egress allow"), "{typed}: {why}");
        }
        let listed = |entries: &[&str]| egress_step(EgressOp::List, &mut entries.iter().map(|entry| entry.to_string()).collect()).0;
        assert_eq!(listed(&["10.0.2.5", "gitlab.example.com"]), "guardian: private hosts the tools may reach: 10.0.2.5, gitlab.example.com");
        assert_eq!(
            listed(&["10.0.2.5", "fd00::5", "gitlab.example.com:8443"]),
            "guardian: private hosts the tools may reach: 10.0.2.5. These entries admit nothing, for an entry is a name or an IPv4 address without a port: \
             fd00::5, gitlab.example.com:8443. /guardian egress deny <entry> removes one."
        );
        assert!(listed(&["fd00::5"]).starts_with("guardian: private hosts the tools may reach: none. These entries admit nothing"));
        assert_eq!(egress_step(EgressOp::Deny("fd00::5".into()), &mut vec!["fd00::5".into()]).1, Some("fd00::5".to_string()));
    }

    #[test]
    fn egress_args_allow_private_hosts_and_never_loopback() {
        assert_eq!(parse_egress_args("").unwrap(), EgressOp::List);
        assert_eq!(parse_egress_args("list").unwrap(), EgressOp::List);
        assert_eq!(parse_egress_args("allow https://GitLab.ops.example/").unwrap(), EgressOp::Allow("gitlab.ops.example".into()));
        assert_eq!(parse_egress_args("allow 172.16.10.187").unwrap(), EgressOp::Allow("172.16.10.187".into()));
        assert_eq!(parse_egress_args("deny gitlab.ops.example").unwrap(), EgressOp::Deny("gitlab.ops.example".into()));
        for lo in ["allow localhost", "allow 127.0.0.1", "allow ::1", "allow 169.254.169.254", "allow 1.1.1.1"] {
            let err = parse_egress_args(lo).unwrap_err();
            assert!(err.contains("not a private host"), "{lo}: {err}");
        }
        assert!(parse_egress_args("allow").unwrap_err().contains("give the host"));
        assert!(parse_egress_args("open x").unwrap_err().contains("unknown egress action"));
    }
}

#[cfg(test)]
mod shipped_tests {
    use super::*;

    fn shipped_doc(source_sha: &str, shipped_sha: &str, status: ToolStatus) -> ToolDoc {
        let mut d = ToolDoc::building("web_search", "d", serde_json::json!({}), "src", vec![], "1.98.1", "t");
        d.source_sha256 = source_sha.to_string();
        d.status = status;
        d.shipped = Some(ShippedRecord { sha256: shipped_sha.to_string(), installed_at: "t".into() });
        d
    }

    fn operator_doc(source_sha: &str) -> ToolDoc {
        let mut d = ToolDoc::building("web_search", "d", serde_json::json!({}), "src", vec![], "1.98.1", "t");
        d.source_sha256 = source_sha.to_string();
        d.status = ToolStatus::Ready;
        d
    }

    const KNOWN: &[&str] = &["old", "cur"];

    /// A proposal waits for the operator, a shipped module's own text in it
    /// or not: the intelligence proposed one that the operator had deleted,
    /// and the next boot took it for the image's and built it.
    #[test]
    fn a_proposal_that_repeats_a_shipped_module_still_waits_for_the_operator() {
        for known in ["old", "cur", "theirs"] {
            for declined in [true, false] {
                let mut proposed = operator_doc(known);
                proposed.status = ToolStatus::Proposed;
                assert_eq!(shipped_decision(Some(&proposed), "cur", KNOWN, declined, false), ShippedDecision::LeaveOperator, "{known}");
            }
        }
    }

    #[test]
    fn a_missing_shipped_tool_is_installed_unless_declined() {
        assert_eq!(shipped_decision(None, "cur", KNOWN, false, false), ShippedDecision::Install);
        assert_eq!(shipped_decision(None, "cur", KNOWN, true, false), ShippedDecision::Declined);
    }

    #[test]
    fn an_up_to_date_shipped_tool_needs_nothing() {
        let d = shipped_doc("cur", "cur", ToolStatus::Ready);
        assert_eq!(shipped_decision(Some(&d), "cur", KNOWN, false, true), ShippedDecision::UpToDate);
        // A decline on file changes nothing once a record exists.
        assert_eq!(shipped_decision(Some(&d), "cur", KNOWN, true, true), ShippedDecision::UpToDate);
    }

    #[test]
    fn an_unedited_shipped_tool_is_updated_when_it_needs_a_build() {
        // The shipped source moved.
        let d = shipped_doc("old", "old", ToolStatus::Ready);
        assert_eq!(shipped_decision(Some(&d), "cur", KNOWN, false, true), ShippedDecision::Update);
        // The last build failed.
        let d = shipped_doc("cur", "cur", ToolStatus::Failed);
        assert_eq!(shipped_decision(Some(&d), "cur", KNOWN, false, false), ShippedDecision::Update);
        // Built, but not loaded (a toolchain bump).
        let d = shipped_doc("cur", "cur", ToolStatus::Ready);
        assert_eq!(shipped_decision(Some(&d), "cur", KNOWN, false, false), ShippedDecision::Update);
    }

    #[test]
    fn an_edited_shipped_tool_is_left_alone() {
        let d = shipped_doc("mine", "old", ToolStatus::Ready);
        assert_eq!(shipped_decision(Some(&d), "cur", KNOWN, false, true), ShippedDecision::LeaveEdited);
        assert_eq!(shipped_decision(Some(&d), "cur", KNOWN, false, false), ShippedDecision::LeaveEdited);
    }

    /// `/guardian-define` under a shipped tool's name: the record keeps
    /// where the tool came from, so an edit reads as one at boot, in the
    /// status and in the list, and the shipped source pasted again is the
    /// shipped tool.
    #[test]
    fn a_shipped_tool_defined_again_keeps_its_shipped_record() {
        assert!(carried_shipped(None).is_none(), "nothing replaced");
        assert!(carried_shipped(Some(&operator_doc("theirs"))).is_none(), "an operator's own tool");
        let carried = carried_shipped(Some(&shipped_doc("cur", "cur", ToolStatus::Ready))).expect("the shipped record");
        assert_eq!(carried.sha256, "cur");

        let mut edited = operator_doc("mine");
        edited.shipped = Some(carried.clone());
        assert_eq!(shipped_decision(Some(&edited), "cur", KNOWN, false, true), ShippedDecision::LeaveEdited);
        assert_eq!(shipped_decision(Some(&edited), "newer", KNOWN, false, true), ShippedDecision::LeaveEdited, "a later image leaves it too");
        let status = status_human(&edited, &Availability::Callable);
        assert!(status.contains("shipped: yes, edited by the operator"), "{status}");
        assert!(list_row(&edited, &Availability::Callable).contains("web_search (shipped, edited)"));

        let mut same = operator_doc("cur");
        same.shipped = Some(carried);
        assert_eq!(shipped_decision(Some(&same), "cur", KNOWN, false, true), ShippedDecision::UpToDate);
        assert!(status_human(&same, &Availability::Callable).contains("shipped: yes, version cur"));
        assert!(list_row(&same, &Availability::Callable).contains("web_search (shipped)"));
    }

    #[test]
    fn an_operator_copy_of_a_shipped_version_is_adopted() {
        assert_eq!(shipped_decision(Some(&operator_doc("old")), "cur", KNOWN, false, true), ShippedDecision::Adopt);
        assert_eq!(shipped_decision(Some(&operator_doc("cur")), "cur", KNOWN, false, true), ShippedDecision::Adopt);
    }

    #[test]
    fn an_unrelated_tool_of_the_same_name_is_left_alone() {
        assert_eq!(shipped_decision(Some(&operator_doc("theirs")), "cur", KNOWN, false, true), ShippedDecision::LeaveOperator);
    }

    #[test]
    fn a_shipped_delete_records_the_decline_once() {
        let dir = std::env::temp_dir().join(format!("embra-guardian-declined-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state").join("guardian_declined");
        assert!(declined_names_at(&path).is_empty(), "missing file reads as empty");
        record_decline_at(&path, "web_search").unwrap();
        record_decline_at(&path, "web_search").unwrap();
        record_decline_at(&path, "other").unwrap();
        assert_eq!(declined_names_at(&path), vec!["web_search".to_string(), "other".to_string()]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "web_search\nother\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_list_and_status_name_a_shipped_tool() {
        let d = shipped_doc("cur", "cur", ToolStatus::Ready);
        assert!(list_row(&d, &Availability::Callable).contains("web_search (shipped) [Ready]"));
        assert!(status_human(&d, &Availability::Callable).contains("shipped: yes, version cur"));
        let e = shipped_doc("mine", "cur", ToolStatus::Ready);
        assert!(list_row(&e, &Availability::Callable).contains("(shipped, edited)"));
        assert!(status_human(&e, &Availability::Callable).contains("edited by the operator"));
        let o = operator_doc("x");
        assert!(!list_row(&o, &Availability::Callable).contains("shipped"));
        assert!(is_shipped_name("web_search") && !is_shipped_name("kg_scan"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(status: ToolStatus, toolchain: &str) -> ToolDoc {
        let mut d = ToolDoc::building(
            "word_count",
            "Counts words.",
            serde_json::json!({"type": "object", "properties": {}}),
            "// guardian-tool: word_count",
            vec![],
            toolchain,
            "2026-09-27T00:00:00Z",
        );
        d.status = status;
        d
    }

    /// The boot installs a shipped tool where there is no record of its
    /// name. A read that failed was taken for that: the operator's own module
    /// was written over, and its source was on record nowhere else. It is
    /// left as it is, by the boot, by a proposal of that name and by a
    /// definition, and no surface says that there is no such tool.
    #[tokio::test]
    async fn a_record_that_cannot_be_read_is_not_a_missing_one() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let db = Arc::new(db);
        let shipped = &embra_guardian::shipped::SHIPPED[0];
        let mut own = doc(ToolStatus::Ready, "1.98.1");
        own.name = shipped.name.to_string();
        own.source = "// the operator's own".to_string();
        let mut record = own.to_value();
        record["_id"] = serde_json::json!(shipped.name);
        mem.put(COLLECTION, record.clone());

        mem.fail_calls(COLLECTION, 0, 1);
        ensure_shipped_tool(&db, shipped, Path::new("/nonexistent/declined")).await;
        assert_eq!(mem.refused(), 1);
        assert_eq!(mem.docs(COLLECTION), [record.clone()]);

        // One that the operator deleted is not installed again, by the list as it is when its turn comes.
        let declined = std::env::temp_dir().join(format!("embra-declined-at-its-turn-{}", std::process::id()));
        std::fs::write(&declined, format!("{}\n", shipped.name)).unwrap();
        mem.clear(COLLECTION);
        ensure_shipped_tool(&db, shipped, &declined).await;
        assert!(mem.docs(COLLECTION).is_empty());
        std::fs::remove_file(&declined).unwrap();
        mem.put(COLLECTION, record.clone());

        mem.fail(COLLECTION, true);
        let unread = |answer: String| assert!(answer.contains("could not be read") && !answer.contains("no such") && !answer.contains("not found") && !answer.contains("no dynamic tools"), "{answer}");
        let never = || std::future::pending::<()>();
        for command in ["status x", "show x", "approve x", "reject x", "list", "rebuild x", "rebuild all"] {
            unread(handle_guardian_slash(&command.replace('x', shipped.name), &db, never()).await);
        }
        let DispatchError::Handler(why) = guardian_call(&db, "status", shipped.name, Value::Null).await.unwrap_err() else { panic!("a sentence") };
        unread(why);
        unread(list_for_model(&db).await.unwrap_err());
        let cfg = crate::config::tests_support::minimal_cfg();
        // A module that passes the first gate, under a name no shipped tool has.
        let module = embra_guardian::GUARDIAN_TEMPLATE;
        if embra_guardian::validate(module, &reserved_names()).is_ok() {
            let DispatchError::Handler(why) = propose(&db, &cfg, module).await.unwrap_err() else { panic!("a sentence") };
            unread(why.clone());
            assert!(why.contains("No proposal recorded"), "{why}");
        }
        mem.fail(COLLECTION, false);
        assert_eq!(mem.docs(COLLECTION), [record]);
    }

    /// What loads at boot is the artifact the record names (#12): the bytes
    /// the last build produced pass, other bytes do not, and a record from
    /// before the hash was kept does not load until a rebuild records one.
    #[test]
    fn a_ready_tool_loads_only_with_the_artifact_its_record_names() {
        let mut d = doc(ToolStatus::Ready, "1.98.1");
        let wasm = b"\0asm\x01\0\0\0";
        let why = artifact_check(&d, wasm).unwrap_err();
        assert!(why.contains("before artifacts were recorded"), "{why}");
        d.artifact_sha256 = Some(sha256_hex_bytes(wasm));
        assert_eq!(artifact_check(&d, wasm), Ok(()));
        let why = artifact_check(&d, b"\0asm\x01\0\0\0planted").unwrap_err();
        assert!(why.contains("not the one the record names"), "{why}");
    }

    /// A build's cargo home is its own and outside the workspace, so cargo's
    /// configuration discovery meets no file a tool can write; the target
    /// directory stays on DATA, where the artifact must survive a reboot.
    #[test]
    fn the_cargo_home_is_per_build_and_outside_the_workspace() {
        let env = build_env("web_search");
        assert!(!env.cargo_home.starts_with(GUARDIAN_BASE), "{}", env.cargo_home.display());
        assert!(env.cargo_home.ends_with("guardian-cargo-home-web_search"), "{}", env.cargo_home.display());
        assert_ne!(build_env("other").cargo_home, env.cargo_home);
        assert_eq!(env.target_dir, Path::new(GUARDIAN_BASE).join("target"));
    }

    #[test]
    fn availability_covers_every_recorded_status() {
        let mismatch = Availability::ToolchainMismatch {
            built_with: "1.94.1".into(),
            current: "1.98.1".into(),
        };
        // The case the record hides: `ready`, yet left out at boot.
        assert_eq!(availability(&doc(ToolStatus::Ready, "1.94.1"), "1.98.1", false), mismatch);
        assert_eq!(
            availability(&doc(ToolStatus::Ready, "1.98.1"), "1.98.1", false),
            Availability::ArtifactNotLoaded
        );
        assert_eq!(
            availability(&doc(ToolStatus::Proposed, "1.98.1"), "1.98.1", false),
            Availability::Proposed
        );
        assert_eq!(
            availability(&doc(ToolStatus::Building, "1.98.1"), "1.98.1", false),
            Availability::Building
        );
        assert_eq!(
            availability(&doc(ToolStatus::Failed, "1.98.1"), "1.98.1", false),
            Availability::Failed
        );
    }

    #[test]
    fn a_loaded_tool_is_callable_whatever_the_record_says() {
        // A re-define keeps the previous build in the overlay while the
        // record reads `building`.
        for status in [ToolStatus::Ready, ToolStatus::Building, ToolStatus::Failed] {
            assert_eq!(
                availability(&doc(status, "1.98.1"), "1.98.1", true),
                Availability::Callable
            );
        }
        assert_eq!(Availability::Callable.note("word_count"), None);
    }

    #[test]
    fn toolchain_mismatch_is_named_on_every_surface() {
        let d = doc(ToolStatus::Ready, "1.94.1");
        let avail = availability(&d, "1.98.1", false);

        let status = status_human(&d, &avail);
        assert!(status.contains("callable: no"), "{status}");
        assert!(status.contains("1.94.1") && status.contains("1.98.1"), "{status}");

        let row = list_row(&d, &avail);
        assert!(row.contains("NOT LOADED: toolchain 1.94.1, image carries 1.98.1"), "{row}");

        let err = not_callable_message(&d, &avail);
        assert!(err.contains("(status: ready)"), "{err}");
        assert!(err.contains("built with toolchain 1.94.1"), "{err}");

        let mut v = serde_json::json!({"name": "word_count", "status": "ready"});
        stamp_availability(&mut v, &d, &avail);
        assert_eq!(v["callable"], false);
        assert_eq!(v["status"], "ready");
        assert!(v["note"].as_str().unwrap().contains("1.94.1"), "{v}");
    }

    #[test]
    fn a_callable_tool_gets_no_note() {
        let d = doc(ToolStatus::Ready, "1.98.1");
        let avail = availability(&d, "1.98.1", true);

        assert!(status_human(&d, &avail).contains("callable: yes"));
        assert_eq!(list_row(&d, &avail), "  word_count [Ready] caps=[] — Counts words.\n");

        let mut v = serde_json::json!({"name": "word_count"});
        stamp_availability(&mut v, &d, &avail);
        assert_eq!(v, serde_json::json!({"name": "word_count", "callable": true}));
    }

    #[test]
    fn rebuild_decision_covers_every_recorded_status() {
        use RebuildDecision::*;
        let now = "1.98.1";
        // Left out at boot by a toolchain bump: the case the command exists for.
        assert_eq!(rebuild_decision(&doc(ToolStatus::Ready, "1.94.1"), now, false), Rebuild);
        // Same toolchain, artifact gone.
        assert_eq!(rebuild_decision(&doc(ToolStatus::Ready, now), now, false), Rebuild);
        assert_eq!(rebuild_decision(&doc(ToolStatus::Failed, now), now, false), Rebuild);
        assert_eq!(rebuild_decision(&doc(ToolStatus::Failed, "1.94.1"), now, false), Rebuild);
        assert_eq!(rebuild_decision(&doc(ToolStatus::Ready, now), now, true), UpToDate);
        assert_eq!(rebuild_decision(&doc(ToolStatus::Building, now), now, false), AlreadyBuilding);
        // A re-define in flight: the old build is loaded, a new one owns the record.
        assert_eq!(rebuild_decision(&doc(ToolStatus::Building, now), now, true), AlreadyBuilding);
    }

    #[test]
    fn rebuild_never_builds_a_proposal() {
        // Building a proposal is the operator's approval. Whatever the
        // toolchain or the overlay say, rebuild leaves it to /guardian approve.
        for toolchain in ["1.94.1", "1.98.1"] {
            for loaded in [false, true] {
                assert_eq!(
                    rebuild_decision(&doc(ToolStatus::Proposed, toolchain), "1.98.1", loaded),
                    RebuildDecision::AwaitingApproval
                );
            }
        }
    }

    #[test]
    fn rebuild_target_parses_one_name_or_all() {
        assert_eq!(parse_rebuild_target("--all"), RebuildTarget::All);
        assert_eq!(parse_rebuild_target("  --all  "), RebuildTarget::All);
        assert_eq!(parse_rebuild_target("word_count"), RebuildTarget::One("word_count"));
        assert_eq!(parse_rebuild_target(" word_count\n"), RebuildTarget::One("word_count"));
        for bad in ["", "   ", "--force", "-a", "word_count extra", "--all word_count", "a --all"] {
            assert_eq!(parse_rebuild_target(bad), RebuildTarget::Usage, "{bad:?}");
        }
    }

    #[test]
    fn unloaded_and_failed_tools_point_at_rebuild() {
        let stale = doc(ToolStatus::Ready, "1.94.1");
        let note = availability(&stale, "1.98.1", false).note("word_count").unwrap();
        assert!(note.contains("/guardian rebuild word_count"), "{note}");
        let failed = doc(ToolStatus::Failed, "1.98.1");
        let note = availability(&failed, "1.98.1", false).note("word_count").unwrap();
        assert!(note.contains("/guardian rebuild word_count"), "{note}");
        // A proposal is pointed at approve, never at rebuild.
        let proposed = doc(ToolStatus::Proposed, "1.98.1");
        let note = availability(&proposed, "1.98.1", false).note("word_count").unwrap();
        assert!(note.contains("/guardian approve word_count"), "{note}");
        assert!(!note.contains("rebuild"), "{note}");
    }

    #[test]
    fn gates_text_tells_the_three_outcomes_apart() {
        let record = |verdict: &str| {
            Some(ReplicantRecord {
                verdict: verdict.into(),
                touched_lines: vec![],
                rationale: String::new(),
                model: "opus-5".into(),
                judged_at: "2026-09-27T00:00:01Z".into(),
            })
        };
        assert!(gates_passed_text(&record("allow")).ends_with("and the replicant check"));
        assert!(gates_passed_text(&record("escalate")).contains("ESCALATED"));
        assert!(gates_passed_text(&None).contains("no soul is sealed"));
    }

    #[test]
    fn batch_guard_releases_the_flag() {
        assert!(!REBUILD_BATCH.swap(true, Ordering::SeqCst), "no batch runs in tests");
        drop(BatchGuard);
        assert!(!REBUILD_BATCH.load(Ordering::SeqCst));
    }

    #[test]
    fn status_shows_the_stored_replicant_verdict() {
        let mut d = doc(ToolStatus::Proposed, "1.98.1");
        d.replicant = Some(ReplicantRecord {
            verdict: "escalate".into(),
            touched_lines: vec![],
            rationale: "borderline".into(),
            model: "opus-5".into(),
            judged_at: "2026-09-27T00:00:01Z".into(),
        });
        let status = status_human(&d, &availability(&d, "1.98.1", false));
        assert!(
            status.contains("replicant check: escalate (model opus-5, judged 2026-09-27T00:00:01Z)"),
            "{status}"
        );
        assert!(status.contains("/guardian approve word_count"), "{status}");
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_fetch_budget_follows_timeout_ms_between_the_default_and_the_ceiling() {
        let default = embra_guardian::EgressPolicy::default().timeout;
        assert_eq!(fetch_budget(&serde_json::json!({"url": "https://a/"})), default, "asks nothing");
        assert_eq!(
            fetch_budget(&serde_json::json!({"timeout_ms": 1000})),
            default,
            "under the default the budget stays; the guard gives the hop the asked second"
        );
        assert_eq!(fetch_budget(&serde_json::json!({"timeout_ms": 45000})), Duration::from_secs(45));
        assert_eq!(
            fetch_budget(&serde_json::json!({"timeout_ms": 600000})),
            embra_guardian::caps::HTTP_TIMEOUT_MAX,
            "the ceiling"
        );
        assert_eq!(fetch_budget(&serde_json::json!({"timeout_ms": "soon"})), default, "nonsense is the default");
        assert_eq!(fetch_budget(&Value::Null), default);
        assert_eq!(
            embra_guardian::host::deadline_for_budget(fetch_budget(&serde_json::json!({"timeout_ms": 45000}))),
            Duration::from_secs(50),
            "the deadline follows the asked budget"
        );
    }
}

#[cfg(test)]
mod replicant_gate_tests {
    //! The replicant gate fails closed on a database error on every path,
    //! and a pending proposal is not replaced under the operator (#11).
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Deserialized, not a struct literal: see `learning::phases` tests.
    fn config() -> SystemConfig {
        serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "api_provider": "anthropic"
        }))
        .expect("minimal config deserializes")
    }

    fn hash_file(tag: &str, contents: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-replicant-gate-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("soul.sha256");
        if let Some(c) = contents {
            std::fs::write(&file, c).unwrap();
        }
        file
    }

    fn envelope(v: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": v, "meta": {}}))
    }

    async fn mount(server: &MockServer, verb: &str, route: &str, response: ResponseTemplate) {
        Mock::given(method(verb)).and(path(route)).respond_with(response).mount(server).await;
    }

    /// Says that it was asked, and then never answers.
    struct AskedAndSilent(Arc<tokio::sync::Notify>);
    impl wiremock::Respond for AskedAndSilent {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            self.0.notify_one();
            ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(86_400))
        }
    }

    /// A charter is judged against a sealed soul, and against nothing
    /// else: where no soul is sealed there is no judgment, and so no
    /// joining; a soul document that is missing beside a stored hash, and
    /// a database that does not answer, are each an error too. A provider
    /// that is not set up to judge says which. None of them asked a model.
    #[tokio::test]
    async fn a_charter_is_not_judged_without_a_sealed_soul() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let anthropic = crate::provider::ProviderKind::from_str("anthropic").unwrap();
        let unsealed = hash_file("charter-unsealed", None);
        assert_eq!(run_charter_check(&db, &config(), anthropic, "Epoch: survey", &unsealed).await.unwrap_err(), NotJudged { why: "no soul is sealed on this instance".into(), asked: None });

        let sealed = hash_file("charter-missing", Some("abc"));
        let missing = run_charter_check(&db, &config(), anthropic, "Epoch: survey", &sealed).await.unwrap_err();
        assert!(missing.why.starts_with("the soul document is missing but a sealed hash is stored at ") && missing.asked.is_none(), "{missing:?}");

        mem.put("soul.invariant", serde_json::json!({"_id": "soul", "soul": {"name": "Embra"}}));
        mem.fail("soul.invariant", true);
        let unread = run_charter_check(&db, &config(), anthropic, "Epoch: survey", &sealed).await.unwrap_err();
        assert!(unread.why.starts_with("soul read failed") && unread.asked.is_none(), "{unread:?}");

        // A sealed soul, and a judge that is not set up: an endpoint is asked of a local server.
        mem.fail("soul.invariant", false);
        let lm_studio = crate::provider::ProviderKind::from_str("lm_studio").unwrap();
        let not_set_up = run_charter_check(&db, &config(), lm_studio, "Epoch: survey", &sealed).await.unwrap_err();
        assert!(not_set_up.why.starts_with("LM Studio is not set up to judge: ") && not_set_up.asked.is_none(), "{not_set_up:?}");
        for file in [unsealed, sealed] {
            let _ = std::fs::remove_dir_all(file.parent().unwrap());
        }
    }

    /// `/guardian rebuild <name>` waits for the replicant check as a paste
    /// and an approval do, and ran it with no way out: the console was held
    /// until the model answered. A stop ends the wait while the gates run:
    /// the tool is not rebuilt, and its record is written by nobody. The
    /// gates are held here at their first read after the stored module
    /// validated, which is the configuration the check needs.
    #[tokio::test]
    async fn a_rebuild_stopped_while_its_gates_run_changes_nothing() {
        let tool = embra_guardian::shipped::WEBSOCKET;
        let mut record = ToolDoc::building(
            tool.name,
            "A WebSocket client.",
            serde_json::json!({"type": "object"}),
            tool.stored_source(),
            vec!["websocket".to_string()],
            "1.94.1",
            "2026-11-19T00:00:00Z",
        );
        record.status = ToolStatus::Failed;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/guardian.tools/docs/{}", tool.name)))
            .respond_with(envelope(record.to_value()))
            .with_priority(1)
            .mount(&server)
            .await;
        let asked = Arc::new(tokio::sync::Notify::new());
        Mock::given(wiremock::matchers::any())
            .respond_with(AskedAndSilent(asked.clone()))
            .with_priority(9)
            .mount(&server)
            .await;
        let db = Arc::new(WardsonDbClient::from_url(&server.uri()));

        // The operator stops once the gates have asked for what they wait on.
        // The deadline is one no loaded machine reaches when the stop works:
        // without it a rebuild that ignores the stop would wait out the day.
        let said = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            rebuild_named(&db, tool.name, async { asked.notified().await }),
        )
        .await
        .expect("the stop ends the wait");

        assert_eq!(
            said,
            "guardian: stopped before the replicant check answered. 'websocket' was not rebuilt, and nothing was changed. Run the command again to have it checked."
        );
        let requests = server.received_requests().await.expect("the server records its requests");
        assert!(
            requests.iter().all(|r| r.method.as_str() == "GET"),
            "nothing was written: {:?}",
            requests.iter().map(|r| format!("{} {}", r.method, r.url.path())).collect::<Vec<_>>()
        );
        assert!(requests.len() >= 2, "the record was read and the gates had begun");
    }

    fn on_record(name: &str, source: &str, status: ToolStatus) -> ToolDoc {
        let mut doc = ToolDoc::building(name, "A tool.", serde_json::json!({"type": "object"}), source, Vec::new(), "1.94.1", "2026-11-19T00:00:00Z");
        doc.status = status;
        doc
    }

    fn stored(doc: &ToolDoc) -> serde_json::Value {
        let mut value = doc.to_value();
        value["_id"] = serde_json::json!(doc.name);
        value
    }

    /// A check can take minutes, and the record it was read for is another by
    /// then, or gone. Written back as it had been read, a tool that was
    /// rejected, deleted or defined anew came back.
    #[tokio::test]
    async fn what_became_of_a_tool_while_it_was_judged_stands() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let judged = on_record("tides", "the source that was judged", ToolStatus::Failed);
        mem.put(COLLECTION, stored(&judged));
        assert_eq!(as_it_was_judged(&db, &judged).await, Ok(()));

        // Defined anew: neither the rebuild nor its refusal is written over it.
        let anew = on_record("tides", "another source", ToolStatus::Building);
        mem.put(COLLECTION, stored(&anew));
        let why = begin_rebuild(&db, &judged, None).await.unwrap_err();
        assert!(why.contains("was changed while the replicant check ran, and stays as it is now"), "{why}");
        record_rebuild_stopped(&db, &judged, "it did not pass").await;
        assert_eq!(mem.docs(COLLECTION), [stored(&anew)]);

        // Removed: it is not made again, by the look or by the write behind it.
        mem.clear(COLLECTION);
        let why = begin_rebuild(&db, &judged, None).await.unwrap_err();
        assert!(why.contains("was removed while the replicant check ran, and stays removed"), "{why}");
        record_rebuild_stopped(&db, &judged, "it did not pass").await;
        assert_eq!(write_over(&db, &judged).await, Err("it was removed in the meantime".to_string()));
        assert!(mem.docs(COLLECTION).is_empty());
        // The approval looks behind its check as well.
        let approve = include_str!("mod.rs").split("async fn approve(").nth(1).unwrap().split("\n}").next().unwrap();
        assert!(approve.find("run_replicant_check(").unwrap() < approve.find("as_it_was_judged(db, &doc)").unwrap() && !approve.contains("upsert("));
        // So does a proposal: a tool of the name that the operator defined meanwhile is not written over.
        let propose = include_str!("mod.rs").split("pub async fn propose(").nth(1).unwrap().split("\n}").next().unwrap();
        let looks: Vec<usize> = propose.match_indices("name_may_be_proposed(db, &module.name).await?").map(|(at, _)| at).collect();
        let checked = propose.find("run_replicant_check(").unwrap();
        assert!(looks.len() == 2 && looks[0] < checked && checked < looks[1] && looks[1] < propose.find("upsert(").unwrap());
        assert!(name_may_be_proposed(&db, "tides").await.is_ok());
        mem.put(COLLECTION, stored(&on_record("tides", "the operator's", ToolStatus::Building)));
        let DispatchError::Handler(why) = name_may_be_proposed(&db, "tides").await.unwrap_err() else { panic!("a sentence") };
        assert!(why.contains("a tool named 'tides' already exists") && why.contains("(status: building)"), "{why}");
    }

    /// A stored module is rebuilt by its record's hash: one that was changed
    /// in the database is not the one that was approved.
    #[tokio::test]
    async fn a_rebuild_is_of_the_module_that_was_recorded() {
        let (_server, _mem, db) = crate::db::mem::MemDb::start().await;
        let mut changed = on_record("tides", "the source that was approved", ToolStatus::Ready);
        changed.source = "another one".to_string();
        let why = rebuild_gates(&db, &changed).await.unwrap_err();
        assert!(why.contains("no longer matches its hash"), "{why}");
    }

    /// The end of a build belongs to the record it was begun for. A tool that
    /// was deleted meanwhile got a new one, without its verdict or its mark,
    /// and was there again.
    #[tokio::test]
    async fn the_end_of_a_build_makes_no_deleted_tool_again() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        mem.make(COLLECTION);
        let module = embra_guardian::validate(embra_guardian::shipped::HTTP_REQUEST.source, &reserved_names()).expect("the shipped source validates");
        let of = Build { begun: on_record("", "", ToolStatus::Building).updated_at, module: module.clone() };
        mark(&db, &of, "1.98.1", ToolStatus::Ready, "", Some("ab".into())).await;
        mark_failed(&db, &of, "1.98.1", "no room").await;
        assert!(mem.docs(COLLECTION).is_empty());

        // Another module of that name has the record by now: its own build says how it ended.
        let anew = on_record(&module.name, "another source", ToolStatus::Building);
        mem.put(COLLECTION, stored(&anew));
        mark(&db, &of, "1.98.1", ToolStatus::Ready, "", Some("ab".into())).await;
        assert_eq!(mem.docs(COLLECTION), [stored(&anew)]);

        // A tool is defined again as it is while its first build still compiles: where that one failed the second's record waits
        // for its own build, and where it came out well it has what it waits for.
        let mut again = on_record(&module.name, &module.source, ToolStatus::Building);
        again.updated_at = "2026-11-19T00:01:00Z".to_string();
        mem.put(COLLECTION, stored(&again));
        mark_failed(&db, &of, "1.98.1", "it ran for too long").await;
        assert_eq!(mem.docs(COLLECTION), [stored(&again)]);
        mark(&db, &of, "1.98.1", ToolStatus::Ready, "", Some("ab".into())).await;
        assert_eq!(mem.docs(COLLECTION)[0]["status"], "ready");
        let second = Build { begun: again.updated_at.clone(), module: module.clone() };
        assert!(record_that_waits(&db, &second, false).await.is_none(), "and is built no second time");

        // Deleted and proposed again with the source it had: it waits for the operator's word, and no build of before gives it.
        for waits in [ToolStatus::Proposed, ToolStatus::Failed, ToolStatus::Ready] {
            let proposed = on_record(&module.name, &module.source, waits);
            mem.put(COLLECTION, stored(&proposed));
            mark(&db, &of, "1.98.1", ToolStatus::Ready, "", Some("ab".into())).await;
            assert_eq!(mem.docs(COLLECTION), [stored(&proposed)]);
        }
        // The module is put in behind that look: what is put in runs.
        let build = include_str!("mod.rs").split("async fn build_and_register(").nth(1).unwrap().split("\n}").next().unwrap();
        let at = |what: &str| build.find(what).unwrap_or_else(|| panic!("{what}"));
        assert!(at("ONE_BUILD.lock().await") < at("record_that_waits(&db, &of, false)") && at("record_that_waits(&db, &of, false)") < at("build::build("));
        assert!(at("build::build(") < at("record_that_waits(&db, &of, true)") && at("record_that_waits(&db, &of, true)") < at("rt.compile_insert("));

        // Its own, which a database that starts again keeps back for a while.
        let its_own = on_record(&module.name, &module.source, ToolStatus::Building);
        mem.put(COLLECTION, stored(&its_own));
        mem.fail_calls(COLLECTION, 0, 20);
        mark(&db, &of, "1.98.1", ToolStatus::Ready, "built", Some("ab".into())).await;
        let held = &mem.docs(COLLECTION)[0];
        assert_eq!((held["status"].as_str(), held["build_log_tail"].as_str()), (Some("ready"), Some("built")), "{held}");
    }

    /// A removal that the database refused was told as done.
    #[tokio::test]
    async fn a_removal_that_failed_is_said() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let db = Arc::new(db);
        mem.put(COLLECTION, stored(&on_record("tides", "s", ToolStatus::Proposed)));
        // The record is read, and then not removed.
        mem.fail_calls(COLLECTION, 1, 1);
        let said = reject(&db, "tides").await;
        assert!(said.starts_with("guardian: proposal 'tides' could not be removed (") && said.ends_with(" and still waits. Run the command again."), "{said}");
        mem.fail_calls(COLLECTION, 0, 1);
        let said = delete(&db, "tides").await;
        assert!(said.starts_with("guardian: 'tides' could not be deleted (") && said.ends_with(", and stands as it was. Run the command again."), "{said}");
        assert_eq!(mem.docs(COLLECTION).len(), 1);

        assert_eq!(reject(&db, "tides").await, "guardian: proposal 'tides' rejected and removed.");
        mem.put(COLLECTION, stored(&on_record("tides", "s", ToolStatus::Failed)));
        assert_eq!(delete(&db, "tides").await, "guardian: 'tides' deleted (manifest, overlay, project, artifact).");
        assert!(mem.docs(COLLECTION).is_empty());
        assert_eq!(delete(&db, "tides").await, "guardian: no such tool 'tides'.");
    }

    #[test]
    fn one_tools_rebuild_waits_for_its_check_and_a_batch_does_not() {
        assert!(rebuild_waits_for_its_check("websocket"));
        assert!(!rebuild_waits_for_its_check("--all"));
        assert!(!rebuild_waits_for_its_check(""));
        assert!(!rebuild_waits_for_its_check("websocket and another"));
    }

    #[tokio::test]
    async fn a_soul_read_error_fails_the_gate_closed() {
        let module = embra_guardian::validate(embra_guardian::shipped::HTTP_REQUEST.source, &reserved_names())
            .expect("the shipped source validates");
        let absent = hash_file("absent", None);
        // The database fails: not "no soul", an error every caller refuses on.
        let server = MockServer::start().await;
        mount(&server, "GET", "/soul.invariant", ResponseTemplate::new(500)).await;
        mount(&server, "GET", "/soul.invariant/docs/soul", ResponseTemplate::new(500)).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let err = run_replicant_check_at(&db, &config(), &module, &absent).await.unwrap_err();
        assert!(err.starts_with("soul read failed"), "{err}");
        // The collection answers and the document read fails (#55 item 3):
        // an error, whether the query fallback fails too or answers empty.
        for query in [ResponseTemplate::new(500), envelope(serde_json::json!([]))] {
            let server = MockServer::start().await;
            mount(&server, "GET", "/soul.invariant", ResponseTemplate::new(200)).await;
            mount(&server, "GET", "/soul.invariant/docs/soul", ResponseTemplate::new(500)).await;
            mount(&server, "POST", "/soul.invariant/query", query).await;
            let db = WardsonDbClient::from_url(&server.uri());
            let err = run_replicant_check_at(&db, &config(), &module, &absent).await.unwrap_err();
            assert!(err.starts_with("soul read failed"), "{err}");
        }
        // No collection at all is "no soul": nothing to check against.
        let server = MockServer::start().await;
        mount(&server, "GET", "/soul.invariant", ResponseTemplate::new(404)).await;
        let db = WardsonDbClient::from_url(&server.uri());
        assert!(matches!(run_replicant_check_at(&db, &config(), &module, &absent).await, Ok(None)));
    }

    /// #11, the verification of 2026-10-24: a soul collection that exists and
    /// holds no document is "no soul" only on a machine that was never
    /// sealed. Beside a stored hash it is the state trustd halts on (tamper
    /// or data loss), and every caller refuses — `define` and `rebuild`
    /// included, which proceed on a true `Ok(None)`.
    #[tokio::test]
    async fn a_missing_soul_beside_a_stored_hash_fails_the_gate_closed() {
        let module = embra_guardian::validate(embra_guardian::shipped::HTTP_REQUEST.source, &reserved_names())
            .expect("the shipped source validates");
        let server = MockServer::start().await;
        mount(&server, "GET", "/soul.invariant", ResponseTemplate::new(200)).await;
        mount(&server, "GET", "/soul.invariant/docs/soul", ResponseTemplate::new(404)).await;
        mount(&server, "POST", "/soul.invariant/query", envelope(serde_json::json!([]))).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let stored = hash_file("stored", Some("abc123\n"));
        let err = run_replicant_check_at(&db, &config(), &module, &stored).await.unwrap_err();
        assert!(err.contains("sealed hash is stored"), "{err}");
        let empty = hash_file("empty", Some("  \n"));
        let err = run_replicant_check_at(&db, &config(), &module, &empty).await.unwrap_err();
        assert!(err.contains("sealed hash is stored"), "an empty file is still a stored hash: {err}");
        let absent = hash_file("absent2", None);
        assert!(matches!(run_replicant_check_at(&db, &config(), &module, &absent).await, Ok(None)));
    }

    /// The check is the stored provider's model's, a native one's as any
    /// other's. A model that is not loaded, and one whose server refuses,
    /// decide nothing, and every caller fails closed: a paste is not
    /// compiled and a rebuild is not made. Before the seal there is nothing
    /// to judge against.
    #[tokio::test]
    async fn a_native_model_is_asked_for_the_verdict_and_without_one_every_caller_fails_closed() {
        let module = embra_guardian::validate(embra_guardian::shipped::HTTP_REQUEST.source, &reserved_names())
            .expect("the shipped source validates");
        // No native model is chosen, so none is asked: this machine's own port is not called.
        let native: SystemConfig = serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "api_provider": "native"
        }))
        .expect("a configuration on a native model");
        let absent = hash_file("native-absent", None);

        // A sealed soul, and the stored configuration the callers load.
        let server = MockServer::start().await;
        mount(&server, "GET", "/soul.invariant", ResponseTemplate::new(200)).await;
        mount(&server, "GET", "/soul.invariant/docs/soul", envelope(serde_json::json!({"_id": "soul", "soul": {"name": "Embra", "purpose": "to help"}}))).await;
        mount(&server, "GET", "/config.system/docs/config", envelope(serde_json::to_value(&native).unwrap())).await;
        let db = Arc::new(WardsonDbClient::from_url(&server.uri()));

        let err = run_replicant_check_at(&db, &native, &module, &absent).await.unwrap_err();
        assert!(err.starts_with("replicant check could not run — ") && err.contains("No native model is chosen."), "{err}");

        // The operator's paste: said in one sentence, and nothing compiled or written.
        let said = define(&db, embra_guardian::shipped::HTTP_REQUEST.source, std::future::pending()).await;
        assert_eq!(said, format!("guardian: {err}. 'http_request' not compiled — try again."));
        // A stored tool's rebuild meets the same gate.
        let stored = ToolDoc::building(
            module.name.as_str(),
            "x",
            serde_json::json!({"type": "object"}),
            embra_guardian::shipped::HTTP_REQUEST.source,
            Vec::new(),
            "1.94.1",
            "2026-11-22T00:00:00Z",
        );
        assert_eq!(rebuild_gates(&db, &stored).await.err(), Some(err));
        let requests = server.received_requests().await.expect("the server records its requests");
        assert!(
            requests.iter().all(|r| r.method.as_str() == "GET"),
            "nothing was written: {:?}",
            requests.iter().map(|r| format!("{} {}", r.method, r.url.path())).collect::<Vec<_>>()
        );

        // A model whose server refuses: it was asked, and that is what fails.
        let model_server = MockServer::start().await;
        mount(&model_server, "POST", "/v1/chat/completions", ResponseTemplate::new(400).set_body_string("no such model")).await;
        let mut other = native.clone();
        other.api_provider = "lm_studio".to_string();
        other.openai_compat.lm_studio_endpoint = model_server.uri();
        other.openai_compat.lm_studio_model = "m".to_string();
        let err = run_replicant_check_at(&db, &other, &module, &absent).await.unwrap_err();
        assert!(err.starts_with("replicant check could not complete") && err.contains("no such model"), "{err}");
        assert_eq!(model_server.received_requests().await.expect("its requests").len(), 1, "the model was asked");

        // A charter's judge says as much, and whether it was asked.
        use crate::provider::ProviderKind;
        let asked = run_charter_check(&db, &other, ProviderKind::LmStudio, "Epoch: survey", &absent).await.unwrap_err();
        assert_eq!(asked.asked.as_deref(), Some("LM Studio · m"));
        assert!(asked.why.starts_with("the judgment could not be completed (provider error: ") && asked.why.contains("no such model"), "{}", asked.why);
        let not_asked = run_charter_check(&db, &other, ProviderKind::Native, "Epoch: survey", &absent).await.unwrap_err();
        assert_eq!(not_asked.asked, None);
        assert!(not_asked.why.starts_with("Native (experimental) is not set up to judge: "), "{}", not_asked.why);

        // Before the seal: nothing to judge against, on a native model as on any.
        let unsealed = MockServer::start().await;
        mount(&unsealed, "GET", "/soul.invariant", ResponseTemplate::new(404)).await;
        let db = WardsonDbClient::from_url(&unsealed.uri());
        assert!(matches!(run_replicant_check_at(&db, &native, &module, &absent).await, Ok(None)));
    }

    #[test]
    fn a_proposal_takes_no_name_but_that_of_its_own_failed_build() {
        let blocked = |status, proposed| {
            let mut doc = ToolDoc::building("t", "d", serde_json::json!({}), "src", vec![], "1.98.1", "2026-10-08T12:00:00Z");
            (doc.status, doc.proposed) = (status, proposed);
            proposal_is_blocked_by(&doc)
        };
        assert!(blocked(ToolStatus::Proposed, true).is_some_and(|w| w.contains("pending proposal")));
        assert!(blocked(ToolStatus::Ready, true).is_some_and(|w| w.contains("already exists")));
        assert!(blocked(ToolStatus::Building, true).is_some());
        assert!(blocked(ToolStatus::Failed, true).is_none(), "a failed build may be proposed again");
        // The operator's own module, a shipped one, and a record from before
        // it was kept whose the module is.
        assert!(blocked(ToolStatus::Failed, false).is_some_and(|w| w.contains("not as a proposal of yours")));

        // A proposal is on record as the intelligence's own.
        let module = ValidatedModule { name: "t".into(), description: "d".into(), input_schema: serde_json::json!({}), caps: vec![], source: "src".into() };
        let judged = ReplicantRecord { verdict: "allow".into(), touched_lines: vec![], rationale: "none".into(), model: "m".into(), judged_at: "2026-10-08T12:00:00Z".into() };
        let mut made = proposal(&module, "1.98.1", "2026-10-08T12:00:00Z", judged);
        assert_eq!(made.status, ToolStatus::Proposed);
        made.status = ToolStatus::Failed;
        assert!(proposal_is_blocked_by(&made).is_none());
    }

    /// A call has the time of everything it may wait for: a search kept none
    /// for its pages.
    #[test]
    fn a_calls_deadline_covers_whatever_the_tool_declares() {
        use embra_guardian::abi::{CAP_HTTP_GET, CAP_HTTP_REQUEST, CAP_WEB_SEARCH, CAP_WEBSOCKET, KNOWN_CAPS};
        let secs = std::time::Duration::from_secs;
        let own = embra_guardian::host::DEFAULT_DEADLINE;
        let of = |caps: &[&str]| call_deadline(&caps.iter().map(|cap| cap.to_string()).collect::<Vec<_>>(), secs(10), secs(30)) - own;
        assert_eq!(of(&[]), secs(0));
        for fetches in [CAP_HTTP_GET, CAP_HTTP_REQUEST, CAP_WEB_SEARCH] {
            assert_eq!((of(&[fetches]), of(&[fetches, CAP_WEBSOCKET])), (secs(10), secs(40)), "{fetches}");
        }
        assert_eq!((of(&[CAP_WEBSOCKET]), of(KNOWN_CAPS)), (secs(30), secs(40)));
    }

    /// `remove` takes the search key away, as it does a host's secret and a
    /// git token: it was stored as the key.
    #[test]
    fn the_search_key_can_be_removed() {
        let dir = std::env::temp_dir().join(format!("embra-brave-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let stored = dir.join("api_key_brave");
        let calls = Arc::new(ws::Registry::new(ws::Limits::default()));
        let run = |rest: &str| super::key_cmd_at(rest, &stored, &calls);
        assert!(run("brave remove").contains("there is none to remove"));
        assert!(run("brave made-up-key").contains("saved") && run("brave").contains("is SET"));
        assert_eq!(super::read_key_at(&stored).as_deref(), Some("made-up-key"));
        // In any case, as a host's secret is: the word was stored as the key.
        assert!(run("brave REMOVE").contains("removed from STATE") && run("brave").contains("NOT set"));
        assert!(!stored.exists());

        // A call that runs searches no more with a key that went, or that
        // another took the place of. It has the one that was read for it.
        for typed in ["brave another-made-up-key", "brave a-third-made-up-key", "brave remove"] {
            let running = super::search_for(ws::Standing::of(calls.clone(), "web_search"), "made-up-key").unwrap();
            run("brave");
            run(typed);
            let request = embra_guardian::caps::SearchRequest { q: "x".into(), freshness: None, offset: 0, count: 1, exclude: Vec::new(), extra_snippets: false };
            let refused = running.search(&request, std::time::Duration::from_secs(1)).err().unwrap();
            assert_eq!(refused, "the Brave Search key was removed or replaced while this call ran, so it searches no more: call the tool again", "{typed}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The search key is one word, as every token is.
    #[test]
    fn a_search_key_with_something_behind_it_is_not_stored() {
        for sent in ["brave made-up-key\nand a request", "brave made-up-key and-more"] {
            let said = super::key_cmd(sent);
            assert!(said.starts_with("guardian: not stored: ") && !said.contains("made-up-key"), "{said}");
        }
    }
}
