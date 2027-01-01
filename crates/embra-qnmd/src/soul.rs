//! Startup soul verification & Dani–Mainkar coalgebra sealing (`QNM-BRIDGE-SPEC.md` §3.1).
//!
//! Queries `embra-trustd` (`GetSoulStatus` + `VerifySoul`), fetches `/soul.invariant/docs/soul`
//! from `wardsondb` over verified loopback TLS (or `--soul-file` in standalone mode), recomputes
//! the canonical `serde_json::to_string_pretty(&doc["soul"])` SHA-256 digest in-memory to prevent
//! TOCTOU drift, and constructs [`GraphPoissonAlgebra`]. Never writes or mutates `soul.sha256`
//! or `soul.invariant` (Hard Engineering Rule #3).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
use embra_common::proto::trust::{GetSoulStatusRequest, VerifySoulRequest};
use embra_common::tls;
use embra_qnm::{GraphPoissonAlgebra, RawIdentityGraph, WeightTable};
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};

use crate::config::Config;

const DB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DB_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Boot soul verification state determining whether `embra-qnmd` enters active symplectic
/// inference or safe standby.
pub enum VerifiedSoul {
    Sealed {
        algebra: Arc<GraphPoissonAlgebra>,
        soul_sha256: String,
    },
    UnsealedFirstBoot,
    Tampered {
        reason: String,
    },
}

/// Verifies soul integrity via `embra-trustd` and loads the sealed [`GraphPoissonAlgebra`].
pub async fn verify_and_load_soul(config: &Config, trust: &tls::Trust) -> Result<VerifiedSoul> {
    let channel = tls::trust_channel(&trust.ca, trust.address, Some(Duration::from_secs(15)))
        .map_err(|e| anyhow::anyhow!("failed to build trustd TLS channel: {e}"))?;
    let mut trust_client = TrustServiceClient::new(channel);

    let status_resp = trust_client
        .get_soul_status(GetSoulStatusRequest {})
        .await
        .context("GetSoulStatus RPC to embra-trustd failed")?
        .into_inner();
    let sealed_flag = status_resp.status.as_ref().is_some_and(|s| s.sealed);

    let verify_resp = trust_client
        .verify_soul(VerifySoulRequest {
            expected_hash: String::new(),
        })
        .await
        .context("VerifySoul RPC to embra-trustd failed")?
        .into_inner();

    if !verify_resp.valid {
        if !sealed_flag && verify_resp.stored_hash.is_empty() {
            info!(
                report = %verify_resp.error,
                "instance is unsealed (first boot / Learning Mode); embra-qnmd entering standby"
            );
            return Ok(VerifiedSoul::UnsealedFirstBoot);
        }
        error!(
            error = %verify_resp.error,
            computed = %verify_resp.computed_hash,
            stored = %verify_resp.stored_hash,
            "embra-trustd reported failed soul verification; refusing active QNM inference"
        );
        return Ok(VerifiedSoul::Tampered {
            reason: if verify_resp.error.is_empty() {
                "soul hash verification failed".to_string()
            } else {
                verify_resp.error
            },
        });
    }

    // Load soul JSON from `--soul-file` (if explicitly configured for offline tests) or `wardsondb`
    let raw_graph = match &config.soul_file {
        Some(path) => load_graph_from_local_file(path)?,
        None => {
            let doc = fetch_soul_doc_from_wardsondb(config, trust).await?;
            let Some(soul_inner) = doc.get("soul") else {
                return Ok(VerifiedSoul::Tampered {
                    reason: "wardsondb soul document lacks inner 'soul' field".to_string(),
                });
            };
            let canonical = serde_json::to_string_pretty(soul_inner)
                .context("failed to canonicalize soul document for TOCTOU check")?;
            let local_hash = hex::encode(Sha256::digest(canonical.as_bytes()));
            if !verify_resp.computed_hash.is_empty() && local_hash != verify_resp.computed_hash {
                error!(
                    trustd_hash = %verify_resp.computed_hash,
                    fetched_hash = %local_hash,
                    "TOCTOU soul hash mismatch between embra-trustd and wardsondb fetch"
                );
                return Ok(VerifiedSoul::Tampered {
                    reason: format!(
                        "TOCTOU soul hash mismatch (trustd={}, fetched={})",
                        verify_resp.computed_hash, local_hash
                    ),
                });
            }
            RawIdentityGraph::from_json_value(&doc)
                .map_err(|e| anyhow::anyhow!("failed to parse sealed soul graph.v1: {e}"))?
        }
    };

    let staged_weights = config.state_dir.join("weights.table.json");
    let effective_weights = config.weights_file.as_deref().or_else(|| {
        std::fs::symlink_metadata(&staged_weights)
            .ok()
            .filter(|m| m.is_file())
            .map(|_| staged_weights.as_path())
    });
    let algebra = build_algebra_with_optional_weights(&raw_graph, effective_weights)?;
    info!(
        n_generators = algebra.vertex_dim(),
        m_edges = algebra.edge_dim(),
        rank_j0 = algebra.rank_j0(),
        authored_inertia = algebra.has_authored_inertia(),
        "sealed Dani-Mainkar identity coalgebra loaded"
    );

    Ok(VerifiedSoul::Sealed {
        algebra: Arc::new(algebra),
        soul_sha256: verify_resp.computed_hash,
    })
}

