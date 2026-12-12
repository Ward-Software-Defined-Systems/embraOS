//! The gateway (embra-apid) as the web console reaches it: over TLS under
//! the gateway's own name, with the web console's own client certificate,
//! which the trust service mints for its token at the web console's start.
//! The gateway takes the web console and the console alone, by their
//! certificates. Every channel to the gateway is made here.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use embra_common::proto::trust::CertRole;
use embra_common::tls;
use tonic::transport::Channel;

#[derive(Clone)]
pub struct Gateway {
    address: SocketAddr,
    config: Option<Arc<tls::ClientTls>>,
}

/// The web console's own client configuration: the certificate the trust
/// service mints for its token, which the gateway and the swarm service's
/// loopback ask of it.
pub async fn web_tls(trust: &tls::Trust) -> Result<Arc<tls::ClientTls>, tls::TlsError> {
    let identity = tls::own_identity(trust, "embra-web", CertRole::Client).await?;
    tls::client_config(&trust.authority()?, Some(&identity), tls::ALPN_H2)
}

impl Gateway {
    /// The gateway at `address`, reached with `config`: the web console's
    /// own ([`web_tls`]).
    pub fn with(address: SocketAddr, config: Arc<tls::ClientTls>) -> Gateway {
        Gateway { address, config: Some(config) }
    }

    /// A gateway that nothing reaches: a test's, where nothing listens.
    #[cfg(test)]
    pub fn unreachable(address: SocketAddr) -> Gateway {
        Gateway { address, config: None }
    }

    /// A channel to the gateway, connected at its first call and again
    /// after the gateway started again; each request bounded by `within`
    /// when given.
    pub fn channel(&self, within: Option<Duration>) -> Result<Channel, String> {
        let config = self.config.clone().ok_or_else(|| "the web console has no certificate for the gateway".to_string())?;
        Ok(tls::channel(config, self.address, "embra-apid", within))
    }
}

#[cfg(test)]
mod tests {
    use super::Gateway;
    use embra_common::tls::test_support::{TestCa, Usage, caller_through, stand_in_service};
    use embra_common::tls::{self, Callers};

    /// The web console reaches the gateway as itself, under the gateway's
    /// own name: a server under another name is not reached, and a gateway
    /// that has no certificate to show reaches nothing.
    #[tokio::test]
    async fn the_web_console_reaches_the_gateway_as_itself_under_its_own_name() {
        let ca = TestCa::new();
        let config = tls::client_config(&ca.authority(), Some(&ca.service("embra-web", Usage::Client)), tls::ALPN_H2).unwrap();
        let apid = stand_in_service(&ca, "embra-apid", Callers::Only(vec!["embra-web".into(), "embra-console".into()])).await;
        assert_eq!(caller_through(Gateway::with(apid, config.clone()).channel(None).unwrap()).await.unwrap(), "embra-web");
        let elsewhere = stand_in_service(&ca, "embra-brain", Callers::Anyone).await;
        assert!(caller_through(Gateway::with(elsewhere, config).channel(None).unwrap()).await.is_err(), "not under another name");
        assert!(Gateway::unreachable(apid).channel(None).is_err());
    }

    /// The web console asks the trust service for its client certificate,
    /// with its token, and shows it to the gateway.
    #[tokio::test]
    async fn the_web_console_asks_for_its_client_certificate_with_its_token() {
        use embra_common::proto::trust::CertRole;
        use embra_common::tls::test_support::{StandInTrust, TrustAsked};
        let dir = std::env::temp_dir().join(format!("embra-web-gateway-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        let trust = StandInTrust::start(TestCa::new(), &dir, &[("embra-web", token)]).await;
        std::fs::write(dir.join("embra-web.token"), format!("{token}\n")).unwrap();
        let apid = stand_in_service(&trust.ca, "embra-apid", Callers::Only(vec!["embra-web".into()])).await;
        let gateway = Gateway::with(apid, super::web_tls(&trust.trust(&dir)).await.expect("a certificate"));
        assert_eq!(caller_through(gateway.channel(None).unwrap()).await.unwrap(), "embra-web");
        assert_eq!(trust.asked(), [TrustAsked { service: "embra-web".into(), role: CertRole::Client, dns: vec!["embra-web.localhost".into()], ips: vec![], token: Some(token.into()) }]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every channel to the gateway is made here: no other file of the web
    /// console makes a channel of its own to it.
    #[test]
    fn every_channel_to_the_gateway_is_made_in_one_place() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut makers = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.extension().is_none_or(|e| e != "rs") || name == "gateway.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let code = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
            for maker in ["Channel::from_shared(", "Endpoint::from_shared(", "EmbraApiClient::connect(", "SwarmServiceClient::connect("] {
                if code.contains(maker) {
                    makers.push(format!("{name}: {maker}"));
                }
            }
            // A channel over TLS is made here for the gateway, and in the
            // swarm feed for the swarm service, by its own name.
            if name != "swarm_feed.rs" && code.contains("tls::channel(") {
                makers.push(format!("{name}: tls::channel("));
            }
        }
        assert!(makers.is_empty(), "{makers:#?}");
    }
}
