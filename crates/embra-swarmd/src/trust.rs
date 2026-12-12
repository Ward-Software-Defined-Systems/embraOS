//! This start's certificate, from the trust service.
//!
//! The swarm service asks trustd for a certificate under its own name and
//! for a peer's role (good for both ends of a link), and for the CA's
//! certificate, which is what the charter of an epoch names this machine
//! by. It holds no key at rest: every start asks anew, and a new
//! certificate is a new start. trustd is reached over TLS under its own
//! name, and the certificate is asked for with this service's token
//! (`embra_common::tls`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use embra_boot::swarm::SERVICE_NAME;
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
use embra_common::proto::trust::{CertRole, GenerateCertRequest, GetCaRequest};
use embra_common::tls;

use crate::tls::Leaf;

/// How long before a certificate's end the service asks to be started
/// again with a new one.
pub const RENEW_BEFORE_SECS: i64 = 30 * 86_400;
const ASK_AGAIN: Duration = Duration::from_secs(2);

/// Where trustd answers and what this service shows it: the copy of the
/// machine's CA certificate trustd's name is verified under, and this
/// service's token, both where embrad writes them.
#[derive(Clone, Debug)]
pub struct Link {
    pub address: SocketAddr,
    pub ca: PathBuf,
    pub token: PathBuf,
}

impl Link {
    pub fn at(address: SocketAddr) -> Link {
        Link { address, ca: PathBuf::from(tls::CA_PATH), token: tls::token_path(Path::new(tls::TOKENS_DIR), SERVICE_NAME) }
    }
}

/// One request: the certificate with its key, the CA's certificate, and
/// when the certificate ends (seconds after the epoch).
pub async fn ask(trust: &Link) -> anyhow::Result<(Leaf, Option<i64>)> {
    let channel = tls::trust_channel(&trust.ca, trust.address, Some(Duration::from_secs(15)))?;
    let mut client = TrustServiceClient::new(channel);
    let token = tls::read_token(&trust.token).with_context(|| format!("this service's token for embra-trustd could not be read at {}", trust.token.display()))?;
    // No name is listed: trustd fills in the machine's own. A link looks at none of them.
    let request = GenerateCertRequest { common_name: SERVICE_NAME.to_string(), san_dns: Vec::new(), san_ip: Vec::new(), role: CertRole::Peer as i32 };
    let minted = client.generate_certificate(tls::with_token(request, &token)).await.with_context(|| format!("embra-trustd at {} minted no certificate", trust.address))?.into_inner();
    let ca = client.get_ca_certificate(GetCaRequest {}).await.context("trustd gave no CA certificate")?.into_inner();
    let leaf = Leaf::new(&minted.cert_pem, &minted.key_pem, &ca.ca_cert_pem)?;
    Ok((leaf, minted.expires_at.parse().ok()))
}

/// Asks until trustd answers: the service starts beside it and does not
/// wait for it anywhere else.
pub async fn ask_until_answered(trust: &Link) -> (Leaf, Option<i64>) {
    let mut said = false;
    loop {
        match ask(trust).await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use embra_common::tls::test_support::{StandInTrust, TestCa, TrustAsked};

    /// The swarm service asks trustd over TLS, under trustd's own name, for
    /// its links' certificate: a peer's, naming nothing (trustd fills in the
    /// machine's names), with this service's token; and for the CA's
    /// certificate, which the charter names the machine by. Without its
    /// token it asks nothing, and by default it reads the token and the
    /// CA's copy where embrad writes them.
    #[tokio::test]
    async fn the_swarm_service_asks_trustd_over_tls_with_its_token_for_its_links_certificate() {
        let dir = std::env::temp_dir().join(format!("embra-swarmd-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        let trust = StandInTrust::start(TestCa::new(), &dir, &[(SERVICE_NAME, token)]).await;
        std::fs::write(dir.join("embra-swarmd.token"), format!("{token}\n")).unwrap();
        let link = Link { address: trust.address, ca: trust.ca_file.clone(), token: dir.join("embra-swarmd.token") };
        let (leaf, ends) = ask(&link).await.expect("minted");
        assert_eq!(ends, Some(253_402_300_799));
        assert_eq!(trust.asked(), [TrustAsked { service: "embra-swarmd".into(), role: CertRole::Peer, dns: vec![], ips: vec![], token: Some(token.into()) }]);
        let ca_der = <rustls::pki_types::CertificateDer as rustls::pki_types::pem::PemObject>::from_pem_slice(trust.ca_pem.as_bytes()).unwrap();
        assert_eq!(leaf.ca_certificate(), ca_der.as_ref(), "the CA's certificate, from trustd");
        std::fs::remove_file(dir.join("embra-swarmd.token")).unwrap();
        let Err(err) = ask(&link).await else { panic!("asked without a token") };
        assert!(format!("{err:#}").contains("this service's token for embra-trustd could not be read"), "{err:#}");
        assert_eq!(trust.asked().len(), 1, "nothing asked without the token");
        let at = Link::at(tls::TRUST_ADDRESS);
        assert_eq!((at.ca, at.token), (PathBuf::from("/run/embra/trust/ca.crt"), PathBuf::from("/run/embra/trust/embra-swarmd.token")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
