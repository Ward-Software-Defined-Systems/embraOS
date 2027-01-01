//! embra-trustd — PKI and soul verification service.

mod config;
mod soul;
mod pki;

use crate::config::TrustdConfig;
use crate::soul::SoulVerifier;
use crate::pki::{PKIManager, Validity};

use embra_common::proto::trust::trust_service_server::{TrustService, TrustServiceServer};
use embra_common::proto::trust::*;
use embra_common::proto::common;

use embra_boot::names::{self, LeafNames};
use embra_common::tls::{self, Reach};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tonic::{transport::Server, Request, Response, Status};
use tracing::info;

/// What trustd reads of the machine when it mints: the kernel's name for
/// it, the addresses its cards hold, the name the operator stored
/// (`/network hostname`) and whether mDNS is on.
#[derive(Clone, Debug, Default)]
struct Seen {
    hostname: Option<String>,
    addresses: Vec<IpAddr>,
    operator: Option<String>,
    /// The operator's mDNS switch (`/network mdns`): the machine answers to
    /// its name under `.local`, and the certificate names it.
    mdns: bool,
}

impl Seen {
    fn now() -> Seen {
        Seen::with(std::path::Path::new(embra_boot::net_settings::SETTINGS_PATH))
    }

    /// The machine, with the operator's settings read from `settings`.
    fn with(settings: &std::path::Path) -> Seen {
        let Asked { operator, mdns } = Asked::of(settings);
        Seen { hostname: names::hostname(), addresses: names::addresses(), operator, mdns }
    }
}

/// What the operator asked of the machine's names: its name and the mDNS
/// switch. This much the start reads, and no more of the machine: the list
/// of its addresses waits for as long as a card's driver takes to start
/// (`names::addresses`), a slow USB Wi-Fi adapter's half a minute, and embrad
/// halts a machine whose trust service has not opened its port in time.
struct Asked {
    operator: Option<String>,
    mdns: bool,
}

impl Asked {
    fn of(settings: &std::path::Path) -> Asked {
        // Settings that cannot be read name nothing: a certificate without
        // the operator's name is better than none.
        let (settings, _) = embra_boot::net_settings::read(settings).unwrap_or_else(|e| {
            tracing::warn!("{} could not be read ({e}): the certificate goes without the operator's name for the machine", settings.display());
            Default::default()
        });
        Asked { operator: settings.hostname, mdns: settings.mdns }
    }
}

struct TrustServiceImpl {
    verifier: Arc<SoulVerifier>,
    pki: Arc<RwLock<PKIManager>>,
    start_time: std::time::Instant,
    /// The machine as it is at a request: [`Seen::now`], or a test's own.
    seen: Arc<dyn Fn() -> Seen + Send + Sync>,
    /// Where embrad keeps each service's token (`tls::TOKENS_DIR`), or a
    /// test's own.
    tokens: PathBuf,
}

#[tonic::async_trait]
impl TrustService for TrustServiceImpl {
    async fn verify_soul(
        &self,
        request: Request<VerifySoulRequest>,
    ) -> Result<Response<VerifySoulResponse>, Status> {
        let req = request.into_inner();
        let (valid, computed, stored, error) = self.verifier.verify().await;
        Ok(Response::new(apply_expected_hash(&req.expected_hash, valid, computed, stored, error)))
    }

    async fn get_soul_status(
        &self,
        _request: Request<GetSoulStatusRequest>,
    ) -> Result<Response<GetSoulStatusResponse>, Status> {
        let (valid, computed, stored, _) = self.verifier.verify().await;

        // `sealed`: a hash is stored for this instance, so the operator
        // sealed it. `verified`: the soul as stored matches it now. Both
        // false on a first run; sealed and not verified is a tampered or
        // lost soul (#15: `sealed` used to mean "a document exists").
        Ok(Response::new(GetSoulStatusResponse {
            status: Some(common::SoulStatus {
                sealed: !stored.is_empty(),
                sha256: computed,
                sealed_at: None,
                verified: valid,
            }),
        }))
    }

    async fn get_sealed_soul(
        &self,
        request: Request<GetSealedSoulRequest>,
    ) -> Result<Response<GetSealedSoulResponse>, Status> {
        // The list first, before a path is built from the name; then the
        // service's token, before the database is asked anything.
        let service = request.get_ref().service.as_str();
        if !tls::SOUL_READERS.contains(&service) {
            return Err(Status::permission_denied(format!("{service:?} is no service the sealed soul is handed to")));
        }
        if !holds(tls::token_of(&request), || tls::read_token(&tls::token_path(&self.tokens, service))) {
            return Err(Status::unauthenticated(format!("the sealed soul is handed to the holder of {service}'s token alone")));
        }
        let (standing, hash, soul_json, reason) = match self.verifier.sealed().await {
            soul::Sealed::Soul { hash, text } => (SoulStanding::Sealed, hash, text, String::new()),
            soul::Sealed::None => (SoulStanding::None, String::new(), String::new(), String::new()),
            soul::Sealed::Refused(reason) => (SoulStanding::Refused, String::new(), String::new(), reason),
            soul::Sealed::Unread(reason) => (SoulStanding::Unread, String::new(), String::new(), reason),
        };
        Ok(Response::new(GetSealedSoulResponse { standing: standing as i32, hash, soul_json, reason }))
    }

    async fn generate_certificate(
        &self,
        request: Request<GenerateCertRequest>,
    ) -> Result<Response<GenerateCertResponse>, Status> {
        // The table first, before a path is built from the name; then the
        // service's token, before anything of the machine is read or the CA
        // is issued again.
        let reach = reach_asked(request.get_ref()).map_err(Status::invalid_argument)?;
        admitted(&self.tokens, &request.get_ref().common_name, &request)?;
        let req = request.into_inner();
        let (is_server, is_client) = usages_for(req.role());
        let (dns, ips, validity, pki) = match reach {
            // Between the services: the service's own name under
            // `localhost`, nothing of the machine read, no date that a
            // clock can make wrong.
            Reach::Loopback => {
                let dns = loopback_names(&req).map_err(Status::invalid_argument)?;
                (dns, Vec::new(), Validity::Always, self.pki.read().await)
            }
            // Between the machines of a swarm: the links' one name, which
            // is no machine's, and nothing of the machine read. A year: a
            // link checks a certificate's dates.
            Reach::Links => {
                let dns = link_names(&req).map_err(Status::invalid_argument)?;
                (dns, Vec::new(), Validity::Year, self.pki.read().await)
            }
            Reach::Machine => {
                // On the blocking pool: the machine's addresses are read
                // under the kernel's network lock, which a card's starting
                // driver holds for seconds, and this is one of the runtime's
                // own threads.
                let look = self.seen.clone();
                let seen = tokio::task::spawn_blocking(move || look()).await.map_err(|e| Status::internal(format!("The machine's names could not be read: {e}")))?;
                let mut pki = self.pki.write().await;
                // The operator's name for the machine, and its name under
                // `.local` while mDNS is on, are names the CA signs from
                // here on: its certificate is issued again when it does not
                // admit them.
                pki.admit(seen.operator.as_deref(), seen.mdns)
                    .map_err(|e| Status::internal(format!("The CA certificate could not be issued again: {e}")))?;
                let local = seen.mdns.then(|| names::local_name(seen.operator.as_deref(), pki.ca_id().as_deref())).flatten();
                let own = names::leaf_names(pki.set(), seen.hostname.as_deref(), local.as_deref(), &seen.addresses);
                let (dns, ips) = requested(&req, &own).map_err(Status::invalid_argument)?;
                (dns, ips, Validity::Year, pki.downgrade())
            }
        };

        let minted = pki
            .mint(&req.common_name, &dns, &ips, is_server, is_client, validity)
            .map_err(|e| Status::internal(format!("Certificate generation failed: {}", e)))?;
        info!(
            "A certificate for {}: {}",
            req.common_name,
            dns.iter().cloned().chain(ips.iter().map(|ip| ip.to_string())).collect::<Vec<_>>().join(" ")
        );

        Ok(Response::new(GenerateCertResponse {
            cert_pem: minted.cert_pem,
            key_pem: minted.key_pem,
            serial: minted.serial,
            expires_at: minted.expires_at.to_string(),
        }))
    }

