//! The soul the service works from.
//!
//! The trust service hands it over (`GetSealedSoul`): verified there
//! against the seal's hash, and sent as the bytes that hash is of, which
//! are hashed here once more. The service holds no key of the database's
//! and reads no file of the soul's: it runs as a user of its own.
//!
//! What comes of it is an algebra, or a reason to stand by. A soul that is
//! not sealed yet, one the trust service refuses, a flat soul and a graph
//! no algebra is built from are each a state the service says, never an
//! exit: embrad would start the program again for nothing. Only a soul
//! that could not be read at all ends the start, after it was asked for
//! several times.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
use embra_common::proto::trust::{GetSealedSoulRequest, GetSealedSoulResponse, SoulStanding};
use embra_common::tls;
use embra_qnm::{GraphPoissonAlgebra, RawIdentityGraph, WeightTable};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::config::Config;

/// How long the service waits between two asks while the trust service
/// says that it could not read the soul.
pub const ASKED_EVERY: Duration = Duration::from_secs(5);

/// How often the soul is asked for before the start gives up.
pub const ASKED_AT_MOST: u32 = 12;

/// How long one answer may take: the trust service bounds its own read of
/// the database below this.
const ANSWER_WITHIN: Duration = Duration::from_secs(45);

/// The largest answer that is taken. A graph of several hundred nodes is a
/// few hundred kilobytes of JSON.
const ANSWER_BYTES_MAX: usize = 16 * 1024 * 1024;

/// The reasons to stand by, as an operator reads them (`/qnm`, the pill).
pub const NO_SOUL: &str = "no soul is sealed on this machine yet";
pub const FLAT_SOUL: &str = "the sealed soul is a flat document, and embraOS-QNM works from a graph soul";
pub const REFUSED: &str = "the trust service does not hand the soul over";
pub const NOT_THE_HASHED: &str = "the soul that was handed over is not the one its hash names";
pub const NO_ALGEBRA: &str = "the sealed graph is one no algebra is built from";
pub const OTHER_FORM: &str = "what is kept under this soul was written by another release in a form this one does not read, and is left as it is";

/// What the service starts with.
pub enum VerifiedSoul {
    /// The algebra of the sealed graph, and the soul's hash.
    Sealed { algebra: Arc<GraphPoissonAlgebra>, soul_sha256: String },
    /// Nothing to work from, and why.
    Standby { reason: String },
}

/// The sealed soul, asked of the trust service with the service's own
/// token. While the answer is that the soul could not be read, or the
/// trust service does not answer, it is asked again every `pause`, up to
/// [`ASKED_AT_MOST`] times; a refusal of the caller ends the start at once.
pub async fn sealed_soul(config: &Config, trust: &tls::Trust, pause: Duration) -> Result<VerifiedSoul> {
    let token_path = tls::token_path(&config.tokens_dir, tls::QNM_SERVICE);
    let Some(token) = tls::read_token(&token_path) else {
        bail!("the service's token could not be read at {}", token_path.display());
    };
    let mut last = String::new();
    for attempt in 1..=ASKED_AT_MOST {
        match ask(trust, &token).await {
            Ok(answer) => match answer.standing() {
                SoulStanding::Sealed => return from_sealed(config, &answer),
                SoulStanding::None => return Ok(VerifiedSoul::Standby { reason: NO_SOUL.to_string() }),
                SoulStanding::Refused => return Ok(VerifiedSoul::Standby { reason: format!("{REFUSED}: {}", answer.reason) }),
                SoulStanding::Unread | SoulStanding::Unspecified => last = answer.reason,
            },
            Err(status) if matches!(status.code(), tonic::Code::Unauthenticated | tonic::Code::PermissionDenied) => {
                bail!("the trust service refuses this service: {}", status.message());
            }
            Err(status) => last = format!("the trust service did not answer: {}", status.message()),
        }
        if attempt < ASKED_AT_MOST {
            warn!(attempt, reason = %last, "the sealed soul could not be read; asking again");
            tokio::time::sleep(pause).await;
        }
    }
    bail!("the sealed soul could not be read in {ASKED_AT_MOST} tries: {last}")
}

async fn ask(trust: &tls::Trust, token: &str) -> Result<GetSealedSoulResponse, tonic::Status> {
    let channel = tls::trust_channel(&trust.ca, trust.address, Some(ANSWER_WITHIN)).map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let mut client = TrustServiceClient::new(channel).max_decoding_message_size(ANSWER_BYTES_MAX);
    let request = tls::with_token(GetSealedSoulRequest { service: tls::QNM_SERVICE.to_string() }, token);
    Ok(client.get_sealed_soul(request).await?.into_inner())
}

/// Whether a soul is a graph, by the rule the brain tells the two kinds
/// apart with (`identity_graph::is_graph_soul`).
fn is_graph(soul: &serde_json::Value) -> bool {
    soul.get("format").and_then(|f| f.as_str()) == Some("graph.v1") && soul.get("nodes").is_some_and(|nodes| nodes.is_array())
}

