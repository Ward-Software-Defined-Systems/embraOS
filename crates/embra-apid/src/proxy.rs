//! Manages gRPC connections to backend services (embra-brain, embra-trustd).

use embra_common::proto::brain::brain_service_client::BrainServiceClient;
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
use tonic::transport::Channel;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

#[derive(Clone)]
pub struct BackendConnections {
    brain_addr: String,
    trust_addr: std::net::SocketAddr,
    /// The copy of the machine's CA certificate trustd's name is verified
    /// under (`embra_common::tls::CA_PATH`; a test's own).
    trust_ca: std::path::PathBuf,
    brain: Arc<RwLock<Option<BrainServiceClient<Channel>>>>,
    trust: Arc<RwLock<Option<TrustServiceClient<Channel>>>>,
}

impl BackendConnections {
    pub fn new(brain_addr: String, trust_addr: std::net::SocketAddr) -> Self {
        Self {
            brain_addr,
            trust_addr,
            trust_ca: std::path::PathBuf::from(embra_common::tls::CA_PATH),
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

        // Connect
        let channel = Channel::from_shared(self.brain_addr.clone())
            .map_err(|e| tonic::Status::internal(format!("Invalid brain address: {}", e)))?
            .connect()
            .await
            .map_err(|e| tonic::Status::unavailable(format!("Brain service unavailable: {}", e)))?;

        // GetMedia responses carry stored image bytes (≤ MEDIA_UPLOAD_MAX);
        // tonic's 4 MiB default would reject them at this hop.
        let client = BrainServiceClient::new(channel)
            .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES);
        *self.brain.write().await = Some(client.clone());
        info!("Connected to embra-brain at {}", self.brain_addr);
        Ok(client)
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
        let channel = embra_common::tls::trust_channel(&self.trust_ca, self.trust_addr, None)
            .map_err(|e| tonic::Status::unavailable(format!("Trust service unavailable: {}", e)))?;

        let client = TrustServiceClient::new(channel);
        *self.trust.write().await = Some(client.clone());
        info!("embra-trustd at {}, over TLS", self.trust_addr);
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
        let mut backends = BackendConnections::new("http://127.0.0.1:1".to_string(), trust.address);
        assert_eq!(backends.trust_ca, std::path::Path::new("/run/embra/trust/ca.crt"));
        backends.trust_ca = trust.ca_file.clone();
        let mut client = backends.trust_client().await.expect("a client");
        assert_eq!(client.health_check(HealthCheckRequest {}).await.expect("answered").into_inner().service_name, "embra-trustd");
        let elsewhere = dir.join("elsewhere.crt");
        std::fs::write(&elsewhere, TestCa::new().pem).unwrap();
        let mut other = BackendConnections::new("http://127.0.0.1:1".to_string(), trust.address);
        other.trust_ca = elsewhere;
        assert!(other.trust_client().await.unwrap().health_check(HealthCheckRequest {}).await.is_err(), "trustd's certificate is not of that CA");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