    async fn get_ca_certificate(
        &self,
        _request: Request<GetCaRequest>,
    ) -> Result<Response<GetCaResponse>, Status> {
        let pki = self.pki.read().await;
        let ca_pem = pki.ca_cert_pem()
            .map_err(|e| Status::internal(format!("Failed to read CA cert: {}", e)))?;

        Ok(Response::new(GetCaResponse {
            ca_cert_pem: ca_pem,
        }))
    }

    async fn health_check(
        &self,
        _request: Request<common::HealthCheckRequest>,
    ) -> Result<Response<common::HealthCheckResponse>, Status> {
        Ok(Response::new(common::HealthCheckResponse {
            status: common::HealthStatus::Healthy as i32,
            service_name: "embra-trustd".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds: self.start_time.elapsed().as_secs(),
            details: std::collections::HashMap::new(),
        }))
    }
}

/// The reply to `VerifySoul`: the verifier's verdict, unless the caller
/// named the hash it expects and the computed one differs, which fails the
/// verdict with both hashes kept for the caller's diagnosis. An empty
/// expectation is no expectation.
fn apply_expected_hash(
    expected: &str,
    valid: bool,
    computed: String,
    stored: String,
    error: String,
) -> VerifySoulResponse {
    if !expected.is_empty() && computed != expected {
        return VerifySoulResponse {
            valid: false,
            error: format!("Expected hash {} but computed {}", expected, computed),
            computed_hash: computed,
            stored_hash: stored,
        };
    }
    VerifySoulResponse { valid, computed_hash: computed, stored_hash: stored, error }
}

/// The default log filter: this crate and every other at INFO. `RUST_LOG`
/// overrides it (`log_filter`). A bare `tracing_subscriber::fmt::init()`
/// read `RUST_LOG` too, and when it was unset — embrad sets it for no
/// child — fell back to ERROR alone, so the log embrad captured for this
/// service stayed empty on the image.
const DEFAULT_LOG_DIRECTIVE: &str = "info";

/// The filter `main` installs: `RUST_LOG` when it is set and parses,
/// otherwise the default.
fn log_filter() -> tracing_subscriber::EnvFilter {
    log_filter_from(std::env::var("RUST_LOG").ok().as_deref())
}

fn log_filter_from(rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    rust_log
        .and_then(|spec| tracing_subscriber::EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_DIRECTIVE))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The subscriber never prints its own complaint: that is an eprintln!, a
    // panic when the log stream refuses a write (a full tmpfs, a dead console).
    tracing_subscriber::fmt().with_env_filter(log_filter()).with_ansi(false).log_internal_errors(false).init();
    let config = TrustdConfig::from_args();

    info!("embra-trustd starting on port {}", config.port);

    // Initialize PKI
    let mut pki = PKIManager::new(config.pki_dir());
    let asked = Asked::of(std::path::Path::new(embra_boot::net_settings::SETTINGS_PATH));
    pki.init(asked.operator.as_deref(), asked.mdns)?;

    // The soul's reader: over TLS to the database under its own name,
    // verified under this service's own CA, with the database's key; over
    // plain HTTP to a development run's.
    let authority = || Ok(tls::Authority::from_pem(&pki.ca_cert_pem()?)?);
    let verifier = Arc::new(SoulVerifier::for_url(config.wardsondb_url.clone(), config.soul_hash_path(), authority, tls::DATABASE_ADDRESS.ip(), PathBuf::from(tls::DATABASE_API_KEY))?);
    let pki = Arc::new(RwLock::new(pki));

    let service = TrustServiceImpl {
        verifier,
        pki,
        start_time: std::time::Instant::now(),
        seen: Arc::new(Seen::now),
        tokens: config.tokens_dir.clone(),
    };

    let addr: std::net::SocketAddr = format!("{}:{}", config.bind, config.port).parse()?;
    let listener = TcpListener::bind(addr).await?;
    info!("embra-trustd listening on {} over TLS, as {}", addr, tls::name_of(tls::TRUST_SERVICE));
    serve(listener, service).await
}

/// How old a caller's connection grows before the caller is asked to make a
/// new one.
const CONNECTION_AGE: std::time::Duration = std::time::Duration::from_secs(30);

/// The service over TLS on `listener`. Its own certificate is minted here,
/// in its own process, for its name under `localhost` and from 1970 to 9999
/// (`tls::IDENTITIES`' first row), and no certificate is asked of a caller:
/// the questions anyone may ask (the soul's verdict and status, the CA's
/// certificate, the health) are answered to anyone, and a certificate is
/// minted for the holder of its service's token alone ([`admitted`]).
async fn serve(listener: TcpListener, service: TrustServiceImpl) -> anyhow::Result<()> {
    let (authority, identity) = {
        let pki = service.pki.read().await;
        let ca = pki.ca_cert_pem()?;
        let own = pki.mint(tls::TRUST_SERVICE, &[tls::name_of(tls::TRUST_SERVICE)], &[], true, false, Validity::Always)?;
        (tls::Authority::from_pem(&ca)?, tls::Identity::from_pem(&own.cert_pem, &own.key_pem)?)
    };
    let connections = tls::serving(listener, &authority, &identity, tls::Callers::Anyone)?;
    // A caller that keeps its connection (the gateway) is asked to make a new
    // one well before the listener ends the old (`tls::Bounds::of`), and
    // between two requests.
    Server::builder()
        .max_connection_age(CONNECTION_AGE)
        .add_service(TrustServiceServer::new(service))
        .serve_with_incoming(connections)
        .await?;
    Ok(())
}

/// The extended key usages a certificate role asks for, as
/// `(is_server, is_client)`: `Server` is server-auth alone, `Client` is
/// client-auth alone, `Peer` and an unspecified role are both. The leaf's
/// EKU follows this pair (`pki.rs::generate_service_cert`).
fn usages_for(role: CertRole) -> (bool, bool) {
    match role {
        CertRole::Server => (true, false),
        CertRole::Client => (false, true),
        CertRole::Peer | CertRole::Unspecified => (true, true),
    }
}

#[cfg(test)]
mod expected_hash_tests {
    use super::apply_expected_hash;

    #[test]
    fn an_expectation_overrides_the_verdict_only_when_it_differs() {
        let ok = apply_expected_hash("", true, "aa".into(), "aa".into(), String::new());
        assert!(ok.valid && ok.error.is_empty(), "no expectation keeps the verdict");
        let same = apply_expected_hash("aa", true, "aa".into(), "aa".into(), String::new());
        assert!(same.valid, "an expectation that matches changes nothing");
        let differs = apply_expected_hash("bb", true, "aa".into(), "aa".into(), String::new());
        assert!(!differs.valid);
        assert!(differs.error.contains("Expected hash bb but computed aa"), "{}", differs.error);
        assert_eq!((differs.computed_hash.as_str(), differs.stored_hash.as_str()), ("aa", "aa"));
        let failed = apply_expected_hash("", false, "aa".into(), "bb".into(), "Hash mismatch".into());
        assert!(!failed.valid && failed.error == "Hash mismatch");
    }
}