fn load_graph_from_local_file(path: &Path) -> Result<RawIdentityGraph> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read --soul-file {}", path.display()))?;
    RawIdentityGraph::from_json_str(&text)
        .map_err(|e| anyhow::anyhow!("failed to parse --soul-file {}: {e}", path.display()))
}

fn build_algebra_with_optional_weights(
    graph: &RawIdentityGraph,
    weights_path: Option<&Path>,
) -> Result<GraphPoissonAlgebra> {
    if let Some(path) = weights_path {
        match std::fs::read_to_string(path) {
            Ok(raw_table) => {
                let table = WeightTable::from_json_str(&raw_table).map_err(|e| {
                    anyhow::anyhow!("invalid weight table {}: {e}", path.display())
                })?;
                return GraphPoissonAlgebra::from_sealed_soul(graph, &table).map_err(|e| {
                    anyhow::anyhow!("failed to seal soul with weight table {}: {e}", path.display())
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                warn!(
                    path = %path.display(),
                    "weights table file not found; falling back to unweighted triple-count soul"
                );
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("failed to read weights file {}", path.display()));
            }
        }
    }
    GraphPoissonAlgebra::from_graph_unweighted(graph)
        .map_err(|e| anyhow::anyhow!("failed to construct unweighted sealed coalgebra: {e}"))
}

async fn fetch_soul_doc_from_wardsondb(
    config: &Config,
    trust: &tls::Trust,
) -> Result<serde_json::Value> {
    let client = if config.wardsondb_url.starts_with("https://") {
        let authority = trust
            .authority()
            .map_err(|e| anyhow::anyhow!("failed to read CA authority for wardsondb: {e}"))?;
        let api_key = tls::read_token(&config.wardsondb_key_file).ok_or_else(|| {
            anyhow::anyhow!(
                "wardsondb API key could not be read at {}",
                config.wardsondb_key_file.display()
            )
        })?;
        tls::database_client(&authority, config.wardsondb_addr, Some(&api_key))
            .map_err(|e| anyhow::anyhow!("failed to configure wardsondb TLS client: {e}"))?
            .connect_timeout(DB_CONNECT_TIMEOUT)
            .timeout(DB_REQUEST_TIMEOUT)
            .build()
            .context("failed to build wardsondb reqwest client")?
    } else {
        reqwest::Client::builder()
            .connect_timeout(DB_CONNECT_TIMEOUT)
            .timeout(DB_REQUEST_TIMEOUT)
            .build()
            .context("failed to build development HTTP wardsondb client")?
    };

    let url = format!(
        "{}/soul.invariant/docs/soul",
        config.wardsondb_url.trim_end_matches('/')
    );
    let resp = client
        .get(&url)
        .send()
        .await
        .context("failed to fetch /soul.invariant/docs/soul from wardsondb")?;
    if !resp.status().is_success() {
        anyhow::bail!("wardsondb returned HTTP {} for soul.invariant", resp.status());
    }
    let envelope: serde_json::Value = resp
        .json()
        .await
        .context("failed to decode wardsondb JSON envelope")?;
    if !envelope["ok"].as_bool().unwrap_or(false) {
        let msg = envelope["error"]["message"]
            .as_str()
            .unwrap_or("unknown wardsondb error");
        anyhow::bail!("wardsondb error reading soul.invariant: {msg}");
    }
    let doc = envelope["data"].clone();
    if doc.is_null() {
        anyhow::bail!("wardsondb soul.invariant data is null");
    }
    Ok(doc)
}