/// The algebra of a soul that was handed over, or the reason there is none.
fn from_sealed(config: &Config, answer: &GetSealedSoulResponse) -> Result<VerifiedSoul> {
    let standby = |reason: String| Ok(VerifiedSoul::Standby { reason });
    let soul_sha256 = hex::encode(Sha256::digest(answer.soul_json.as_bytes()));
    if soul_sha256 != answer.hash {
        return standby(NOT_THE_HASHED.to_string());
    }
    let soul: serde_json::Value = match serde_json::from_str(&answer.soul_json) {
        Ok(soul) => soul,
        Err(e) => return standby(format!("{NO_ALGEBRA}: it does not parse ({e})")),
    };
    if !is_graph(&soul) {
        return standby(FLAT_SOUL.to_string());
    }
    let graph = match RawIdentityGraph::from_json_value(&soul) {
        Ok(graph) => graph,
        Err(e) => return standby(format!("{NO_ALGEBRA}: {e}")),
    };
    let built = match &config.weights {
        // A test's table: one that does not fit its graph is the test's fault.
        Some(table) => {
            let table = WeightTable::from_json_str(table).map_err(|e| anyhow::anyhow!("the table of weights does not parse: {e}"))?;
            GraphPoissonAlgebra::from_sealed_soul(&graph, &table)
        }
        None => GraphPoissonAlgebra::from_graph_unweighted(&graph),
    };
    let algebra = match built {
        Ok(algebra) => algebra,
        Err(e) => return standby(format!("{NO_ALGEBRA}: {e}")),
    };
    info!(
        nodes = algebra.vertex_dim(),
        pairs = algebra.edge_dim(),
        rank = algebra.rank_j0(),
        authored_weights = algebra.has_authored_inertia(),
        soul_sha256 = %soul_sha256,
        "the algebra of the sealed graph is built"
    );
    Ok(VerifiedSoul::Sealed { algebra: Arc::new(algebra), soul_sha256 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(soul: &serde_json::Value) -> GetSealedSoulResponse {
        let text = serde_json::to_string_pretty(soul).unwrap();
        GetSealedSoulResponse { standing: SoulStanding::Sealed as i32, hash: hex::encode(Sha256::digest(text.as_bytes())), soul_json: text, reason: String::new() }
    }

    fn graph(nodes: &[&str], edges: &[(&str, &str)]) -> serde_json::Value {
        serde_json::json!({
            "format": "graph.v1",
            "name": "Aster",
            "nodes": nodes.iter().map(|id| serde_json::json!({"id": id, "type": "trait", "text": format!("the node {id}")})).collect::<Vec<_>>(),
            "edges": edges.iter().map(|(src, dst)| serde_json::json!({"src": src, "dst": dst, "relation": "related_to"})).collect::<Vec<_>>(),
        })
    }

    fn reason_of(soul: VerifiedSoul) -> String {
        match soul {
            VerifiedSoul::Standby { reason } => reason,
            VerifiedSoul::Sealed { .. } => panic!("an algebra was built"),
        }
    }

    /// A graph soul gives an algebra with one coordinate for each node and
    /// one charge for each pair of linked nodes, under the hash of the
    /// bytes that were handed over.
    #[test]
    fn a_graph_soul_gives_its_algebra_under_the_hash_of_what_was_handed_over() {
        let soul = graph(&["aster", "candor", "light", "patience"], &[("aster", "candor"), ("aster", "light"), ("candor", "light"), ("light", "patience")]);
        let handed = answer(&soul);
        let VerifiedSoul::Sealed { algebra, soul_sha256 } = from_sealed(&Config::default(), &handed).unwrap() else { panic!("a graph of four linked nodes") };
        assert_eq!((algebra.vertex_dim(), algebra.edge_dim()), (4, 4));
        assert_eq!(soul_sha256, handed.hash);
        assert!(!algebra.has_authored_inertia(), "the program is handed no table of weights");
    }

    /// What no algebra comes of is a reason to stand by, in a sentence, and
    /// never an error that ends the program: a flat soul, a graph with a
    /// node no link reaches, a link from a node to itself, bytes that are
    /// not the hashed ones.
    #[test]
    fn a_soul_no_algebra_comes_of_is_a_reason_to_stand_by_and_no_exit() {
        let flat = serde_json::json!({"name": "Aster", "traits": ["candid"], "values": ["truth"], "soul_lines": ["never deceive"]});
        assert_eq!(reason_of(from_sealed(&Config::default(), &answer(&flat)).unwrap()), FLAT_SOUL);

        let alone = graph(&["aster", "candor", "adrift"], &[("aster", "candor")]);
        let said = reason_of(from_sealed(&Config::default(), &answer(&alone)).unwrap());
        assert!(said.starts_with(NO_ALGEBRA) && said.contains("isolated"), "{said}");

        let looped = graph(&["aster", "candor"], &[("aster", "candor"), ("candor", "candor")]);
        let said = reason_of(from_sealed(&Config::default(), &answer(&looped)).unwrap());
        assert!(said.starts_with(NO_ALGEBRA) && said.contains("self-loop"), "{said}");

        let mut other = answer(&graph(&["aster", "candor"], &[("aster", "candor")]));
        other.soul_json.push(' ');
        assert_eq!(reason_of(from_sealed(&Config::default(), &other).unwrap()), NOT_THE_HASHED);
    }
}