#[cfg(test)]
mod role_tests {
    use super::{CertRole, usages_for};

    /// The role on the wire maps to the usages the leaf carries (#52 item
    /// 4): a server role is server-auth alone, a client role client-auth
    /// alone, a peer or an unspecified role both — the default the proto's
    /// zero value takes.
    #[test]
    fn a_role_maps_to_its_usages() {
        assert_eq!(usages_for(CertRole::Server), (true, false));
        assert_eq!(usages_for(CertRole::Client), (false, true));
        assert_eq!(usages_for(CertRole::Peer), (true, true));
        assert_eq!(usages_for(CertRole::Unspecified), (true, true));
        assert_eq!(usages_for(CertRole::try_from(0).unwrap()), (true, true), "the wire's zero value");
    }
}
fn role_word(role: CertRole) -> &'static str {
    match role {
        CertRole::Server => "server",
        CertRole::Client => "client",
        CertRole::Peer => "peer",
        CertRole::Unspecified => "no",
    }
}

/// The roles a service's certificates are minted for, said.
fn roles_said(roles: &[CertRole]) -> String {
    match roles {
        [one] => format!("the {} role", role_word(*one)),
        _ => format!("the {} roles", roles.iter().map(|role| role_word(*role)).collect::<Vec<_>>().join(" and ")),
    }
}

/// The first gate of `GenerateCertificate` (#10): a certificate is minted
/// for a row of the table alone (`tls::IDENTITIES`: a service and a role),
/// and the trust service's own row never over the RPC. Another role, the
/// wire's zero value among them (which is both usages, `usages_for`), is
/// refused naming the roles there are: nothing of this machine but the
/// swarm service's link certificate is good for both ends of a connection,
/// which is what tells a swarm identity under this CA (`embra_swarm::chain`).
/// The row says where the certificate is used.
fn reach_asked(req: &GenerateCertRequest) -> Result<Reach, String> {
    let cn = req.common_name.as_str();
    let roles = tls::roles_of(cn);
    if roles.is_empty() {
        return Err(format!("common name {cn:?} is not a service identity of this OS"));
    }
    if cn == tls::TRUST_SERVICE {
        return Err(format!("common name {cn:?} is the trust service's own, made in its own process and never asked for"));
    }
    tls::reach_of(cn, req.role()).ok_or_else(|| format!("common name {cn:?} is minted for {} alone; the request asks for {} role", roles_said(&roles), role_word(req.role())))
}

/// The token gate: a certificate is minted for the holder of its service's
/// token alone, the one embrad made for this boot and wrote where that
/// service's user alone reads it (`tls::TOKENS_DIR`). A token file that is
/// missing, empty or cut admits nobody, and two tokens are compared in a
/// time that does not depend on where they differ.
fn admitted<T>(dir: &Path, service: &str, request: &Request<T>) -> Result<(), Status> {
    if holds(tls::token_of(request), || tls::read_token(&tls::token_path(dir, service))) {
        return Ok(());
    }
    Err(Status::unauthenticated(format!("a certificate for {service} is minted for the holder of its token alone")))
}

/// Whether what a caller shows is the token that is held, which is read
/// only for a caller that shows one.
fn holds(shown: Option<&str>, held: impl FnOnce() -> Option<String>) -> bool {
    shown.is_some_and(|shown| held().is_some_and(|held| tls::same_token(&held, shown)))
}

/// What a certificate between the services names: the service's own name
/// under `localhost`, and no address. A request lists that name or nothing;
/// another name or an address is refused, naming it.
fn loopback_names(req: &GenerateCertRequest) -> Result<Vec<String>, String> {
    let own = tls::name_of(&req.common_name);
    if let Some(dns) = req.san_dns.iter().find(|dns| !dns.eq_ignore_ascii_case(&own)) {
        return Err(format!("DNS name {dns:?} is not {}'s name on loopback, {own}", req.common_name));
    }
    if let Some(address) = req.san_ip.first() {
        return Err(format!("address {address:?} is on no certificate between the services"));
    }
    Ok(vec![own])
}

/// What a swarm link's certificate names: the links' one name
/// (`tls::LINK_NAME`), and no address. A request lists nothing, as the
/// swarm service's does; a name or an address in it is refused, naming it.
fn link_names(req: &GenerateCertRequest) -> Result<Vec<String>, String> {
    if let Some(named) = req.san_dns.first().or(req.san_ip.first()) {
        return Err(format!("{named:?} is on no certificate of a swarm's links, which names nothing of the machine"));
    }
    Ok(vec![tls::LINK_NAME.to_string()])
}

/// The names of a certificate a browser verifies (the web console's): this
/// machine's own (`own`:
/// `localhost`, its name when the CA admits it, the loopback addresses and
/// the private addresses its cards hold). A request without names gets
/// them all, which is what the services send: the list is then read in one
/// place, and a name that changed between two readings cannot fail the
/// request of a service the boot cannot do without. A request that lists
/// names gets those, and the first one the machine does not hold is named
/// in the refusal: the request's list is never the list of what the CA
/// signs.
fn requested(req: &GenerateCertRequest, own: &LeafNames) -> Result<(Vec<String>, Vec<IpAddr>), String> {
    if req.san_dns.is_empty() && req.san_ip.is_empty() {
        return Ok((own.dns.clone(), own.ips.clone()));
    }
    if let Some(dns) = req.san_dns.iter().find(|d| !own.dns.iter().any(|have| have.eq_ignore_ascii_case(d))) {
        return Err(format!("DNS name {dns:?} is not a name of this machine"));
    }
    let mut ips = Vec::with_capacity(req.san_ip.len());
    for text in &req.san_ip {
        match text.parse::<IpAddr>() {
            Ok(ip) if own.ips.contains(&ip) => ips.push(ip),
            _ => return Err(format!("address {text:?} is not an address this machine holds")),
        }
    }
    Ok((req.san_dns.clone(), ips))
}

#[cfg(test)]
mod minting_gate_tests {
    use super::*;
    use embra_boot::names::CaSet;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

    fn request(cn: &str, dns: &[&str], ips: &[&str]) -> GenerateCertRequest {
        GenerateCertRequest {
            common_name: cn.to_string(),
            san_dns: dns.iter().map(|s| s.to_string()).collect(),
            san_ip: ips.iter().map(|s| s.to_string()).collect(),
            role: CertRole::Server as i32,
        }
    }

    fn request_as(cn: &str, role: CertRole) -> GenerateCertRequest {
        GenerateCertRequest { role: role as i32, ..request(cn, &[], &[]) }
    }

