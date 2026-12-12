//! Manages gRPC connections to backend services (embra-brain, embra-trustd).

use embra_common::proto::brain::brain_service_client::BrainServiceClient;
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
use tonic::transport::Channel;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

#[derive(Clone)]
pub struct BackendConnections {
    brain_addr: std::net::SocketAddr,
    /// Where the trust service is, the copy of the machine's CA certificate
    /// every service's name is verified under, and the gateway's token
    /// (`embra_common::tls::Trust::os`; a test's own).
    trust_at: embra_common::tls::Trust,
    brain: Arc<RwLock<Option<BrainServiceClient<Channel>>>>,
    trust: Arc<RwLock<Option<TrustServiceClient<Channel>>>>,
}

impl BackendConnections {
    pub fn new(brain_addr: std::net::SocketAddr, trust_addr: std::net::SocketAddr) -> Self {
        Self {
            brain_addr,
            trust_at: embra_common::tls::Trust { address: trust_addr, ..embra_common::tls::Trust::os() },
            brain: Arc::new(RwLock::new(None)),
            trust: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn brain_client(&self) -> Result<BrainServiceClient<Channel>, tonic::Status> {
        // Try cached connection first
        {
            let guard = self.brain.read().await;
            if let Some(client) = guard.as_ref() {
                return Ok(client.clone());
            }
        }

        let channel = self.brain_channel().await?;

        // GetMedia responses carry stored image bytes (≤ MEDIA_UPLOAD_MAX);
        // tonic's 4 MiB default would reject them at this hop.
        let client = BrainServiceClient::new(channel)
            .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES);
        *self.brain.write().await = Some(client.clone());
        info!("Connected to embra-brain at {}", self.brain_addr);
        Ok(client)
    }

    /// The channel to the brain: over TLS under the brain's own name, with
    /// the gateway's own certificate as a client (`embra-apid`), which the
    /// trust service mints for the gateway's token. It connects at its first
    /// call, and again after the brain started again.
    pub async fn brain_channel(&self) -> Result<Channel, tonic::Status> {
        use embra_common::tls;
        let unavailable = |e: tls::TlsError| tonic::Status::unavailable(format!("Brain service unavailable: {e}"));
        let identity = tls::own_identity(&self.trust_at, "embra-apid", embra_common::proto::trust::CertRole::Client).await.map_err(unavailable)?;
        let config = tls::client_config(&self.trust_at.authority().map_err(unavailable)?, Some(&identity), tls::ALPN_H2).map_err(unavailable)?;
        Ok(tls::channel(config, self.brain_addr, "embra-brain", None))
    }

    pub async fn trust_client(&self) -> Result<TrustServiceClient<Channel>, tonic::Status> {
        {
            let guard = self.trust.read().await;
            if let Some(client) = guard.as_ref() {
                return Ok(client.clone());
            }
        }

        // Over TLS, the trust service's own name verified under the copy of
        // the machine's CA certificate embrad makes. The channel connects at
        // its first call, and again after the trust service started again.
        let channel = embra_common::tls::trust_channel(&self.trust_at.ca, self.trust_at.address, None)
            .map_err(|e| tonic::Status::unavailable(format!("Trust service unavailable: {}", e)))?;

        let client = TrustServiceClient::new(channel);
        *self.trust.write().await = Some(client.clone());
        info!("embra-trustd at {}, over TLS", self.trust_at.address);
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::BackendConnections;
    use embra_common::proto::common::HealthCheckRequest;
    use embra_common::tls::test_support::{StandInTrust, TestCa};

    /// The gateway reaches trustd over TLS under trustd's own name, verified
    /// under the copy of the machine's CA certificate; under another CA it
    /// reaches nothing. By default the copy is where embrad writes it.
    #[tokio::test]
    async fn the_gateway_reaches_trustd_over_tls_under_its_own_name() {
        let dir = std::env::temp_dir().join(format!("embra-apid-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let trust = StandInTrust::start(TestCa::new(), &dir, &[]).await;
        let mut backends = BackendConnections::new("127.0.0.1:1".parse().unwrap(), trust.address);
        assert_eq!(backends.trust_at.ca, std::path::Path::new("/run/embra/trust/ca.crt"));
        backends.trust_at.ca = trust.ca_file.clone();
        let mut client = backends.trust_client().await.expect("a client");
        assert_eq!(client.health_check(HealthCheckRequest {}).await.expect("answered").into_inner().service_name, "embra-trustd");
        let elsewhere = dir.join("elsewhere.crt");
        std::fs::write(&elsewhere, TestCa::new().pem).unwrap();
        let mut other = BackendConnections::new("127.0.0.1:1".parse().unwrap(), trust.address);
        other.trust_at.ca = elsewhere;
        assert!(other.trust_client().await.unwrap().health_check(HealthCheckRequest {}).await.is_err(), "trustd's certificate is not of that CA");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The gateway reaches the brain as itself: over TLS under the brain's
    /// own name, with the client certificate the trust service mints for the
    /// gateway's token. A server under another name is not reached.
    #[tokio::test]
    async fn the_gateway_reaches_the_brain_as_itself_over_a_link_it_verified() {
        use embra_common::proto::trust::CertRole;
        use embra_common::tls::Callers;
        use embra_common::tls::test_support::{TrustAsked, caller_through, stand_in_service};
        let dir = std::env::temp_dir().join(format!("embra-apid-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        let trust = StandInTrust::start(TestCa::new(), &dir, &[("embra-apid", token)]).await;
        std::fs::write(dir.join("embra-apid.token"), format!("{token}\n")).unwrap();
        let brain = stand_in_service(&trust.ca, "embra-brain", Callers::Only(vec!["embra-apid".into()])).await;
        let mut backends = BackendConnections::new(brain, trust.address);
        backends.trust_at = trust.trust(&dir);
        assert_eq!(caller_through(backends.brain_channel().await.unwrap()).await.unwrap(), "embra-apid");
        assert_eq!(trust.asked(), [TrustAsked { service: "embra-apid".into(), role: CertRole::Client, dns: vec!["embra-apid.localhost".into()], ips: vec![], token: Some(token.into()) }]);
        let elsewhere = stand_in_service(&trust.ca, "embra-web", Callers::Anyone).await;
        let mut wrong = BackendConnections::new(elsewhere, trust.address);
        wrong.trust_at = trust.trust(&dir);
        assert!(caller_through(wrong.brain_channel().await.unwrap()).await.is_err(), "not under another name");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
