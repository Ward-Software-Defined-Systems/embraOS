//! This start's certificate, from the trust service.
//!
//! The swarm service asks trustd for a certificate under its own name and
//! for a peer's role (good for both ends of a link), and for the CA's
//! certificate, which is what the charter of an epoch names this machine
//! by. It holds no key at rest: every start asks anew, and a new
//! certificate is a new start.

use std::time::Duration;

use anyhow::Context as _;
use embra_boot::swarm::SERVICE_NAME;
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
use embra_common::proto::trust::{CertRole, GenerateCertRequest, GetCaRequest};
use tonic::transport::Channel;

use crate::tls::Leaf;

/// How long before a certificate's end the service asks to be started
/// again with a new one.
pub const RENEW_BEFORE_SECS: i64 = 30 * 86_400;
const ASK_AGAIN: Duration = Duration::from_secs(2);

/// One request: the certificate with its key, the CA's certificate, and
/// when the certificate ends (seconds after the epoch).
pub async fn ask(trustd_url: &str) -> anyhow::Result<(Leaf, Option<i64>)> {
    let channel = Channel::from_shared(trustd_url.to_string())?
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .connect()
        .await
        .with_context(|| format!("embra-trustd at {trustd_url} did not answer"))?;
    let mut client = TrustServiceClient::new(channel);
    // No name is listed: trustd fills in the machine's own. A link looks at none of them.
    let request = GenerateCertRequest { common_name: SERVICE_NAME.to_string(), san_dns: Vec::new(), san_ip: Vec::new(), role: CertRole::Peer as i32 };
    let minted = client.generate_certificate(request).await.context("trustd minted no certificate")?.into_inner();
    let ca = client.get_ca_certificate(GetCaRequest {}).await.context("trustd gave no CA certificate")?.into_inner();
    let leaf = Leaf::new(&minted.cert_pem, &minted.key_pem, &ca.ca_cert_pem)?;
    Ok((leaf, minted.expires_at.parse().ok()))
}

/// Asks until trustd answers: the service starts beside it and does not
/// wait for it anywhere else.
pub async fn ask_until_answered(trustd_url: &str) -> (Leaf, Option<i64>) {
    let mut said = false;
    loop {
        match ask(trustd_url).await {
            Ok(answer) => return answer,
            Err(e) => {
                if !said {
                    tracing::warn!(error = %format!("{e:#}"), "no certificate from embra-trustd yet; asking again");
                    said = true;
                }
                tokio::time::sleep(ASK_AGAIN).await;
            }
        }
    }
}