    /// Whether `leaf` is good for a client, for a peer that trusts `ca`.
    fn is_a_clients(ca_pem: &[u8], leaf_pem: &[u8]) -> bool {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(ca_pem).unwrap()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let clients = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider).build().unwrap();
        clients.verify_client_cert(&CertificateDer::from_pem_slice(leaf_pem).unwrap(), &[], UnixTime::now()).is_ok()
    }

    /// The gate takes every row of the table but the trust service's own,
    /// and refuses every other role of a service, naming the roles there
    /// are, and every name the table does not hold.
    #[test]
    fn the_gate_mints_the_tables_rows_and_no_other_role() {
        let roles = [CertRole::Server, CertRole::Client, CertRole::Peer, CertRole::Unspecified];
        for (name, _, _) in tls::IDENTITIES {
            for role in roles {
                let gate = reach_asked(&request_as(name, role));
                match (*name == tls::TRUST_SERVICE, tls::reach_of(name, role)) {
                    (true, _) => assert!(gate.as_ref().is_err_and(|e| e.contains("never asked for")), "{name} {role:?}: {gate:?}"),
                    (false, Some(reach)) => assert_eq!(gate, Ok(reach), "{name} {role:?}"),
                    (false, None) => assert!(gate.as_ref().is_err_and(|e| e.contains(" alone; the request asks for ")), "{name} {role:?}: {gate:?}"),
                }
            }
        }
        assert_eq!(reach_asked(&request_as("embra-web", CertRole::Peer)), Err("common name \"embra-web\" is minted for the server and client roles alone; the request asks for peer role".to_string()));
        assert_eq!(reach_asked(&request_as("embra-console", CertRole::Server)), Err("common name \"embra-console\" is minted for the client role alone; the request asks for server role".to_string()));
        assert_eq!(reach_asked(&request_as("embra-elsewhere", CertRole::Server)), Err("common name \"embra-elsewhere\" is not a service identity of this OS".to_string()));
    }

    /// The swarm service is minted two certificates and no other: its links'
    /// own, good for both ends of a link and naming nothing the machine is
    /// reached at, and its own on loopback, a server's naming it under
    /// `localhost`. A request for its name as a client alone or with no
    /// role is refused, naming the roles, on the gate and through the RPC.
    /// With the machine's names, the links' certificate was one a browser
    /// that holds this machine's CA took for the web console's, in the
    /// hands of the service that runs without privilege.
    #[tokio::test]
    async fn the_swarm_service_is_minted_its_links_certificate_and_its_own_on_loopback_and_no_other() {
        let own = names::leaf_names(&CaSet::Private { hostname: None, local: None }, Some("embraos"), None, &["10.0.2.15".parse().unwrap()]);
        assert_eq!(gate(&request_as("embra-swarmd", CertRole::Peer), &own), Ok((vec!["swarm-link.localhost".to_string()], Vec::new())));
        let naming = GenerateCertRequest { san_dns: vec!["embraos".to_string()], ..request_as("embra-swarmd", CertRole::Peer) };
        assert_eq!(gate(&naming, &own), Err("\"embraos\" is on no certificate of a swarm's links, which names nothing of the machine".to_string()));
        assert_eq!(gate(&request_as("embra-swarmd", CertRole::Server), &own), Ok((vec!["embra-swarmd.localhost".to_string()], Vec::new())));
        assert_eq!(gate(&request_as("embra-swarmd", CertRole::Client), &own), Ok((vec!["embra-swarmd.localhost".to_string()], Vec::new())));
        assert_eq!(
            gate(&request_as("embra-swarmd", CertRole::Unspecified), &own),
            Err("common name \"embra-swarmd\" is minted for the server and client and peer roles alone; the request asks for no role".to_string())
        );

        let (service, dir) = service_on("swarm-peer", seen(Some("embraos"), None, &["10.0.2.15"]));
        let minted = service.generate_certificate(asked(request_as("embra-swarmd", CertRole::Peer))).await.expect("the swarm service's request is minted").into_inner();
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        assert!(verifies(&ca, &minted.cert_pem, tls::LINK_NAME), "good for a server, under the links' own name");
        for name in ["localhost", "10.0.2.15", "127.0.0.1", "embraos", "embra-swarmd.localhost"] {
            assert!(!verifies(&ca, &minted.cert_pem, name), "{name}: it names nothing the machine or a service is reached at");
        }
        assert!(is_a_clients(&ca, &minted.cert_pem), "and for a client");
        assert_ne!(minted.expires_at, "253402300799", "a year: a link checks its dates");
        let loopback = service.generate_certificate(asked(tls::loopback_request("embra-swarmd", CertRole::Server))).await.expect("its own on loopback").into_inner();
        assert!(verifies(&ca, &loopback.cert_pem, "embra-swarmd.localhost") && !verifies(&ca, &loopback.cert_pem, "localhost"));
        assert!(!is_a_clients(&ca, &loopback.cert_pem), "a server's alone");
        let loopback_client = service.generate_certificate(asked(tls::loopback_request("embra-swarmd", CertRole::Client))).await.expect("its loopback client cert").into_inner();
        assert!(is_a_clients(&ca, &loopback_client.cert_pem) && !verifies(&ca, &loopback_client.cert_pem, "embra-swarmd.localhost"), "a client's alone");
        let refused = service.generate_certificate(asked(request_as("embra-swarmd", CertRole::Unspecified))).await.expect_err("unspecified role refused");
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(refused.message().contains("the server and client and peer roles alone"), "{}", refused.message());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The web console is minted two certificates and no other: the one a
    /// browser verifies, a server's naming the machine, and its own on
    /// loopback, a client's naming it under `localhost`. A request for its
    /// name with no role, which is both usages on the wire, got a
    /// certificate good for both ends before this gate.
    #[tokio::test]
    async fn the_web_console_is_minted_its_browsers_certificate_and_a_clients_on_loopback_and_no_other() {
        let own = names::leaf_names(&CaSet::Private { hostname: None, local: None }, Some("embraos"), None, &[]);
        for (role, asked) in [(CertRole::Peer, "peer"), (CertRole::Unspecified, "no")] {
            assert_eq!(
                gate(&request_as("embra-web", role), &own),
                Err(format!("common name \"embra-web\" is minted for the server and client roles alone; the request asks for {asked} role"))
            );
        }
        let (service, dir) = service_on("web-server", seen(Some("embraos"), None, &[]));
        let minted = service.generate_certificate(asked(request_as("embra-web", CertRole::Server))).await.unwrap().into_inner();
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        assert!(verifies(&ca, &minted.cert_pem, "localhost"));
        assert!(!is_a_clients(&ca, &minted.cert_pem), "a server's certificate is no client's");
        let client = service.generate_certificate(asked(tls::loopback_request("embra-web", CertRole::Client))).await.unwrap().into_inner();
        assert!(is_a_clients(&ca, &client.cert_pem) && !verifies(&ca, &client.cert_pem, "embra-web.localhost"), "a client's alone");
        let refused = service.generate_certificate(asked(request_as("embra-web", CertRole::Unspecified))).await.expect_err("no role");
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ledger's database is minted two certificates and no other, each
    /// naming it under `localhost` and nothing the machine is reached at: a
    /// server's for its ports and a client's for its pullers. One of both
    /// usages under this machine's CA is the machine's swarm identity
    /// (`embra_swarm::chain`), and is not minted for it.
    #[tokio::test]
    async fn the_ledgers_database_is_minted_a_servers_and_a_clients_certificate_and_no_other() {
        let own = names::leaf_names(&CaSet::Private { hostname: None, local: None }, Some("embraos"), None, &[]);
        for (role, asked) in [(CertRole::Peer, "peer"), (CertRole::Unspecified, "no")] {
            assert_eq!(
                gate(&request_as(tls::LEDGER_SERVICE, role), &own),
                Err(format!("common name \"wardsondb-ledger\" is minted for the server and client roles alone; the request asks for {asked} role"))
            );
        }
        for role in [CertRole::Server, CertRole::Client] {
            assert_eq!(gate(&tls::loopback_request(tls::LEDGER_SERVICE, role), &own), Ok((vec!["wardsondb-ledger.localhost".to_string()], Vec::new())));
        }
        // A name of the machine is not put on either.
        let naming = GenerateCertRequest { san_dns: vec!["embraos".to_string()], ..request_as(tls::LEDGER_SERVICE, CertRole::Server) };
        assert!(gate(&naming, &own).is_err(), "{:?}", gate(&naming, &own));
        let (service, dir) = service_on("ledger", seen(Some("embraos"), None, &[]));
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        let server = service.generate_certificate(asked(tls::loopback_request(tls::LEDGER_SERVICE, CertRole::Server))).await.unwrap().into_inner();
        assert!(verifies(&ca, &server.cert_pem, "wardsondb-ledger.localhost") && !verifies(&ca, &server.cert_pem, "embraos"));
        assert!(!is_a_clients(&ca, &server.cert_pem), "a server's certificate is no client's");
        let client = service.generate_certificate(asked(tls::loopback_request(tls::LEDGER_SERVICE, CertRole::Client))).await.unwrap().into_inner();
        assert!(is_a_clients(&ca, &client.cert_pem) && !verifies(&ca, &client.cert_pem, "wardsondb-ledger.localhost"), "a client's alone");
        let refused = service.generate_certificate(asked(request_as(tls::LEDGER_SERVICE, CertRole::Peer))).await.expect_err("both usages");
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn seen(hostname: Option<&str>, operator: Option<&str>, addresses: &[&str]) -> Seen {
        Seen { hostname: hostname.map(str::to_string), operator: operator.map(str::to_string), addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(), mdns: false }
    }

    /// A token of the test's own for a service: 32 hexadecimal digits made
    /// from its name.
    fn token_for(service: &str) -> String {
        service.bytes().cycle().take(16).map(|b| format!("{b:02x}")).collect()
    }

    /// A request with its service's token, as the service sends it.
    fn asked(req: GenerateCertRequest) -> Request<GenerateCertRequest> {
        let token = token_for(&req.common_name);
        tls::with_token(req, &token)
    }

    /// Both gates of the RPC, as it runs them: the table, then the names.
    fn gate(req: &GenerateCertRequest, own: &LeafNames) -> Result<(Vec<String>, Vec<IpAddr>), String> {
        match reach_asked(req)? {
            Reach::Machine => requested(req, own),
            Reach::Loopback => loopback_names(req).map(|dns| (dns, Vec::new())),
            Reach::Links => link_names(req).map(|dns| (dns, Vec::new())),
        }
    }

    /// The service over a fresh CA in a directory of the test's own, on a
    /// machine that is what `machine` says, with a token for every service
    /// in the directory's `tokens` ([`token_for`]).
    fn service_on(tag: &str, machine: Seen) -> (TrustServiceImpl, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("embra-trustd-gate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let tokens = dir.join("tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        for service in tls::token_holders() {
            std::fs::write(tls::token_path(&tokens, service), format!("{}\n", token_for(service))).unwrap();
        }
        let service = TrustServiceImpl {
            verifier: Arc::new(SoulVerifier::new("http://127.0.0.1:1".to_string(), dir.join("soul.sha256"))),
            pki: Arc::new(RwLock::new(pki)),
            start_time: std::time::Instant::now(),
            seen: Arc::new(move || machine.clone()),
            tokens,
        };
        (service, dir)
    }

    /// Whether `name` verifies on `leaf` for a browser that imported `ca`.
    fn verifies(ca_pem: &[u8], leaf_pem: &[u8], name: &str) -> bool {
        verifies_at(ca_pem, leaf_pem, name, UnixTime::now())
    }

    /// The same at the clock's reading `now`.
    fn verifies_at(ca_pem: &[u8], leaf_pem: &[u8], name: &str, now: UnixTime) -> bool {
        verifies_der_at(ca_pem, &CertificateDer::from_pem_slice(leaf_pem).unwrap(), name, now)
    }

    /// The same for a certificate as a handshake shows it.
    fn verifies_der_at(ca_pem: &[u8], leaf: &CertificateDer<'_>, name: &str, now: UnixTime) -> bool {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(ca_pem).unwrap()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let browser = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build().unwrap();
        browser.verify_server_cert(leaf, &[], &ServerName::try_from(name.to_string()).unwrap(), &[], now).is_ok()
    }

    /// A service's own certificate on loopback names it under `localhost`
    /// and nothing else, holds from the epoch to the year 9998 and says it
    /// ends in 9999, and is minted with nothing of the machine read and
    /// nothing issued again: this test's machine cannot be read, and its
    /// operator named it a name the CA does not admit.
    #[tokio::test]
    async fn a_services_own_certificate_names_it_under_localhost_alone_and_holds_at_any_clock() {
        let (mut service, dir) = service_on("loopback", seen(Some("orrery"), Some("orrery"), &["127.0.0.1", "10.0.2.15"]));
        service.seen = Arc::new(|| panic!("a certificate on loopback reads nothing of the machine"));
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        let minted = service.generate_certificate(asked(tls::loopback_request("embra-apid", CertRole::Server))).await.expect("minted").into_inner();
        assert_eq!(service.pki.read().await.ca_cert_pem().unwrap(), ca, "nothing issued again");
        assert_eq!(minted.expires_at, "253402300799", "9999-12-31T23:59:59Z");
        let year_9998 = UnixTime::since_unix_epoch(std::time::Duration::from_secs(253_370_764_800));
        for now in [UnixTime::since_unix_epoch(std::time::Duration::from_secs(1)), UnixTime::now(), year_9998] {
            assert!(verifies_at(&ca, &minted.cert_pem, "embra-apid.localhost", now), "{now:?}");
        }
        for other in ["localhost", "127.0.0.1", "orrery", "embra-brain.localhost"] {
            assert!(!verifies(&ca, &minted.cert_pem, other), "{other}");
        }
        assert!(!is_a_clients(&ca, &minted.cert_pem), "a server's alone");
        // A request that lists no name is given the service's own.
        let bare = service.generate_certificate(asked(request_as("embra-brain", CertRole::Client))).await.expect("minted").into_inner();
        assert!(is_a_clients(&ca, &bare.cert_pem) && !verifies(&ca, &bare.cert_pem, "embra-brain.localhost"), "a client's alone");
        assert_eq!(bare.expires_at, "253402300799");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No certificate of this machine but the swarm service's link one is
    /// what another machine takes for this machine's swarm identity: every
    /// row of the table is minted through the RPC and handed to the swarm's
    /// own check, under the pin of this CA's key.
    #[tokio::test]
    async fn no_services_own_certificate_is_a_swarm_identity() {
        use embra_swarm::chain::{Pin, verify};
        let (service, dir) = service_on("swarm-identity", seen(Some("embraos"), None, &["10.0.2.15"]));
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        let pin = Pin::of(CertificateDer::from_pem_slice(&ca).unwrap().as_ref()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        for (name, role, reach) in tls::IDENTITIES.iter().filter(|(name, _, _)| *name != tls::TRUST_SERVICE) {
            let req = match reach {
                Reach::Loopback => tls::loopback_request(name, *role),
                Reach::Machine | Reach::Links => request_as(name, *role),
            };
            let minted = service.generate_certificate(asked(req)).await.unwrap_or_else(|e| panic!("{name} {role:?}: {e}")).into_inner();
            let leaf = CertificateDer::from_pem_slice(&minted.cert_pem).unwrap();
            assert_eq!(verify(leaf.as_ref(), &[], std::slice::from_ref(&pin), now).is_ok(), *role == CertRole::Peer, "{name} {role:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Who shows no token has no file read for it: any program on the
    /// machine may ask, as often as it likes.
    #[test]
    fn a_request_without_a_token_reads_no_file() {
        let held = || Some("0123456789abcdef0123456789abcdef".to_string());
        assert!(!holds(None, || panic!("read for a caller that showed nothing")));
        assert!(!holds(Some("0123456789abcdef0123456789abcde0"), held));
        assert!(!holds(Some("0123456789abcdef0123456789abcdef"), || None));
        assert!(holds(Some("0123456789abcdef0123456789abcdef"), held));
        // The gate hands it the reading and not what was read.
        let code = include_str!("main.rs");
        let gate = code.split("fn admitted<T>(").nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap();
        assert_eq!(gate.matches("read_token(").count(), 1);
        assert!(gate.contains("holds(tls::token_of(request), || tls::read_token("), "{gate}");
    }

    /// A token file that is missing, empty or cut admits nobody, whatever
    /// the request carries: no token, an empty one, the cut one, or the
    /// whole one the file was cut from.
    #[tokio::test]
    async fn a_token_file_that_is_missing_empty_or_cut_admits_nobody() {
        let (service, dir) = service_on("token-files", seen(Some("embraos"), None, &[]));
        let path = tls::token_path(&service.tokens, "embra-console");
        let whole = token_for("embra-console");
        let ask = |token: &str| tls::with_token(tls::loopback_request("embra-console", CertRole::Client), token);
        assert!(service.generate_certificate(ask(&whole)).await.is_ok(), "the file as embrad writes it");
        let cut = whole[..20].to_string();
        let cases = [(None, whole.clone()), (None, String::new()), (Some(String::new()), String::new()), (Some("\n".to_string()), String::new()), (Some(cut.clone()), cut.clone()), (Some(cut), whole.clone()), (Some(whole.to_uppercase()), whole.to_uppercase())];
        for (file, shown) in cases {
            match &file {
                None => {
                    let _ = std::fs::remove_file(&path);
                }
                Some(text) => std::fs::write(&path, text).unwrap(),
            }
            let refused = service.generate_certificate(ask(&shown)).await.expect_err("refused");
            assert_eq!(refused.code(), tonic::Code::Unauthenticated, "{file:?} {shown:?}");
        }
        std::fs::write(&path, format!("{whole}\n")).unwrap();
        let none = service.generate_certificate(Request::new(tls::loopback_request("embra-console", CertRole::Client))).await.expect_err("no token at all");
        assert_eq!(none.code(), tonic::Code::Unauthenticated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The service served over its own TLS on a port of the test's, and the
    /// CA's certificate in a file, as embrad copies it for the clients.
    async fn served(tag: &str, machine: Seen) -> (std::net::SocketAddr, std::path::PathBuf, std::path::PathBuf) {
        let (service, dir) = service_on(tag, machine);
        let ca = dir.join("ca-copy.crt");
        std::fs::write(&ca, service.pki.read().await.ca_cert_pem().unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, service));
        (address, ca, dir)
    }

    /// Over the service's own TLS, a certificate is minted for the holder
    /// of its service's token alone: without one, with another service's
    /// (the swarm service's, for the web console's name) or with one of the
    /// right shape that is no service's, the request is refused before the
    /// machine is read, and the CA is not issued again for the operator's
    /// name; with its own, it is minted.
    #[tokio::test]
    async fn a_certificate_is_minted_for_the_holder_of_its_services_token_and_for_no_other_caller() {
        use embra_common::proto::trust::trust_service_client::TrustServiceClient;
        let (address, ca, dir) = served("holder", seen(Some("orrery"), Some("orrery"), &["127.0.0.1"])).await;
        let mut client = TrustServiceClient::new(tls::trust_channel(&ca, address, Some(std::time::Duration::from_secs(20))).unwrap());
        let web = || request_as("embra-web", CertRole::Server);
        for (shown, said) in [(None, "none"), (Some(token_for("embra-swarmd")), "the swarm service's"), (Some("0".repeat(32)), "no service's")] {
            let req = match &shown {
                None => Request::new(web()),
                Some(token) => tls::with_token(web(), token),
            };
            let refused = client.generate_certificate(req).await.expect_err(said);
            assert_eq!(refused.code(), tonic::Code::Unauthenticated, "{said}");
            assert_eq!(refused.message(), "a certificate for embra-web is minted for the holder of its token alone");
        }
        assert_eq!(CaSet::read(&dir), Some(CaSet::Private { hostname: None, local: None }), "nothing was issued again for a caller without the token");
        let minted = client.generate_certificate(asked(web())).await.expect("its own token").into_inner();
        let ca_now = client.get_ca_certificate(GetCaRequest {}).await.unwrap().into_inner().ca_cert_pem;
        assert!(verifies(&ca_now, &minted.cert_pem, "orrery"), "the operator's name, under the CA issued again for it");
        let swarm = client.generate_certificate(asked(tls::loopback_request("embra-swarmd", CertRole::Server))).await.expect("the swarm service's own, with its token").into_inner();
        assert!(verifies(&ca_now, &swarm.cert_pem, "embra-swarmd.localhost"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sealed soul is handed to a service of the list that shows its own
    /// token, as the bytes its hash is of: not to a caller without a token,
    /// not to one that shows another service's, and not to a service the
    /// soul is not handed to, whatever it shows. Before a seal the answer is
    /// that there is none, and a soul that does not verify is handed to
    /// nobody.
    #[tokio::test]
    async fn the_sealed_soul_is_handed_to_the_holder_of_a_listed_services_token_alone() {
        use embra_common::proto::trust::trust_service_client::TrustServiceClient;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let database = MockServer::start().await;
        let (mut service, dir) = service_on("sealed-soul", seen(Some("embraos"), None, &[]));
        let hash_file = dir.join("soul.sha256");
        service.verifier = Arc::new(SoulVerifier::new(database.uri(), hash_file.clone()));
        let ca = dir.join("ca-copy.crt");
        std::fs::write(&ca, service.pki.read().await.ca_cert_pem().unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, service));
        let mut client = TrustServiceClient::new(tls::trust_channel(&ca, address, Some(std::time::Duration::from_secs(20))).unwrap());
        let ask = |service: &str| GetSealedSoulRequest { service: service.to_string() };
        let as_itself = |service: &str| tls::with_token(ask(service), &token_for(service));

        assert_eq!(tls::SOUL_READERS, [tls::QNM_SERVICE], "the services the soul is handed to");
        for (request, said) in [
            (Request::new(ask(tls::QNM_SERVICE)), "no token"),
            (tls::with_token(ask(tls::QNM_SERVICE), &token_for("embra-swarmd")), "the swarm service's token"),
            (tls::with_token(ask(tls::QNM_SERVICE), &"0".repeat(32)), "no service's token"),
        ] {
            let refused = client.get_sealed_soul(request).await.expect_err(said);
            assert_eq!(refused.code(), tonic::Code::Unauthenticated, "{said}");
            assert_eq!(refused.message(), "the sealed soul is handed to the holder of embra-qnmd's token alone");
        }
        for unlisted in ["embra-swarmd", "embra-web", "embra-brain", "nobody", ""] {
            let refused = client.get_sealed_soul(as_itself(unlisted)).await.expect_err(unlisted);
            assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{unlisted}: its own token opens nothing here");
        }

        // No document and no hash: no soul is sealed.
        let none = client.get_sealed_soul(as_itself(tls::QNM_SERVICE)).await.expect("its own token").into_inner();
        assert_eq!((none.standing(), none.hash.as_str(), none.soul_json.as_str()), (SoulStanding::None, "", ""));

        let soul = serde_json::json!({"format": "graph.v1", "name": "Aster", "nodes": [{"id": "aster", "type": "self", "text": "a"}, {"id": "candor", "type": "value", "text": "b"}], "edges": [{"src": "aster", "dst": "candor", "relation": "holds_value"}]});
        let sealed_hash = soul::hash_of(&serde_json::to_string_pretty(&soul).unwrap());
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": {"_id": "soul", "soul": soul}, "meta": {}}))).mount(&database).await;
        std::fs::write(&hash_file, format!("{sealed_hash}\n")).unwrap();
        let sealed = client.get_sealed_soul(as_itself(tls::QNM_SERVICE)).await.unwrap().into_inner();
        assert_eq!((sealed.standing(), sealed.hash.as_str(), sealed.reason.as_str()), (SoulStanding::Sealed, sealed_hash.as_str(), ""));
        assert_eq!(soul::hash_of(&sealed.soul_json), sealed_hash, "the receiver can hold the bytes against the hash itself");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&sealed.soul_json).unwrap(), soul);

        // A soul that does not verify is handed to nobody.
        std::fs::write(&hash_file, "0".repeat(64)).unwrap();
        let refused = client.get_sealed_soul(as_itself(tls::QNM_SERVICE)).await.unwrap().into_inner();
        assert_eq!((refused.standing(), refused.hash.as_str(), refused.soul_json.as_str(), refused.reason.as_str()), (SoulStanding::Refused, "", "", "Hash mismatch"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The questions anyone may ask are answered over TLS to a caller that
    /// shows no certificate and no token: the health, the CA's certificate,
    /// the soul's verdict and its status. The service is reached under its
    /// own name and under no other, not in plain text, and the certificate
    /// it shows is no swarm identity.
    #[tokio::test]
    async fn the_open_questions_are_answered_without_a_token() {
        use embra_common::proto::trust::trust_service_client::TrustServiceClient;
        use embra_swarm::chain::{Pin, verify};
        let (address, ca, dir) = served("open", seen(Some("embraos"), None, &[])).await;
        let mut client = TrustServiceClient::new(tls::trust_channel(&ca, address, Some(std::time::Duration::from_secs(20))).unwrap());
        assert_eq!(client.health_check(common::HealthCheckRequest {}).await.unwrap().into_inner().service_name, "embra-trustd");
        assert_eq!(client.get_ca_certificate(GetCaRequest {}).await.unwrap().into_inner().ca_cert_pem, std::fs::read(&ca).unwrap());
        let verdict = client.verify_soul(VerifySoulRequest { expected_hash: String::new() }).await.expect("answered").into_inner();
        assert!(!verdict.valid && !verdict.error.is_empty(), "the test's database answers nothing, and the verdict says so");
        assert!(client.get_soul_status(GetSoulStatusRequest {}).await.is_ok());

        let config = tls::client_config(&tls::Authority::from_file(&ca).unwrap(), None, tls::ALPN_H2).unwrap();
        let stream = tls::connect(config.clone(), address, tls::TRUST_SERVICE).await.expect("its own name");
        let shown = stream.get_ref().1.peer_certificates().unwrap()[0].clone();
        let pin = Pin::of(CertificateDer::from_pem_slice(&std::fs::read(&ca).unwrap()).unwrap().as_ref()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        assert!(verify(shown.as_ref(), &[], &[pin], now).is_err(), "no swarm identity");
        // Its own certificate holds at any clock a machine can read at boot.
        let ca_pem = std::fs::read(&ca).unwrap();
        for at in [1, 253_370_764_800] {
            assert!(verifies_der_at(&ca_pem, &shown, "embra-trustd.localhost", UnixTime::since_unix_epoch(std::time::Duration::from_secs(at))), "{at}");
        }
        assert!(tls::connect(config, address, "embra-brain").await.is_err(), "not under another service's name");
        let plain = tonic::transport::Endpoint::from_shared(format!("http://{address}")).unwrap().connect_timeout(std::time::Duration::from_secs(5)).timeout(std::time::Duration::from_secs(5)).connect_lazy();
        assert!(TrustServiceClient::new(plain).health_check(common::HealthCheckRequest {}).await.is_err(), "not in plain text");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// embra-web's request names nothing: trustd reads the machine and the
    /// certificate carries `localhost`, the machine's name, the loopback
    /// addresses and the private addresses its cards hold, under a CA that
    /// was issued again for the operator's name. A public address the
    /// machine holds is on no certificate.
    #[tokio::test]
    async fn this_machines_names_are_filled_in_by_trustd() {
        let (service, dir) = service_on("filled", seen(Some("orrery"), Some("orrery"), &["127.0.0.1", "169.254.10.42", "203.0.113.7", "fe80::5054:ff:fe12:3456"]));
        let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let minted = service.generate_certificate(asked(request("embra-web", &[], &[]))).await.expect("the web console's request is minted").into_inner();
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        for held in ["localhost", "orrery", "127.0.0.1", "::1", "169.254.10.42"] {
            assert!(verifies(&ca, &minted.cert_pem, held), "{held}");
        }
        for not_named in ["203.0.113.7", "fe80::5054:ff:fe12:3456", "embraos", "buildroot", "169.254.10.15"] {
            assert!(!verifies(&ca, &minted.cert_pem, not_named), "{not_named}");
        }
        // The CA admits the operator's name from this request on, and says so in its record.
        assert_eq!(CaSet::read(&dir), Some(CaSet::Private { hostname: Some("orrery".into()), local: None }));
        // When it ends and which one it is.
        let ends: i64 = minted.expires_at.parse().expect("seconds after the epoch");
        assert!((ends - before - 365 * 86_400).abs() < 60, "{ends}");
        assert_eq!(minted.serial.len(), 32);
        let _ = std::fs::remove_dir_all(&dir);

        // A name a DHCP server assigned is the machine's name and is not on
        // the certificate: the CA was not made with it and is not issued
        // again for a name that changes with the network.
        let (service, dir) = service_on("assigned", seen(Some("node-7"), None, &["169.254.10.15"]));
        let first_ca = service.pki.read().await.ca_cert_pem().unwrap();
        let minted = service.generate_certificate(asked(request("embra-web", &[], &[]))).await.unwrap().into_inner();
        assert_eq!(service.pki.read().await.ca_cert_pem().unwrap(), first_ca, "the CA stays as it is");
        assert!(verifies(&first_ca, &minted.cert_pem, "localhost") && verifies(&first_ca, &minted.cert_pem, "169.254.10.15"));
        assert!(!verifies(&first_ca, &minted.cert_pem, "node-7"));
        let _ = std::fs::remove_dir_all(&dir);

        // The default name is admitted by every CA made here.
        let (service, dir) = service_on("default", seen(Some("embraos"), None, &[]));
        let minted = service.generate_certificate(asked(request("embra-web", &[], &[]))).await.unwrap().into_inner();
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        assert!(verifies(&ca, &minted.cert_pem, "embraos") && verifies(&ca, &minted.cert_pem, "127.0.0.1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request that lists names is held to the machine's own: a common
    /// name, a DNS name or an address the machine does not hold is refused,
    /// naming it, before the CA signs anything — on the pure gate and
    /// through the RPC (#10).
    /// The operator's name for the machine and the mDNS switch are read from
    /// the network's settings at every request.
    #[test]
    fn the_operators_name_and_the_mdns_switch_are_read_from_the_networks_settings() {
        let dir = std::env::temp_dir().join(format!("embra-trustd-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings");
        assert!(!Seen::with(&path).mdns && Seen::with(&path).operator.is_none(), "no file: nothing set");
        std::fs::write(&path, "hostname=orrery\nmdns=on\n").unwrap();
        let seen = Seen::with(&path);
        assert_eq!((seen.operator.as_deref(), seen.mdns), (Some("orrery"), true));
        let asked = Asked::of(&path);
        assert_eq!((asked.operator.as_deref(), asked.mdns), (Some("orrery"), true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Nothing before the port is open looks at the machine's addresses:
    /// that waits while a card's driver starts, and embrad halts a machine
    /// whose trust service does not answer in time.
    #[test]
    fn the_start_opens_its_port_without_a_look_at_the_machines_addresses() {
        let source = include_str!("main.rs");
        let start = &source[source.find("async fn main()").unwrap()..];
        let before_the_port = &start[..start.find("TcpListener::bind(").unwrap()];
        // At a request alone, by name and not called.
        assert!(before_the_port.contains("seen: Arc::new(Seen::now)"));
        for look in ["Seen::now()", "Seen::with(", "names::addresses", "names::hostname"] {
            assert!(!before_the_port.contains(look), "{look} before the port is open");
        }
    }

    /// With mDNS on the web console's certificate names the machine's name
    /// under `.local`, under the authority issued again for it at the
    /// request; with it off, not.
    #[tokio::test]
    async fn the_certificate_names_the_local_name_while_mdns_is_on_and_verifies_under_the_ca_issued_for_it() {
        let (service, dir) = service_on("mdns", Seen { mdns: true, ..seen(Some("orrery"), Some("orrery"), &["127.0.0.1"]) });
        let minted = service.generate_certificate(asked(request("embra-web", &[], &[]))).await.expect("minted").into_inner();
        let ca = service.pki.read().await.ca_cert_pem().unwrap();
        for held in ["localhost", "orrery", "orrery.local", "127.0.0.1"] {
            assert!(verifies(&ca, &minted.cert_pem, held), "{held}");
        }
        assert_eq!(CaSet::read(&dir), Some(CaSet::Private { hostname: Some("orrery".into()), local: Some("orrery.local".into()) }));
        let (off, dir_off) = service_on("mdns-off", seen(Some("orrery"), Some("orrery"), &["127.0.0.1"]));
        let minted = off.generate_certificate(asked(request("embra-web", &[], &[]))).await.expect("minted").into_inner();
        let ca = off.pki.read().await.ca_cert_pem().unwrap();
        assert!(!verifies(&ca, &minted.cert_pem, "orrery.local"), "mDNS off: not named");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir_off);
    }

    #[tokio::test]
    async fn a_listed_name_the_machine_does_not_hold_is_refused() {
        let own = names::leaf_names(&CaSet::Private { hostname: None, local: None }, Some("embraos"), None, &["10.0.2.15".parse().unwrap()]);
        let listed = gate(&request("embra-web", &["localhost", "EmbraOS"], &["127.0.0.1", "10.0.2.15"]), &own).expect("names the machine holds");
        assert_eq!(listed.0, ["localhost", "EmbraOS"]);
        assert_eq!(listed.1, ["127.0.0.1".parse::<IpAddr>().unwrap(), "10.0.2.15".parse().unwrap()]);
        assert_eq!(gate(&request("embra-web", &[], &[]), &own), Ok((own.dns.clone(), own.ips.clone())), "no list: the machine's own");
        assert_eq!(gate(&request("embra-apid", &["Embra-Apid.localhost"], &[]), &own), Ok((vec!["embra-apid.localhost".to_string()], Vec::new())), "its own name on loopback, in any case");
        let cases = [
            (request("evil.example", &["localhost"], &[]), "common name \"evil.example\""),
            (request("localhost", &[], &[]), "common name \"localhost\""),
            (request_as("embra-apid", CertRole::Peer), "common name \"embra-apid\" is minted for the server and client roles alone"),
            (request("embra-trustd", &[], &[]), "common name \"embra-trustd\" is the trust service's own"),
            (request("embra-swarmd", &["localhost"], &[]), "DNS name \"localhost\" is not embra-swarmd's name on loopback, embra-swarmd.localhost"),
            (request("embra-apid", &["embra-brain.localhost"], &[]), "DNS name \"embra-brain.localhost\" is not embra-apid's name"),
            (request("embra-apid", &[], &["127.0.0.1"]), "address \"127.0.0.1\" is on no certificate between the services"),
            (request_as("embra-swarm", CertRole::Peer), "common name \"embra-swarm\""),
            (request("embra-web", &["localhost", "evil.example"], &[]), "DNS name \"evil.example\""),
            (request("embra-web", &["buildroot"], &[]), "DNS name \"buildroot\""),
            (request("embra-web", &[], &["192.168.1.9"]), "address \"192.168.1.9\""),
            (request("embra-web", &[], &["not an address"]), "address \"not an address\""),
            (request("embra-web", &["sub.localhost"], &[]), "DNS name \"sub.localhost\""),
        ];
        for (req, named) in cases {
            let err = gate(&req, &own).expect_err(named);
            assert!(err.starts_with(named), "{err}");
        }

        let (service, dir) = service_on("refused", seen(Some("embraos"), None, &["10.0.2.15"]));
        let refused = service.generate_certificate(asked(request("embra-web", &["evil.example"], &[]))).await.expect_err("a name outside the machine's own");
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(refused.message().contains("\"evil.example\""), "{}", refused.message());
        let held = service.generate_certificate(asked(request("embra-web", &["localhost"], &["10.0.2.15"]))).await.expect("names the machine holds").into_inner();
        assert!(String::from_utf8_lossy(&held.cert_pem).contains("BEGIN CERTIFICATE"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod log_filter_tests {
    use super::log_filter_from;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    /// A writer the subscriber under test appends to.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The lines a subscriber built like `main`'s writes under a filter,
    /// with the sink in place of stderr.
    fn logged_under(rust_log: Option<&str>, emit: impl FnOnce()) -> String {
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(log_filter_from(rust_log))
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, emit);
        String::from_utf8(sink.0.lock().unwrap().clone()).unwrap()
    }

    /// Without `RUST_LOG`, the crate's INFO lines are written and nothing
    /// quieter; another crate's warnings still reach the log. The bare
    /// `fmt::init()` wrote ERROR alone here, and the service's log on the
    /// image was empty.
    #[test]
    fn the_default_filter_passes_the_crates_info_lines_and_nothing_quieter() {
        let out = logged_under(None, || {
            tracing::info!(target: "embra_trustd", "an info line of the service");
            tracing::debug!(target: "embra_trustd", "a debug line of the service");
            tracing::warn!(target: "h2::proto", "another crate's warning");
            tracing::debug!(target: "h2::proto", "another crate's debug line");
        });
        assert!(out.contains("an info line of the service"), "{out}");
        assert!(!out.contains("a debug line of the service"), "{out}");
        assert!(out.contains("another crate's warning"), "{out}");
        assert!(!out.contains("another crate's debug line"), "{out}");
    }

    /// `RUST_LOG` wins when it parses; one that does not falls back to the
    /// default instead of silencing the service.
    #[test]
    fn rust_log_overrides_the_default_and_an_unparseable_one_falls_back() {
        let out = logged_under(Some("embra_trustd=debug"), || {
            tracing::debug!(target: "embra_trustd", "a debug line of the service");
        });
        assert!(out.contains("a debug line of the service"), "{out}");
        let out = logged_under(Some("=not a directive="), || {
            tracing::info!(target: "embra_trustd", "still logged");
        });
        assert!(out.contains("still logged"), "{out}");
    }
}
