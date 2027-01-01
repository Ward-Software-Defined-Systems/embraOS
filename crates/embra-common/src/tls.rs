//! TLS between the OS's services (mTLS). Every service that answers on
//! loopback serves TLS 1.3 with a certificate the machine's CA issued for
//! its own name under `localhost` ([`name_of`]: `embra-brain.localhost`),
//! and every client verifies that name and no other, never `localhost` or
//! an address: the web console's certificate carries `localhost` and the
//! machine's addresses, and a client that verified those would take a web
//! console on the port for any service. A server with a list of
//! callers takes a client certificate of a service on it alone, in the
//! handshake ([`Callers`]), and a handler is told which service called
//! ([`Caller`]).
//!
//! The loopback certificates run from 1970 to 9999: a machine whose clock
//! is wrong at boot starts every service. What the trust service mints, and
//! for whom, is one table ([`IDENTITIES`]); a service asks with its token,
//! which embrad makes at every boot ([`TOKENS_DIR`]), and every service
//! reads the machine's CA certificate where embrad copies it ([`CA_PATH`]). A trust anchor's own dates are
//! not checked (rustls-webpki), and its name limits are (`localhost` admits
//! `<service>.localhost`).
//!
//! Every config names its provider, ring ([`provider`]): built from the
//! process's default it would panic, both providers being compiled in.
//! tonic's own TLS is not used for that reason, and because it has no hook
//! for a verifier of ours.

use std::collections::VecDeque;
use std::future::Future as _;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::ServerCertVerifier as _;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tonic::transport::{Channel, Endpoint};

use crate::proto::trust::{CertRole, GenerateCertRequest};

/// A client's configuration, as [`client_config`] makes it: the one type of
/// rustls a service names when it holds one.
pub use rustls::ClientConfig as ClientTls;

/// How long a handshake may take before the connection is closed: one
/// that stalls holds up no other caller, each running by itself.
pub const HANDSHAKE_WITHIN: Duration = Duration::from_secs(10);

/// Where embrad keeps each service's token for the trust service, a file a
/// service (`<service>.token`), each its service's user's alone to read,
/// and the copy of the machine's CA certificate ([`CA_PATH`]). A directory
/// of root's that anyone may enter, made by embrad before any process of
/// another user runs.
pub const TOKENS_DIR: &str = "/run/embra/trust";

/// The machine's CA certificate as every service reads it: embrad's copy of
/// the trust service's (`/embra/state/pki/ca.crt`), made once the trust
/// service answers and before any of its clients starts, so that a service
/// that reads nothing on STATE (the swarm service) reads it too. A copy
/// made before the certificate was issued again for another name still
/// verifies: the certificate keeps its key and its subject, and every
/// service's name is under `localhost`, which every issue admits.
pub const CA_PATH: &str = "/run/embra/trust/ca.crt";

/// The copy's name in [`TOKENS_DIR`].
pub const CA_FILE: &str = "ca.crt";

/// The trust service: its name, and where it answers.
pub const TRUST_SERVICE: &str = "embra-trustd";
pub const TRUST_ADDRESS: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 50001));

/// The QNM neuro-geometric world-state co-processor: its name, loopback port, and address.
pub const QNM_SERVICE: &str = "embra-qnmd";
pub const QNM_PORT: u16 = 50004;
pub const QNM_ADDRESS: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, QNM_PORT));

/// The database: its name, where it answers, the URL its clients ask at
/// (its own name under `localhost`, which a client resolves to that address
/// itself), and the files embrad makes for it at every boot in the keys'
/// directory, root's alone: its API key, its certificate and that
/// certificate's key.
pub const DATABASE_SERVICE: &str = "wardsondb";
pub const DATABASE_ADDRESS: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 8090));
pub const DATABASE_URL: &str = "https://wardsondb.localhost:8090";
pub const DATABASE_API_KEY: &str = "/run/embra/keys/wardsondb-api.key";
pub const DATABASE_CERT: &str = "/run/embra/keys/wardsondb.crt";
pub const DATABASE_CERT_KEY: &str = "/run/embra/keys/wardsondb.key";

/// The ledger's database (embraOS-Epoch-Swarm, experimental): the second
/// instance of the database, the swarm service's own. Its name, where its
/// API answers on loopback, the URL its one client asks at, and the files
/// embrad makes for it before each of its starts, in a directory that is
/// root's, each the swarm service's user's to read and nobody else's: its
/// API key, the certificate it shows on its API and on its replication
/// port with that certificate's key, and the certificate its pullers show
/// to the other members' databases with its key. The second is a client's
/// and the first a server's: no certificate of this machine but the swarm
/// links' own is good for both ends ([`IDENTITIES`]). embrad holds the
/// same places from the boot contract (`embra_boot::swarm::LEDGER_*`).
pub const LEDGER_SERVICE: &str = "wardsondb-ledger";
pub const LEDGER_ADDRESS: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 8092));
pub const LEDGER_URL: &str = "https://wardsondb-ledger.localhost:8092";
pub const LEDGER_API_KEY: &str = "/run/embra/ledger/api.key";
pub const LEDGER_CERT: &str = "/run/embra/ledger/server.crt";
pub const LEDGER_CERT_KEY: &str = "/run/embra/ledger/server.key";
pub const LEDGER_CLIENT_CERT: &str = "/run/embra/ledger/client.crt";
pub const LEDGER_CLIENT_CERT_KEY: &str = "/run/embra/ledger/client.key";

/// A client of the database, to be given its bounds and built: it reaches
/// the database at its own name under `localhost`, resolved to `address`
/// here (a URL's own port is the one dialled), over TLS that verifies that
/// name under the machine's CA alone, over HTTPS alone, through no proxy,
/// following no redirect, and with the database's API key on every request
/// when one is given, in a header marked sensitive.
#[cfg(feature = "database-client")]
pub fn database_client(authority: &Authority, address: std::net::IpAddr, api_key: Option<&str>) -> Result<reqwest::ClientBuilder, TlsError> {
    client_of_a_database(DATABASE_SERVICE, authority, address, api_key)
}

/// A client of the ledger's database: as [`database_client`], under the
/// ledger's own name. Each database shows a certificate for its own name,
/// so a client of one is refused by the other, whatever port it dials. It
/// carries no key: that database gets another at each of its starts, and a
/// request brings the one in force ([`database_bearer`]).
#[cfg(feature = "database-client")]
pub fn ledger_client(authority: &Authority, address: std::net::IpAddr) -> Result<reqwest::ClientBuilder, TlsError> {
    client_of_a_database(LEDGER_SERVICE, authority, address, None)
}

/// How long a client keeps a connection to a database it does not use: less
/// than the database keeps one on which no request was let in
/// (`crates/wardsondb/src/server/callers.rs`, `KEYLESS_FOR`). The client's
/// pool can hold one it opened and never used, and a request on it at the
/// moment the database closes it would fail.
#[cfg(feature = "database-client")]
const DATABASE_IDLE: std::time::Duration = std::time::Duration::from_secs(20);

#[cfg(feature = "database-client")]
fn client_of_a_database(service: &str, authority: &Authority, address: std::net::IpAddr, api_key: Option<&str>) -> Result<reqwest::ClientBuilder, TlsError> {
    let config = client_config(authority, None, ALPN_HTTP11)?;
    let mut builder = reqwest::Client::builder()
        .pool_idle_timeout(DATABASE_IDLE)
        .use_preconfigured_tls((*config).clone())
        .resolve(&name_of(service), SocketAddr::new(address, 0))
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if let Some(key) = api_key {
        builder = builder.default_headers(reqwest::header::HeaderMap::from_iter([(reqwest::header::AUTHORIZATION, database_bearer(key)?)]));
    }
    Ok(builder)
}

/// The header that carries the database's key, marked sensitive: a log of
/// the request never prints it.
#[cfg(feature = "database-client")]
pub fn database_bearer(key: &str) -> Result<reqwest::header::HeaderValue, TlsError> {
    let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| error("the database's key is no header's value"))?;
    bearer.set_sensitive(true);
    Ok(bearer)
}

/// Where a certificate is used, which decides what it names and when it
/// holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Between the OS's services on loopback: the service's own name under
    /// `localhost` alone ([`name_of`]), from 1970 to 9999.
    Loopback,
    /// Where browsers reach this machine: the machine's own names
    /// (`embra_boot::names::leaf_names`), for a year.
    Machine,
    /// Between the machines of a swarm, on the swarm service's links: one
    /// name that is no machine's and no service's ([`LINK_NAME`]), for a
    /// year. A link reads no name (a member is its key,
    /// `embra_swarm::chain`), and a link checks a certificate's dates.
    /// With the machine's names this was a server's certificate for the
    /// names the web console is reached at, held by the one service that
    /// takes other machines' bytes and runs without privilege: a browser
    /// that holds this machine's CA could not tell it from the console's.
    Links,
}

/// The one name on a swarm link's certificate. No link reads it; it is no
/// name the machine is reached at, and no service's own on loopback
/// ([`name_of`]), so no listener of the OS takes its holder for a caller.
pub const LINK_NAME: &str = "swarm-link.localhost";

/// Every certificate the trust service mints: the service, its role, and
/// where it is used. A service's token is good for each of its rows. The
/// first row is the trust service's own, made in its own process and never
/// asked for. One row alone is good for both ends of a connection, the
/// swarm service's link certificate: another machine takes a certificate of
/// both usages under this machine's CA for this machine's swarm identity,
/// whatever it names (`embra_swarm::chain`), so no other certificate of the
/// machine may be one. The ledger's database, which other machines'
/// databases call and which calls theirs, therefore has two rows: a
/// server's for its ports and a client's for its pullers. Another member's
/// database takes either under this machine's CA, for the use it is shown
/// for, and reads no name.
pub const IDENTITIES: &[(&str, CertRole, Reach)] = &[
    (TRUST_SERVICE, CertRole::Server, Reach::Loopback),
    ("wardsondb", CertRole::Server, Reach::Loopback),
    ("embra-apid", CertRole::Server, Reach::Loopback),
    ("embra-apid", CertRole::Client, Reach::Loopback),
    ("embra-brain", CertRole::Server, Reach::Loopback),
    ("embra-brain", CertRole::Client, Reach::Loopback),
    ("embra-web", CertRole::Server, Reach::Machine),
    ("embra-web", CertRole::Client, Reach::Loopback),
    ("embra-console", CertRole::Client, Reach::Loopback),
    ("embra-swarmd", CertRole::Server, Reach::Loopback),
    ("embra-swarmd", CertRole::Client, Reach::Loopback),
    ("embra-swarmd", CertRole::Peer, Reach::Links),
    (LEDGER_SERVICE, CertRole::Server, Reach::Loopback),
    (LEDGER_SERVICE, CertRole::Client, Reach::Loopback),
    (QNM_SERVICE, CertRole::Server, Reach::Loopback),
];

/// Where a service's certificate in a role is used: its row of
/// [`IDENTITIES`], none for a service or a role the table does not hold.
pub fn reach_of(service: &str, role: CertRole) -> Option<Reach> {
    IDENTITIES.iter().find(|(name, held, _)| *name == service && *held == role).map(|(_, _, reach)| *reach)
}

/// The roles a service's certificates are minted for, in the table's order.
pub fn roles_of(service: &str) -> Vec<CertRole> {
    IDENTITIES.iter().filter(|(name, _, _)| *name == service).map(|(_, role, _)| *role).collect()
}

/// The services that hold a token: every name of [`IDENTITIES`] but the
/// trust service's own, once each, in the table's order.
pub fn token_holders() -> Vec<&'static str> {
    let mut holders: Vec<&'static str> = Vec::new();
    for (name, _, _) in IDENTITIES {
        if *name != TRUST_SERVICE && !holders.contains(name) {
            holders.push(name);
        }
    }
    holders
}

/// The services the trust service hands the sealed soul to
/// (`GetSealedSoul`): those that work from it, run as a user of their own
/// and hold no key of the database's. Each shows its own token.
pub const SOUL_READERS: &[&str] = &[QNM_SERVICE];

/// The provider every config of the OS's services is built with.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The name a service is reached at on this machine, and the one its
/// certificate carries: `<service>.localhost`.
pub fn name_of(service: &str) -> String {
    format!("{service}.localhost")
}

/// What could not be set up or verified, in a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsError(pub String);

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TlsError {}

fn error(what: impl std::fmt::Display) -> TlsError {
    TlsError(what.to_string())
}

/// The machine's CA as the one root a service trusts.
#[derive(Clone)]
pub struct Authority {
    roots: Arc<RootCertStore>,
}

impl Authority {
    /// Of the CA's certificate in a file ([`CA_PATH`]).
    pub fn from_file(path: &Path) -> Result<Self, TlsError> {
        let pem = std::fs::read(path).map_err(|e| error(format!("the machine's CA certificate could not be read at {} ({e})", path.display())))?;
        Self::from_pem(&pem)
    }

    /// Of the CA's certificate in PEM, as the trust service hands it.
    pub fn from_pem(ca_pem: &[u8]) -> Result<Self, TlsError> {
        let ca = CertificateDer::from_pem_slice(ca_pem).map_err(|e| error(format!("the CA certificate does not read ({e})")))?;
        let mut roots = RootCertStore::empty();
        roots.add(ca).map_err(|e| error(format!("the CA certificate is no trust anchor ({e})")))?;
        Ok(Self { roots: Arc::new(roots) })
    }
}

/// A service's certificate and its key.
#[derive(Clone)]
pub struct Identity {
    chain: Vec<CertificateDer<'static>>,
    key: Arc<PrivateKeyDer<'static>>,
}

impl Identity {
    /// Of the certificate and the key in PEM, as the trust service hands
    /// them.
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, TlsError> {
        let leaf = CertificateDer::from_pem_slice(cert_pem).map_err(|e| error(format!("the certificate does not read ({e})")))?;
        let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| error(format!("the key does not read ({e})")))?;
        Ok(Self { chain: vec![leaf], key: Arc::new(key) })
    }

    fn key(&self) -> PrivateKeyDer<'static> {
        self.key.clone_key()
    }
}

/// What a server's handshake asks of a client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Callers {
    /// No certificate: anyone on this machine may call (the trust service,
    /// whose minting is gated by tokens).
    Anyone,
    /// A certificate of one of these services, and nothing else.
    Only(Vec<String>),
    /// A certificate of one of these services, or none; what a caller
    /// without one may ask is the server's to say, by method.
    OneOfOrNone(Vec<String>),
}

/// Who called, as the handshake verified it: the service its certificate
/// names (one of the server's list), none for a caller that showed none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub service: Option<String>,
    pub remote: Option<SocketAddr>,
}

impl Caller {
    /// The caller of a request, as tonic hands the connection's to it.
    pub fn of<T>(request: &tonic::Request<T>) -> Option<&Caller> {
        request.extensions().get::<Caller>()
    }
}

/// The first of `services` a certificate is good for, by its name under
/// `localhost`.
fn service_of(cert: &CertificateDer<'_>, services: &[String]) -> Option<String> {
    let end = webpki::EndEntityCert::try_from(cert).ok()?;
    services.iter().find(|service| {
        let name = ServerName::try_from(name_of(service)).expect("a service's name is a DNS name");
        end.verify_is_valid_for_subject_name(&name).is_ok()
    }).cloned()
}

/// The verifier a server's handshake runs on a client's certificate: the
/// chain to the machine's CA, the client's usage, and then a name of one
/// of the services on the list.
#[derive(Debug)]
struct ListVerifier {
    chain: Arc<dyn ClientCertVerifier>,
    services: Vec<String>,
    optional: bool,
}

impl ClientCertVerifier for ListVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        !self.optional
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.chain.root_hint_subjects()
    }

    fn verify_client_cert(&self, end_entity: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>], now: UnixTime) -> Result<ClientCertVerified, rustls::Error> {
        self.chain.verify_client_cert(end_entity, intermediates, now)?;
        match service_of(end_entity, &self.services) {
            Some(_) => Ok(ClientCertVerified::assertion()),
            None => Err(rustls::Error::General("the caller is no service this one takes".to_string())),
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.chain.supported_verify_schemes()
    }
}

/// A server: TLS 1.3, `h2` or the protocol named (`http/1.1` for an HTTP
/// server), its identity, and the callers its handshake takes. No session
/// is resumed.
pub fn server_config(authority: &Authority, identity: &Identity, callers: &Callers, alpn: &[u8]) -> Result<Arc<ServerConfig>, TlsError> {
    let builder = ServerConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS13]).map_err(error)?;
    let mut config = match callers {
        Callers::Anyone => builder.with_no_client_auth().with_single_cert(identity.chain.clone(), identity.key()),
        Callers::Only(services) | Callers::OneOfOrNone(services) => {
            let chain = WebPkiClientVerifier::builder_with_provider(authority.roots.clone(), provider()).build().map_err(error)?;
            let verifier = ListVerifier { chain, services: services.clone(), optional: matches!(callers, Callers::OneOfOrNone(_)) };
            builder.with_client_cert_verifier(Arc::new(verifier)).with_single_cert(identity.chain.clone(), identity.key())
        }
    }
    .map_err(|e| error(format!("the identity is no server's ({e})")))?;
    config.alpn_protocols = vec![alpn.to_vec()];
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// A client: TLS 1.3, `h2` or the protocol named, the machine's CA as the
/// one root, its identity when it has one. The name verified is the one a
/// connection names ([`connect`]). No session is resumed.
pub fn client_config(authority: &Authority, identity: Option<&Identity>, alpn: &[u8]) -> Result<Arc<ClientConfig>, TlsError> {
    let verifier = WebPkiServerVerifier::builder_with_provider(authority.roots.clone(), provider()).build().map_err(error)?;
    let builder = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(error)?
        .with_webpki_verifier(verifier);
    let mut config = match identity {
        Some(identity) => builder.with_client_auth_cert(identity.chain.clone(), identity.key()).map_err(|e| error(format!("the identity is no client's ({e})")))?,
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![alpn.to_vec()];
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

/// Whether a service's certificate verifies under the authority the way the
/// services verify one another: by the service's name, as its clients do
/// ([`client_config`]), and as a caller, as the servers it calls do
/// ([`Callers`]). The trust service asks it of an authority it is about to
/// put in place of another: one under which this fails would start no
/// service at the next boot.
pub fn verify_service(authority: &Authority, identity: &Identity, service: &str) -> Result<(), TlsError> {
    let leaf = identity.chain.first().ok_or_else(|| error("the identity holds no certificate"))?;
    let name = ServerName::try_from(name_of(service)).map_err(|e| error(format!("{service} makes no name ({e})")))?;
    let now = UnixTime::now();
    let clients = WebPkiServerVerifier::builder_with_provider(authority.roots.clone(), provider()).build().map_err(error)?;
    clients.verify_server_cert(leaf, &[], &name, &[], now).map_err(|e| error(format!("a client of {service} would refuse its certificate ({e})")))?;
    let servers = WebPkiClientVerifier::builder_with_provider(authority.roots.clone(), provider()).build().map_err(error)?;
    servers.verify_client_cert(leaf, &[], now).map_err(|e| error(format!("a service that {service} calls would refuse its certificate ({e})")))?;
    Ok(())
}

/// The protocol gRPC runs on.
pub const ALPN_H2: &[u8] = b"h2";
/// The protocol of a plain HTTP request ([`http_get`]).
pub const ALPN_HTTP11: &[u8] = b"http/1.1";

/// An accepted connection: its TLS stream, and who called.
pub struct Accepted {
    stream: tokio_rustls::server::TlsStream<TcpStream>,
    caller: Caller,
    /// For a caller that showed no certificate: what it is kept with.
    nameless: Option<Nameless>,
}

/// What a listener keeps a caller that showed no certificate with: one of
/// its places for such callers, until a newer caller takes it, and the
/// moment the connection ends whatever is said on it.
struct Nameless {
    place: oneshot::Receiver<()>,
    ends: Pin<Box<tokio::time::Sleep>>,
    over: bool,
}

/// The places a listener has for some of its callers. One caller more takes
/// the place of the one that has had it longest, so no number of callers
/// that say nothing keeps a new one out. In a handshake whoever is let go
/// says nothing: one that speaks is through in a moment. A caller without a
/// certificate may be waiting for its answer when as many newer ones have
/// come as the listener keeps.
struct Places {
    most: usize,
    /// Oldest first. A caller gives its place back by dropping its end.
    taken: VecDeque<oneshot::Sender<()>>,
}

impl Places {
    fn of(most: usize) -> Places {
        Places { most, taken: VecDeque::new() }
    }

    /// A place, lost when the receiver answers.
    fn take(&mut self) -> oneshot::Receiver<()> {
        self.taken.retain(|place| !place.is_closed());
        if self.taken.len() >= self.most {
            self.taken.pop_front();
        }
        let (kept, place) = oneshot::channel();
        self.taken.push_back(kept);
        place
    }
}

/// What bounds the callers of a listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// How many callers are in their handshake at once.
    pub handshakes: usize,
    /// How many callers that showed no certificate a listener keeps at
    /// once, and for how long each.
    pub nameless: usize,
    pub nameless_for: Duration,
}

impl Bounds {
    /// The OS's own, for a listener that takes these callers. Nobody is left
    /// the means to hold a service's descriptors by connecting and saying
    /// nothing. Beside listed callers one without a certificate is embrad's
    /// look at a service's health, which takes a moment: thirty seconds and
    /// eight places. A listener that asks nobody for one is the trust
    /// service's: every service comes to it, and its longest answer, the
    /// soul's verdict, may take a minute.
    pub const fn of(callers: &Callers) -> Bounds {
        let (nameless, nameless_for) = match callers {
            Callers::Anyone => (64, Duration::from_secs(120)),
            Callers::Only(_) | Callers::OneOfOrNone(_) => (8, Duration::from_secs(30)),
        };
        Bounds { handshakes: 64, nameless, nameless_for }
    }
}

impl Accepted {
    /// Whether this connection's time is over: a caller that showed no
    /// certificate is not kept for good.
    fn over(&mut self, cx: &mut Context<'_>) -> Option<io::Error> {
        let nameless = self.nameless.as_mut()?;
        nameless.over = nameless.over || Pin::new(&mut nameless.place).poll(cx).is_ready() || nameless.ends.as_mut().poll(cx).is_ready();
        nameless.over.then(|| io::Error::new(io::ErrorKind::TimedOut, "a caller without a certificate is not kept this long"))
    }
}

impl Accepted {
    pub fn caller(&self) -> &Caller {
        &self.caller
    }
}

impl AsyncRead for Accepted {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if let Some(over) = self.over(cx) {
            return Poll::Ready(Err(over));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Accepted {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if let Some(over) = self.over(cx) {
            return Poll::Ready(Err(over));
        }
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(over) = self.over(cx) {
            return Poll::Ready(Err(over));
        }
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(over) = self.over(cx) {
            return Poll::Ready(Err(over));
        }
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl tonic::transport::server::Connected for Accepted {
    type ConnectInfo = Caller;

    fn connect_info(&self) -> Caller {
        self.caller.clone()
    }
}

/// The connections a listener takes, for tonic's `serve_with_incoming`:
/// each handshake runs by itself under [`HANDSHAKE_WITHIN`], so one that
/// stalls holds up no other caller, and one that fails is closed and
/// yields nothing. `callers` is the server's list (the one its config was
/// built with), to name who called. The callers are bounded as the OS
/// bounds them ([`Bounds::of`]).
pub fn incoming(listener: TcpListener, config: Arc<ServerConfig>, callers: Callers) -> tokio_stream::wrappers::ReceiverStream<io::Result<Accepted>> {
    let bounds = Bounds::of(&callers);
    incoming_within(listener, config, callers, bounds)
}

/// [`incoming`] under `bounds`. So many callers are in their handshake at
/// once, and one more takes the place of the oldest of them. A caller that
/// showed no certificate has one of so many places as well, and for so long
/// at most: nothing but a connection is asked of it, so without both it held
/// the service's descriptors for as long as it liked. Once its handshake is
/// done, a caller that showed a listed certificate is bounded by neither.
pub fn incoming_within(listener: TcpListener, config: Arc<ServerConfig>, callers: Callers, bounds: Bounds) -> tokio_stream::wrappers::ReceiverStream<io::Result<Accepted>> {
    let (accepted, stream) = tokio::sync::mpsc::channel(64);
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    let mut handshakes = Places::of(bounds.handshakes);
    let places = Arc::new(Mutex::new(Places::of(bounds.nameless)));
    let services = match callers {
        Callers::Anyone => Vec::new(),
        Callers::Only(services) | Callers::OneOfOrNone(services) => services,
    };
    let services = Arc::new(services);
    tokio::spawn(async move {
        loop {
            let (tcp, remote) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            if accepted.is_closed() {
                return;
            }
            let mut place = handshakes.take();
            let _ = tcp.set_nodelay(true);
            let (acceptor, accepted, services, places) = (acceptor.clone(), accepted.clone(), services.clone(), places.clone());
            tokio::spawn(async move {
                let stream = tokio::select! {
                    shook = tokio::time::timeout(HANDSHAKE_WITHIN, acceptor.accept(tcp)) => match shook {
                        Ok(Ok(stream)) => stream,
                        _ => return,
                    },
                    _ = &mut place => return,
                };
                drop(place);
                let service = stream.get_ref().1.peer_certificates().and_then(|chain| chain.first()).and_then(|leaf| service_of(leaf, &services));
                let nameless = service.is_none().then(|| Nameless {
                    place: places.lock().unwrap_or_else(PoisonError::into_inner).take(),
                    ends: Box::pin(tokio::time::sleep(bounds.nameless_for)),
                    over: false,
                });
                let _ = accepted.send(Ok(Accepted { stream, caller: Caller { service, remote: Some(remote) }, nameless })).await;
            });
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(stream)
}

/// The connections a gRPC server takes on `listener`: its handshake built
/// for `callers` ([`server_config`]) and the same list naming who called
/// ([`incoming`]). One list for both, so what the handshake asks for is what
/// a handler is told.
pub fn serving(listener: TcpListener, authority: &Authority, identity: &Identity, callers: Callers) -> Result<tokio_stream::wrappers::ReceiverStream<io::Result<Accepted>>, TlsError> {
    let config = server_config(authority, identity, &callers, ALPN_H2)?;
    Ok(incoming(listener, config, callers))
}

/// A TLS connection to `service` at `address`, which must show its name
/// under `localhost` and speak the protocol the config offers. The
/// connection and the handshake together take [`HANDSHAKE_WITHIN`] at most.
pub async fn connect(config: Arc<ClientConfig>, address: SocketAddr, service: &str) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let name = ServerName::try_from(name_of(service)).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let wanted = config.alpn_protocols.first().cloned();
    let stream = tokio::time::timeout(HANDSHAKE_WITHIN, async move {
        let tcp = TcpStream::connect(address).await?;
        let _ = tcp.set_nodelay(true);
        tokio_rustls::TlsConnector::from(config).connect(name, tcp).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{service} did not answer in time")))??;
    if stream.get_ref().1.alpn_protocol() != wanted.as_deref() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{service} did not take the protocol asked for")));
    }
    Ok(stream)
}

/// A gRPC channel to `service` at `address`, over TLS that verifies the
/// service's own name; it connects at its first call, and again after a
/// connection is lost. The channel's URI names the service; the connector
/// dials the address. `request_within` bounds each request (a stream's
/// first answer for a stream).
pub fn channel(config: Arc<ClientConfig>, address: SocketAddr, service: &str, request_within: Option<Duration>) -> Channel {
    let (endpoint, connector) = endpoint_to(config, address, service, request_within);
    endpoint.connect_with_connector_lazy(connector)
}

/// [`channel`], connected now: a service that cannot be reached, or whose
/// handshake fails on this side, is an error here rather than at the first
/// call. (A server that refuses this side's certificate says so at the
/// first call: in TLS 1.3 it judges it after the client has finished.)
pub async fn channel_now(config: Arc<ClientConfig>, address: SocketAddr, service: &str) -> Result<Channel, tonic::transport::Error> {
    let (endpoint, connector) = endpoint_to(config, address, service, None);
    endpoint.connect_with_connector(connector).await
}

/// The connector of a channel: it dials `address` and verifies the
/// service's own name ([`connect`]).
#[derive(Clone)]
struct Dial {
    config: Arc<ClientConfig>,
    address: SocketAddr,
    service: Arc<str>,
}

impl tower::Service<tonic::codegen::http::Uri> for Dial {
    type Response = hyper_util::rt::TokioIo<tokio_rustls::client::TlsStream<TcpStream>>;
    type Error = io::Error;
    type Future = Pin<Box<dyn std::future::Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: tonic::codegen::http::Uri) -> Self::Future {
        let (config, address, service) = (self.config.clone(), self.address, self.service.clone());
        Box::pin(async move { connect(config, address, &service).await.map(hyper_util::rt::TokioIo::new) })
    }
}

/// The endpoint that names `service`, and its connector.
fn endpoint_to(config: Arc<ClientConfig>, address: SocketAddr, service: &str, request_within: Option<Duration>) -> (Endpoint, Dial) {
    let mut endpoint = Endpoint::from_shared(format!("http://{}", name_of(service))).expect("a service's URI");
    if let Some(within) = request_within {
        endpoint = endpoint.timeout(within);
    }
    (endpoint, Dial { config, address, service: Arc::from(service) })
}

/// A channel to the trust service at `address`, whose own name is verified
/// under the machine's CA read from `ca` ([`CA_PATH`]). It shows no
/// certificate: the trust service asks for none, and its minting asks for a
/// token ([`with_token`]).
pub fn trust_channel(ca: &Path, address: SocketAddr, request_within: Option<Duration>) -> Result<Channel, TlsError> {
    let config = client_config(&Authority::from_file(ca)?, None, ALPN_H2)?;
    Ok(channel(config, address, TRUST_SERVICE, request_within))
}

/// How much of an answer [`http_get`] reads: its callers want the status,
/// and PID 1 is one of them.
const ANSWER_MAX: u64 = 8 * 1024;

/// One plain HTTP request over a verified link (the database's health and
/// its refusal without its key): the status code and the body, as much of
/// it as stands in the answer's first [`ANSWER_MAX`] bytes.
pub async fn http_get(config: Arc<ClientConfig>, address: SocketAddr, service: &str, path: &str, headers: &[(&str, &str)]) -> io::Result<(u16, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = connect(config, address, service).await?;
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", name_of(service));
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    stream.take(ANSWER_MAX).read_to_end(&mut answer).await.or_else(|e| if answer.is_empty() { Err(e) } else { Ok(0) })?;
    let text = String::from_utf8_lossy(&answer).into_owned();
    let code = text.lines().next().and_then(|line| line.split_whitespace().nth(1)).and_then(|code| code.parse().ok());
    let code = code.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no status line"))?;
    let body = text.split_once("\r\n\r\n").map(|(_, body)| body.to_string()).unwrap_or_default();
    Ok((code, body))
}

/// Where a service asks the trust service for its own certificate: the
/// copy of the machine's CA certificate, the trust service's address, and
/// the directory of the services' tokens, as embrad writes them.
#[derive(Clone, Debug)]
pub struct Trust {
    pub ca: PathBuf,
    pub address: SocketAddr,
    pub tokens: PathBuf,
}

impl Trust {
    /// The OS's: `CA_PATH`, `TRUST_ADDRESS`, `TOKENS_DIR`.
    pub fn os() -> Trust {
        Trust { ca: PathBuf::from(CA_PATH), address: TRUST_ADDRESS, tokens: PathBuf::from(TOKENS_DIR) }
    }

    /// The machine's CA, as this service verifies the others under it.
    pub fn authority(&self) -> Result<Authority, TlsError> {
        Authority::from_file(&self.ca)
    }
}

/// This service's own certificate on loopback, for `role`, which the trust
/// service mints for the holder of its token: asked again while the trust
/// service does not answer (ten times at most, half a second apart and
/// longer each time, five seconds at most); a refusal is said at once.
pub async fn own_identity(trust: &Trust, service: &str, role: CertRole) -> Result<Identity, TlsError> {
    own_identity_within(trust, service, role, 10, Duration::from_millis(500)).await
}

/// [`own_identity`] asked `attempts` times at most, the first wait `first`.
async fn own_identity_within(trust: &Trust, service: &str, role: CertRole, attempts: u32, first: Duration) -> Result<Identity, TlsError> {
    let token = read_token(&token_path(&trust.tokens, service)).ok_or_else(|| error(format!("{service}'s token for the trust service could not be read in {}", trust.tokens.display())))?;
    let mut client = crate::proto::trust::trust_service_client::TrustServiceClient::new(trust_channel(&trust.ca, trust.address, Some(Duration::from_secs(30)))?);
    let mut delay = first;
    let mut last = String::new();
    for _ in 0..attempts {
        match client.generate_certificate(with_token(loopback_request(service, role), &token)).await {
            Ok(minted) => {
                let minted = minted.into_inner();
                return Identity::from_pem(&minted.cert_pem, &minted.key_pem);
            }
            Err(status) if status.code() == tonic::Code::Unavailable => {
                last = status.message().to_string();
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
            Err(status) => return Err(error(format!("the trust service minted no certificate for {service}: {}", status.message()))),
        }
    }
    Err(error(format!("the trust service did not answer {service}: {last}")))
}

/// A service's token file in `dir`.
pub fn token_path(dir: &Path, service: &str) -> PathBuf {
    dir.join(format!("{service}.token"))
}

/// The longest file that can hold a token and nothing else.
const TOKEN_FILE_MAX: u64 = 64;

/// The token in a token file: its one line of lower-case hexadecimal;
/// `None` without a file, with an empty or a cut one, and with a longer one,
/// of which no more than its start is read.
pub fn read_token(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(TOKEN_FILE_MAX + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > TOKEN_FILE_MAX {
        return None;
    }
    let token = text.trim();
    (token.len() == 32 && token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then(|| token.to_string())
}

/// Whether two tokens are the same, in a time that does not depend on where
/// they differ.
pub fn same_token(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut differ = 0u8;
    for (x, y) in a.iter().zip(b) {
        differ |= std::hint::black_box(x ^ y);
    }
    differ == 0
}

/// A request that carries a service's token, in its metadata
/// (`authorization: Bearer <token>`, marked sensitive) and never in a field
/// a log could print.
pub fn with_token<T>(message: T, token: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    if let Ok(mut value) = tonic::metadata::MetadataValue::try_from(format!("Bearer {token}")) {
        value.set_sensitive(true);
        request.metadata_mut().insert("authorization", value);
    }
    request
}

/// The token a request carries, as [`with_token`] puts it.
pub fn token_of<T>(request: &tonic::Request<T>) -> Option<&str> {
    request.metadata().get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")
}

/// The request for a service's certificate on loopback: its own name under
/// `localhost`, no address, and the role.
pub fn loopback_request(service: &str, role: CertRole) -> GenerateCertRequest {
    GenerateCertRequest { common_name: service.to_string(), san_dns: vec![name_of(service)], san_ip: Vec::new(), role: role as i32 }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    //! A CA of a test's own, which issues the services' certificates as the
    //! trust service does, and a stand-in trust service that mints them over
    //! TLS for a service's token.

    use super::*;
    use crate::proto::common::{HealthCheckRequest, HealthCheckResponse, HealthStatus};
    use crate::proto::trust::trust_service_server::{TrustService, TrustServiceServer};
    use crate::proto::trust::{GenerateCertResponse, GetCaRequest, GetCaResponse, GetSealedSoulRequest, GetSealedSoulResponse, GetSoulStatusRequest, GetSoulStatusResponse, SoulStanding, VerifySoulRequest, VerifySoulResponse};

    pub struct TestCa {
        cert: rcgen::Certificate,
        key: rcgen::KeyPair,
        pub pem: String,
    }

    /// What a certificate is for.
    #[derive(Clone, Copy, Debug)]
    pub enum Usage {
        Server,
        Client,
        Both,
    }

    impl TestCa {
        /// A CA limited to `localhost` and its names, as the machine's is,
        /// with the loopback addresses.
        pub fn new() -> Self {
            let key = rcgen::KeyPair::generate().expect("a CA key");
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("the CA's params");
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params.distinguished_name.push(rcgen::DnType::CommonName, "embraOS Root CA");
            params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::CrlSign];
            params.name_constraints = Some(rcgen::NameConstraints {
                permitted_subtrees: vec![rcgen::GeneralSubtree::DnsName("localhost".into()), rcgen::GeneralSubtree::IpAddress(rcgen::CidrSubnet::V4([127, 0, 0, 0], [255, 0, 0, 0]))],
                excluded_subtrees: Vec::new(),
            });
            let cert = params.self_signed(&key).expect("the CA");
            let pem = cert.pem();
            Self { cert, key, pem }
        }

        pub fn authority(&self) -> Authority {
            Authority::from_pem(self.pem.as_bytes()).expect("the test CA")
        }

        /// A certificate for these DNS names and addresses, valid from
        /// `from` to `until` (years), for `usage`.
        pub fn issue(&self, dns: &[&str], ips: &[std::net::IpAddr], usage: Usage, from: i32, until: i32) -> Identity {
            let (cert, key) = self.issue_pem(dns, ips, usage, from, until);
            Identity::from_pem(cert.as_bytes(), key.as_bytes()).expect("its identity")
        }

        /// The same, as the certificate's PEM and its key's.
        pub fn issue_pem(&self, dns: &[&str], ips: &[std::net::IpAddr], usage: Usage, from: i32, until: i32) -> (String, String) {
            let key = rcgen::KeyPair::generate().expect("a key");
            let mut params = rcgen::CertificateParams::new(dns.iter().map(|d| d.to_string()).collect::<Vec<_>>()).expect("the params");
            params.subject_alt_names.extend(ips.iter().map(|ip| rcgen::SanType::IpAddress(*ip)));
            params.distinguished_name.push(rcgen::DnType::CommonName, dns.first().copied().unwrap_or("leaf"));
            params.not_before = rcgen::date_time_ymd(from, 1, 1);
            params.not_after = rcgen::date_time_ymd(until, 12, 31);
            params.extended_key_usages = match usage {
                Usage::Server => vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth],
                Usage::Client => vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth],
                Usage::Both => vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth, rcgen::ExtendedKeyUsagePurpose::ClientAuth],
            };
            let cert = params.signed_by(&key, &self.cert, &self.key).expect("the certificate");
            (cert.pem(), key.serialize_pem())
        }

        /// A service's own certificate: its name under `localhost`, from
        /// 1970 to 9999, as the trust service issues one.
        pub fn service(&self, service: &str, usage: Usage) -> Identity {
            self.issue(&[&name_of(service)], &[], usage, 1970, 9999)
        }
    }

    impl Default for TestCa {
        fn default() -> Self {
            Self::new()
        }
    }

    /// A database of a test's own on loopback: it serves HTTPS under
    /// `name` with a certificate of `ca` (the database's own name, or
    /// another for a test of a wrong one), and answers each request with
    /// `answer(path, key)`, `key` the bearer it carried, closing the
    /// connection after it; an answer of the 3xx codes sends the client to
    /// `/moved`. Every request's path and key are kept.
    pub struct StandInDatabase {
        pub address: SocketAddr,
        pub seen: Arc<std::sync::Mutex<Vec<Request>>>,
    }

    /// A request to a [`StandInDatabase`]: its path, and the key it carried.
    pub type Request = (String, Option<String>);

    /// A request as a stand-in may answer it: with its method.
    pub struct Asked {
        pub method: String,
        pub path: String,
        pub key: Option<String>,
    }

    impl StandInDatabase {
        pub async fn start(ca: &TestCa, name: &str, answer: impl Fn(&str, Option<&str>) -> (u16, String) + Send + Sync + 'static) -> StandInDatabase {
            Self::start_asked(ca, name, move |asked| answer(&asked.path, asked.key.as_deref())).await
        }

        /// The same, with an answer that depends on the request's method.
        pub async fn start_asked(ca: &TestCa, name: &str, answer: impl Fn(&Asked) -> (u16, String) + Send + Sync + 'static) -> StandInDatabase {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio_stream::StreamExt;
            let identity = ca.issue(&[name], &[], Usage::Server, 1970, 9999);
            let config = server_config(&ca.authority(), &identity, &Callers::Anyone, ALPN_HTTP11).expect("the stand-in's TLS");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port of its own");
            let address = listener.local_addr().expect("its address");
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (answer, kept) = (Arc::new(answer), seen.clone());
            let mut connections = incoming(listener, config, Callers::Anyone);
            tokio::spawn(async move {
                while let Some(Ok(mut connection)) = connections.next().await {
                    let (answer, kept) = (answer.clone(), kept.clone());
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
                            if connection.read(&mut byte).await.unwrap_or(0) == 0 {
                                return;
                            }
                            head.push(byte[0]);
                        }
                        let head = String::from_utf8_lossy(&head).into_owned();
                        let mut words = head.split_whitespace().map(str::to_string);
                        let (method, path) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
                        let key = head.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim().eq_ignore_ascii_case("authorization").then(|| value.trim().strip_prefix("Bearer ").map(str::to_string)).flatten()
                        });
                        kept.lock().unwrap().push((path.clone(), key.clone()));
                        let (code, body) = answer(&Asked { method, path, key });
                        let moved = if (300..400).contains(&code) { "location: /moved\r\n" } else { "" };
                        let reply = format!("HTTP/1.1 {code} Answer\r\ncontent-type: application/json\r\n{moved}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                        let _ = connection.write_all(reply.as_bytes()).await;
                        let _ = connection.shutdown().await;
                    });
                }
            });
            StandInDatabase { address, seen }
        }

        /// The requests so far: each path and the key it carried.
        pub fn seen(&self) -> Vec<Request> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// A service of a test's own on loopback, under `service`'s name with a
    /// certificate of `ca`, that takes the callers `callers` takes: gRPC's
    /// trust service as a plain shape, whose `HealthCheck` answers the
    /// calling service's name in `details["caller"]` ("nobody" for a caller
    /// without a certificate).
    pub async fn stand_in_service(ca: &TestCa, service: &str, callers: Callers) -> SocketAddr {
        struct Echo;
        #[tonic::async_trait]
        impl TrustService for Echo {
            async fn verify_soul(&self, _: tonic::Request<VerifySoulRequest>) -> Result<tonic::Response<VerifySoulResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_soul_status(&self, _: tonic::Request<GetSoulStatusRequest>) -> Result<tonic::Response<GetSoulStatusResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_sealed_soul(&self, _: tonic::Request<GetSealedSoulRequest>) -> Result<tonic::Response<GetSealedSoulResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn generate_certificate(&self, _: tonic::Request<GenerateCertRequest>) -> Result<tonic::Response<GenerateCertResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_ca_certificate(&self, _: tonic::Request<GetCaRequest>) -> Result<tonic::Response<GetCaResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn health_check(&self, request: tonic::Request<HealthCheckRequest>) -> Result<tonic::Response<HealthCheckResponse>, tonic::Status> {
                let caller = Caller::of(&request).and_then(|caller| caller.service.clone()).unwrap_or_else(|| "nobody".to_string());
                Ok(tonic::Response::new(HealthCheckResponse { details: [("caller".to_string(), caller)].into(), ..Default::default() }))
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port of its own");
        let address = listener.local_addr().expect("its address");
        let connections = serving(listener, &ca.authority(), &ca.service(service, Usage::Server), callers).expect("the stand-in's TLS");
        tokio::spawn(tonic::transport::Server::builder().add_service(TrustServiceServer::new(Echo)).serve_with_incoming(connections));
        address
    }

    /// Who a channel reaches a [`stand_in_service`] as: the service's name
    /// its certificate showed, "nobody" without one; an error where the
    /// handshake or the call failed.
    pub async fn caller_through(channel: Channel) -> Result<String, tonic::Status> {
        let mut client = crate::proto::trust::trust_service_client::TrustServiceClient::new(channel);
        let details = client.health_check(HealthCheckRequest {}).await?.into_inner().details;
        Ok(details.get("caller").cloned().unwrap_or_default())
    }

    /// What a request for a certificate asked a [`StandInTrust`], and with
    /// which token.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct TrustAsked {
        pub service: String,
        pub role: CertRole,
        pub dns: Vec<String>,
        pub ips: Vec<String>,
        pub token: Option<String>,
    }

    /// A trust service of a test's own on loopback: it serves over TLS
    /// under the trust service's name with a certificate of its CA, answers
    /// its CA's certificate and its health to anyone, and mints a
    /// certificate of its CA for a request that carries its service's token
    /// (the service's name under `localhost` on loopback, `localhost` for a
    /// certificate a browser or another machine verifies), refusing any
    /// other. Every request for a certificate is kept ([`TrustAsked`]).
    pub struct StandInTrust {
        pub address: SocketAddr,
        /// The CA's certificate in a file, as embrad copies it.
        pub ca_file: PathBuf,
        pub ca_pem: String,
        /// Its CA, for a service of the test's that serves under it.
        pub ca: Arc<TestCa>,
        pub asked: Arc<std::sync::Mutex<Vec<TrustAsked>>>,
        /// What it answers for the sealed soul: none sealed, until a test
        /// says otherwise ([`StandInTrust::says_of_the_soul`]).
        pub soul: Arc<std::sync::Mutex<GetSealedSoulResponse>>,
    }

    struct StandIn {
        ca: Arc<TestCa>,
        tokens: Vec<(String, String)>,
        asked: Arc<std::sync::Mutex<Vec<TrustAsked>>>,
        soul: Arc<std::sync::Mutex<GetSealedSoulResponse>>,
    }

    #[tonic::async_trait]
    impl TrustService for StandIn {
        async fn verify_soul(&self, _: tonic::Request<VerifySoulRequest>) -> Result<tonic::Response<VerifySoulResponse>, tonic::Status> {
            Ok(tonic::Response::new(VerifySoulResponse { valid: true, ..Default::default() }))
        }

        async fn get_soul_status(&self, _: tonic::Request<GetSoulStatusRequest>) -> Result<tonic::Response<GetSoulStatusResponse>, tonic::Status> {
            Ok(tonic::Response::new(GetSoulStatusResponse::default()))
        }

        async fn get_sealed_soul(&self, request: tonic::Request<GetSealedSoulRequest>) -> Result<tonic::Response<GetSealedSoulResponse>, tonic::Status> {
            // As the trust service does: the list, then the service's token.
            let service = request.get_ref().service.clone();
            if !SOUL_READERS.contains(&service.as_str()) {
                return Err(tonic::Status::permission_denied(format!("{service:?} is no service the sealed soul is handed to")));
            }
            let held = self.tokens.iter().find(|(name, _)| *name == service).map(|(_, token)| token.clone());
            if !matches!((held, token_of(&request)), (Some(held), Some(shown)) if same_token(&held, shown)) {
                return Err(tonic::Status::unauthenticated(format!("the sealed soul is handed to the holder of {service}'s token alone")));
            }
            Ok(tonic::Response::new(self.soul.lock().unwrap().clone()))
        }

        async fn generate_certificate(&self, request: tonic::Request<GenerateCertRequest>) -> Result<tonic::Response<GenerateCertResponse>, tonic::Status> {
            let token = token_of(&request).map(str::to_string);
            let req = request.into_inner();
            self.asked.lock().unwrap().push(TrustAsked { service: req.common_name.clone(), role: req.role(), dns: req.san_dns.clone(), ips: req.san_ip.clone(), token: token.clone() });
            let held = self.tokens.iter().find(|(service, _)| *service == req.common_name).map(|(_, token)| token.clone());
            if !matches!((held, &token), (Some(held), Some(shown)) if same_token(&held, shown)) {
                return Err(tonic::Status::unauthenticated(format!("a certificate for {} is minted for the holder of its token alone", req.common_name)));
            }
            let usage = match req.role() {
                CertRole::Server => Usage::Server,
                CertRole::Client => Usage::Client,
                CertRole::Peer | CertRole::Unspecified => Usage::Both,
            };
            let names = match (req.san_dns.is_empty(), reach_of(&req.common_name, req.role())) {
                (false, _) => req.san_dns.clone(),
                (true, Some(Reach::Loopback)) => vec![name_of(&req.common_name)],
                (true, Some(Reach::Links)) => vec![LINK_NAME.to_string()],
                (true, _) => vec!["localhost".to_string()],
            };
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let (cert, key) = self.ca.issue_pem(&names, &[], usage, 1970, 9999);
            Ok(tonic::Response::new(GenerateCertResponse { cert_pem: cert.into_bytes(), key_pem: key.into_bytes(), expires_at: "253402300799".to_string(), ..Default::default() }))
        }

        async fn get_ca_certificate(&self, _: tonic::Request<GetCaRequest>) -> Result<tonic::Response<GetCaResponse>, tonic::Status> {
            Ok(tonic::Response::new(GetCaResponse { ca_cert_pem: self.ca.pem.clone().into_bytes() }))
        }

        async fn health_check(&self, _: tonic::Request<HealthCheckRequest>) -> Result<tonic::Response<HealthCheckResponse>, tonic::Status> {
            Ok(tonic::Response::new(HealthCheckResponse { status: HealthStatus::Healthy as i32, service_name: TRUST_SERVICE.to_string(), ..Default::default() }))
        }
    }

    impl StandInTrust {
        /// Started on a port of its own, with `tokens` (a service, its
        /// token) and the CA's certificate written into `dir`.
        pub async fn start(ca: TestCa, dir: &Path, tokens: &[(&str, &str)]) -> StandInTrust {
            let ca = Arc::new(ca);
            let ca_file = dir.join(CA_FILE);
            std::fs::write(&ca_file, &ca.pem).expect("the CA's certificate in the test's directory");
            let config = server_config(&ca.authority(), &ca.service(TRUST_SERVICE, Usage::Server), &Callers::Anyone, ALPN_H2).expect("the stand-in's TLS");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port of its own");
            let address = listener.local_addr().expect("its address");
            let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
            let soul = Arc::new(std::sync::Mutex::new(GetSealedSoulResponse { standing: SoulStanding::None as i32, ..Default::default() }));
            let service = StandIn { ca: ca.clone(), tokens: tokens.iter().map(|(service, token)| (service.to_string(), token.to_string())).collect(), asked: asked.clone(), soul: soul.clone() };
            tokio::spawn(tonic::transport::Server::builder().add_service(TrustServiceServer::new(service)).serve_with_incoming(incoming(listener, config, Callers::Anyone)));
            StandInTrust { address, ca_file, ca_pem: ca.pem.clone(), ca, asked, soul }
        }

        /// What it answers for the sealed soul from here on.
        pub fn says_of_the_soul(&self, answer: GetSealedSoulResponse) {
            *self.soul.lock().unwrap() = answer;
        }

        /// What was asked so far.
        pub fn asked(&self) -> Vec<TrustAsked> {
            self.asked.lock().unwrap().clone()
        }

        /// Where a service of the test asks it, with the tokens in `tokens`.
        pub fn trust(&self, tokens: &Path) -> Trust {
            Trust { ca: self.ca_file.clone(), address: self.address, tokens: tokens.to_path_buf() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{TestCa, Usage};
    use super::*;
    use crate::proto::common::{HealthCheckRequest, HealthCheckResponse};
    use crate::proto::trust::trust_service_client::TrustServiceClient;
    use crate::proto::trust::trust_service_server::{TrustService, TrustServiceServer};
    use crate::proto::trust::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A client lets an idle connection to a database go before the database
    /// closes one on which nobody was let in.
    #[cfg(feature = "database-client")]
    #[test]
    fn a_databases_client_lets_an_idle_connection_go_before_the_database_does() {
        let read = |path: &str| std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap();
        let callers = read("../wardsondb/src/server/callers.rs");
        let (_, kept) = callers.split_once("pub const KEYLESS_FOR: Duration = Duration::from_secs(").expect("the database's bound");
        let kept: u64 = kept.split(')').next().unwrap().parse().unwrap();
        assert!(DATABASE_IDLE.as_secs() < kept, "{DATABASE_IDLE:?} against {kept} s");
        let own = read("src/tls.rs");
        assert_eq!(own.matches(concat!(".pool_idle", "_timeout(DATABASE_IDLE)")).count(), 1);
    }

    async fn listener() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    /// A server of `service` that takes `callers`, answering each
    /// connection's first bytes with its caller's service: what a handshake
    /// let through, and as whom.
    async fn serve(ca: &TestCa, identity: &Identity, callers: Callers) -> SocketAddr {
        let (listener, address) = listener().await;
        let config = server_config(&ca.authority(), identity, &callers, ALPN_HTTP11).unwrap();
        let mut accepted = incoming(listener, config, callers);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            use tokio_stream::StreamExt;
            while let Some(Ok(mut connection)) = accepted.next().await {
                let caller = connection.caller().service.clone().unwrap_or_else(|| "nobody".into());
                let _ = connection.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{caller}", caller.len()).as_bytes()).await;
                let _ = connection.shutdown().await;
            }
        });
        address
    }

    async fn ask(ca: &TestCa, identity: Option<&Identity>, address: SocketAddr, service: &str) -> io::Result<(u16, String)> {
        let config = client_config(&ca.authority(), identity, ALPN_HTTP11).unwrap();
        http_get(config, address, service, "/", &[]).await
    }

    /// Who asks for a status keeps a few kibibytes of the answer, however
    /// long a service makes it: PID 1 asks, and holds what it reads.
    #[tokio::test]
    async fn an_answer_that_does_not_end_is_read_no_further_than_its_first_part() {
        let ca = TestCa::new();
        let long = test_support::StandInDatabase::start(&ca, "wardsondb.localhost", |_, _| (200, "x".repeat(1 << 20))).await;
        let (code, body) = ask(&ca, None, long.address, "wardsondb").await.unwrap();
        assert_eq!(code, 200);
        assert!(body.len() as u64 <= ANSWER_MAX, "{} bytes", body.len());
    }

    /// A client reaches a service by the service's name under `localhost`
    /// and by no other: not another service's, and not `localhost` or an
    /// address, which a certificate for the machine's own names carries.
    #[tokio::test]
    async fn a_service_is_reached_by_its_name_under_localhost_and_by_no_other_name() {
        let ca = TestCa::new();
        let brain = serve(&ca, &ca.service("embra-brain", Usage::Both), Callers::Anyone).await;
        assert_eq!(ask(&ca, None, brain, "embra-brain").await.unwrap().0, 200);
        assert!(ask(&ca, None, brain, "embra-apid").await.is_err(), "another service's name");
        let localhost = ca.issue(&["localhost"], &["127.0.0.1".parse().unwrap()], Usage::Both, 2026, 2027);
        let squatter = serve(&ca, &localhost, Callers::Anyone).await;
        assert!(ask(&ca, None, squatter, "embra-brain").await.is_err(), "a certificate for localhost and its address is no service's");
        let elsewhere = TestCa::new();
        let stranger = serve(&elsewhere, &elsewhere.service("embra-brain", Usage::Server), Callers::Anyone).await;
        assert!(ask(&ca, None, stranger, "embra-brain").await.is_err(), "another CA's");
    }

    /// A listener that takes a caller without a certificate beside its
    /// listed ones (the swarm service's loopback port, for embrad's look at
    /// its health) keeps few such callers at once and none for long: a
    /// connection is all that is asked of one, and a program that made many
    /// and said nothing held the service's descriptors. One more takes the
    /// place of the oldest, so those that say nothing keep nobody out. A
    /// caller that shows a listed certificate is bounded by neither. The
    /// trust service's listener asks nobody for one, and keeps its callers
    /// in the same way.
    #[tokio::test]
    async fn callers_without_a_certificate_are_kept_a_few_at_a_time_and_not_for_long() {
        let ca = TestCa::new();
        let nameless = client_config(&ca.authority(), None, ALPN_H2).unwrap();
        let named = client_config(&ca.authority(), Some(&ca.service("embra-brain", Usage::Client)), ALPN_H2).unwrap();
        for callers in [Callers::OneOfOrNone(vec!["embra-brain".to_string()]), Callers::Anyone] {
            let (address, served) = kept(&ca, callers.clone(), Bounds { handshakes: 32, nameless: 2, nameless_for: Duration::from_secs(600) }).await;
            let ask = || async { connect(nameless.clone(), address, "embra-swarmd").await.unwrap() };
            let (mut first, mut second, mut third) = (ask().await, ask().await, ask().await);
            assert!(closed(&mut first).await, "a third takes the place of the first");
            assert!(up(&mut second).await && up(&mut third).await, "the two that are left are there");
            // The place of one that left is free: a fourth takes nobody's.
            drop(third);
            tokio::time::timeout(Duration::from_secs(60), async {
                while served.load(Ordering::SeqCst) > 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the service sees that the third left");
            let mut fourth = ask().await;
            assert!(up(&mut second).await && up(&mut fourth).await, "a place that was given back is taken first");
            if matches!(callers, Callers::OneOfOrNone(_)) {
                let mut brain = [connect(named.clone(), address, "embra-swarmd").await.unwrap(), connect(named.clone(), address, "embra-swarmd").await.unwrap(), connect(named.clone(), address, "embra-swarmd").await.unwrap()];
                assert!(up(&mut brain[0]).await && up(&mut second).await && up(&mut fourth).await, "a listed caller takes no place of theirs and has no such bound");
            }

            let (address, _) = kept(&ca, callers, Bounds { handshakes: 32, nameless: 2, nameless_for: Duration::from_millis(300) }).await;
            let mut alone = connect(nameless.clone(), address, "embra-swarmd").await.unwrap();
            assert!(closed(&mut alone).await, "one alone is closed when its time is over");
        }
        // The OS's own figures leave the longest request to the trust
        // service its time.
        let os = Bounds::of(&Callers::Anyone);
        assert!(os.nameless_for >= Duration::from_secs(90) && os.nameless >= 32, "{os:?}");
    }

    type Stream = tokio_rustls::client::TlsStream<TcpStream>;

    /// Whether the service closed the connection; the wait ends when it
    /// does, and its deadline is only for a run that would never end.
    async fn closed(stream: &mut Stream) -> bool {
        use tokio::io::AsyncReadExt;
        let mut byte = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(60), stream.read(&mut byte)).await.is_ok_and(|read| read.unwrap_or(0) == 0)
    }

    /// Whether it is still there a moment later.
    async fn up(stream: &mut Stream) -> bool {
        use tokio::io::AsyncReadExt;
        let mut byte = [0u8; 1];
        tokio::time::timeout(Duration::from_millis(100), stream.read(&mut byte)).await.is_err()
    }

    /// A service under these bounds that reads each connection it is handed
    /// until it ends, and how many of them it reads.
    async fn kept(ca: &TestCa, callers: Callers, bounds: Bounds) -> (SocketAddr, Arc<AtomicUsize>) {
        use tokio::io::AsyncReadExt;
        use tokio_stream::StreamExt;
        let config = server_config(&ca.authority(), &ca.service("embra-swarmd", Usage::Server), &callers, ALPN_H2).unwrap();
        let (listener, address) = listener().await;
        let mut connections = incoming_within(listener, config, callers, bounds);
        let served = Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        tokio::spawn(async move {
            while let Some(Ok(mut connection)) = connections.next().await {
                let count = count.clone();
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut bytes = [0u8; 64];
                    while connection.read(&mut bytes).await.is_ok_and(|count| count > 0) {}
                    drop(connection);
                    count.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        (address, served)
    }

    /// A caller without a certificate is kept no longer where the service
    /// waits for it to take what it was sent. A gRPC connection that is
    /// closing, or owes the answer to a ping, reads nothing more while its
    /// socket is full: it only asks whether it can be flushed.
    #[tokio::test]
    async fn a_caller_that_takes_nothing_is_kept_no_longer_than_another() {
        use tokio::io::AsyncWriteExt;
        use tokio_stream::StreamExt;
        let ca = TestCa::new();
        let (listener, address) = listener().await;
        let config = server_config(&ca.authority(), &ca.service("embra-trustd", Usage::Server), &Callers::Anyone, ALPN_H2).unwrap();
        let bounds = Bounds { handshakes: 4, nameless: 4, nameless_for: Duration::from_secs(1) };
        let mut callers = incoming_within(listener, config, Callers::Anyone, bounds);
        for closes in [false, true] {
            let nameless = client_config(&ca.authority(), None, ALPN_H2).unwrap();
            let (_takes_nothing, taken) = tokio::join!(connect(nameless, address, "embra-trustd"), callers.next());
            let mut taken = taken.unwrap().unwrap();
            while let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(50), taken.write(&[7u8; 65_536])).await {}
            let ended = async { if closes { taken.shutdown().await } else { taken.flush().await } };
            let ended = tokio::time::timeout(Duration::from_secs(60), ended).await.expect("its time is over");
            assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut, "closes: {closes}");
        }
    }

    /// Callers that connect and say nothing take every place a listener has
    /// for handshakes, and one that speaks is taken all the same, at once
    /// and before any of them has had its time: the oldest makes room. It
    /// was closed at once before, so a program that kept enough silent
    /// connections kept every service away.
    #[tokio::test]
    async fn a_caller_beside_silent_ones_is_taken_at_once() {
        use tokio::io::AsyncReadExt;
        let ca = TestCa::new();
        let (address, _) = kept(&ca, Callers::Anyone, Bounds { handshakes: 2, nameless: 8, nameless_for: Duration::from_secs(600) }).await;
        let mut silent = [TcpStream::connect(address).await.unwrap(), TcpStream::connect(address).await.unwrap()];
        let caller = client_config(&ca.authority(), None, ALPN_H2).unwrap();
        let mut taken = connect(caller, address, "embra-swarmd").await.expect("it is taken");
        let mut byte = [0u8; 1];
        assert_eq!(silent[0].read(&mut byte).await.unwrap_or(0), 0, "the oldest is let go");
        assert!(tokio::time::timeout(Duration::from_millis(100), silent[1].read(&mut byte)).await.is_err(), "and the other is there");
        assert!(up(&mut taken).await);
    }

    /// TLS 1.3 alone, and no session resumed on either side: a client that
    /// would resume is not let by the server, and a server that would let it
    /// is not asked by the client.
    #[tokio::test]
    async fn the_handshake_is_tls_13_and_no_session_is_resumed_on_either_side() {
        let ca = TestCa::new();
        let address = serve(&ca, &ca.service("embra-brain", Usage::Server), Callers::Anyone).await;
        let name = || ServerName::try_from(name_of("embra-brain")).unwrap();
        let roots = ca.authority().roots;
        let old = ClientConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS12]).unwrap().with_root_certificates(roots.clone()).with_no_client_auth();
        let tcp = TcpStream::connect(address).await.unwrap();
        assert!(tokio_rustls::TlsConnector::from(Arc::new(old)).connect(name(), tcp).await.is_err(), "TLS 1.2 is refused");
        // A client that would resume (rustls's default), against the server.
        let mut willing = ClientConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS13]).unwrap().with_root_certificates(roots.clone()).with_no_client_auth();
        willing.alpn_protocols = vec![ALPN_HTTP11.to_vec()];
        let willing = Arc::new(willing);
        for _ in 0..2 {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let tcp = TcpStream::connect(address).await.unwrap();
            let mut stream = tokio_rustls::TlsConnector::from(willing.clone()).connect(name(), tcp).await.unwrap();
            assert_eq!(stream.get_ref().1.handshake_kind(), Some(rustls::HandshakeKind::Full));
            stream.write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut answer = Vec::new();
            let _ = stream.read_to_end(&mut answer).await;
        }
        // The client of the module, against a server that would let it resume.
        let identity = ca.service("embra-brain", Usage::Server);
        let mut letting = ServerConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS13]).unwrap().with_no_client_auth().with_single_cert(identity.chain.clone(), identity.key()).unwrap();
        letting.alpn_protocols = vec![ALPN_HTTP11.to_vec()];
        let (listener, letting_at) = listener().await;
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(letting));
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((tcp, _)) = listener.accept().await {
                if let Ok(mut stream) = acceptor.accept(tcp).await {
                    let mut request = [0u8; 256];
                    let _ = stream.read(&mut request).await;
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
                    let _ = stream.shutdown().await;
                }
            }
        });
        let ours = client_config(&ca.authority(), None, ALPN_HTTP11).unwrap();
        for _ in 0..2 {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = connect(ours.clone(), letting_at, "embra-brain").await.unwrap();
            assert_eq!(stream.get_ref().1.handshake_kind(), Some(rustls::HandshakeKind::Full));
            stream.write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut answer = Vec::new();
            let _ = stream.read_to_end(&mut answer).await;
        }
    }

    /// A link on which the server did not take the protocol asked for is no
    /// link: one whose list has no protocol the client offered refuses the
    /// handshake itself, and one that names none at all is refused here.
    #[tokio::test]
    async fn a_server_that_does_not_take_the_protocol_asked_for_is_refused() {
        let ca = TestCa::new();
        let address = serve(&ca, &ca.service("embra-brain", Usage::Server), Callers::Anyone).await;
        let h2 = client_config(&ca.authority(), None, ALPN_H2).unwrap();
        assert!(connect(h2.clone(), address, "embra-brain").await.is_err(), "the server speaks HTTP/1.1 alone");
        let identity = ca.service("embra-brain", Usage::Server);
        let silent = ServerConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS13]).unwrap().with_no_client_auth().with_single_cert(identity.chain.clone(), identity.key()).unwrap();
        let (listener, silent_at) = listener().await;
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(silent));
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(tcp).await {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        drop(stream);
                    }
                });
            }
        });
        let refused = connect(h2, silent_at, "embra-brain").await.unwrap_err();
        assert!(refused.to_string().contains("did not take the protocol asked for"), "{refused}");
    }

    /// A server with a list takes a client certificate of a service on it
    /// in the handshake and refuses any other, and one with none: nothing
    /// reaches the service of a caller it refused.
    #[tokio::test]
    async fn a_caller_on_the_list_is_taken_and_any_other_is_refused_in_the_handshake() {
        let ca = TestCa::new();
        let apid = serve(&ca, &ca.service("embra-apid", Usage::Both), Callers::Only(vec!["embra-web".into(), "embra-console".into()])).await;
        let web = ca.service("embra-web", Usage::Client);
        assert_eq!(ask(&ca, Some(&web), apid, "embra-apid").await.unwrap(), (200, "embra-web".into()));
        assert_eq!(ask(&ca, Some(&ca.service("embra-console", Usage::Client)), apid, "embra-apid").await.unwrap(), (200, "embra-console".into()));
        assert!(ask(&ca, Some(&ca.service("embra-brain", Usage::Both)), apid, "embra-apid").await.is_err(), "a service not on the list");
        assert!(ask(&ca, None, apid, "embra-apid").await.is_err(), "no certificate");
        assert!(ask(&ca, Some(&ca.service("embra-web", Usage::Server)), apid, "embra-apid").await.is_err(), "a certificate that is no client's");
        let elsewhere = TestCa::new();
        assert!(ask(&ca, Some(&elsewhere.service("embra-web", Usage::Client)), apid, "embra-apid").await.is_err(), "another CA's");
        // A list that takes a caller without a certificate too.
        let swarm = serve(&ca, &ca.service("embra-swarmd", Usage::Server), Callers::OneOfOrNone(vec!["embra-brain".into()])).await;
        assert_eq!(ask(&ca, None, swarm, "embra-swarmd").await.unwrap(), (200, "nobody".into()));
        assert_eq!(ask(&ca, Some(&ca.service("embra-brain", Usage::Both)), swarm, "embra-swarmd").await.unwrap(), (200, "embra-brain".into()));
        assert!(ask(&ca, Some(&web), swarm, "embra-swarmd").await.is_err(), "a certificate not on the list is refused even there");
    }

    /// The swarm's link certificate (the machine's names, `localhost` and
    /// its address, both usages) passes for no service on either side.
    #[tokio::test]
    async fn the_swarm_services_link_certificate_passes_for_no_service_on_either_side() {
        let ca = TestCa::new();
        let link = ca.issue(&["localhost", "orrery"], &["127.0.0.1".parse().unwrap()], Usage::Both, 2026, 2027);
        let as_server = serve(&ca, &link, Callers::Anyone).await;
        for service in ["embra-trustd", "wardsondb", "embra-apid", "embra-brain", "embra-swarmd"] {
            assert!(ask(&ca, None, as_server, service).await.is_err(), "{service}");
        }
        let brain = serve(&ca, &ca.service("embra-brain", Usage::Both), Callers::Only(vec!["embra-apid".into()])).await;
        assert!(ask(&ca, Some(&link), brain, "embra-brain").await.is_err(), "as a caller");
        let swarm = serve(&ca, &ca.service("embra-swarmd", Usage::Server), Callers::OneOfOrNone(vec!["embra-brain".into(), "embra-web".into()])).await;
        assert!(ask(&ca, Some(&link), swarm, "embra-swarmd").await.is_err(), "nor where a caller may show none");
    }

    /// A connection that never says a word holds up no other caller.
    #[tokio::test]
    async fn a_handshake_that_stalls_holds_up_no_other_caller() {
        let ca = TestCa::new();
        let address = serve(&ca, &ca.service("embra-brain", Usage::Server), Callers::Anyone).await;
        let _silent: Vec<TcpStream> = futures_stalled(address).await;
        let answered = tokio::time::timeout(Duration::from_secs(5), ask(&ca, None, address, "embra-brain")).await;
        assert_eq!(answered.expect("answered while the others stall").unwrap().0, 200);
    }

    async fn futures_stalled(address: SocketAddr) -> Vec<TcpStream> {
        let mut held = Vec::new();
        for _ in 0..8 {
            held.push(TcpStream::connect(address).await.unwrap());
        }
        held
    }

    /// A request that is not answered ends at the bound its channel was
    /// given, and a service that never answers the handshake is given up at
    /// [`HANDSHAKE_WITHIN`].
    #[tokio::test]
    async fn a_request_ends_at_its_bound_and_a_silent_service_at_the_handshakes() {
        struct Silent;
        #[tonic::async_trait]
        impl TrustService for Silent {
            async fn verify_soul(&self, _: tonic::Request<VerifySoulRequest>) -> Result<tonic::Response<VerifySoulResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_soul_status(&self, _: tonic::Request<GetSoulStatusRequest>) -> Result<tonic::Response<GetSoulStatusResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_sealed_soul(&self, _: tonic::Request<GetSealedSoulRequest>) -> Result<tonic::Response<GetSealedSoulResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn generate_certificate(&self, _: tonic::Request<GenerateCertRequest>) -> Result<tonic::Response<GenerateCertResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_ca_certificate(&self, _: tonic::Request<GetCaRequest>) -> Result<tonic::Response<GetCaResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn health_check(&self, _: tonic::Request<HealthCheckRequest>) -> Result<tonic::Response<HealthCheckResponse>, tonic::Status> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(tonic::Response::new(HealthCheckResponse::default()))
            }
        }
        let ca = TestCa::new();
        let (silent, address) = listener().await;
        let config = server_config(&ca.authority(), &ca.service("embra-trustd", Usage::Server), &Callers::Anyone, ALPN_H2).unwrap();
        tokio::spawn(tonic::transport::Server::builder().add_service(TrustServiceServer::new(Silent)).serve_with_incoming(incoming(silent, config, Callers::Anyone)));
        let client_config = client_config(&ca.authority(), None, ALPN_H2).unwrap();
        let mut bounded = TrustServiceClient::new(channel(client_config.clone(), address, "embra-trustd", Some(Duration::from_millis(300))));
        assert!(bounded.health_check(HealthCheckRequest {}).await.is_err(), "ended at its bound, not answered");
        // A port that takes the connection and never says a word.
        let (mute, mute_at) = listener().await;
        let refused = connect(client_config, mute_at, "embra-trustd").await.expect_err("given up");
        assert_eq!(refused.kind(), io::ErrorKind::TimedOut, "{refused}");
        assert!(refused.to_string().contains("did not answer in time"), "{refused}");
        drop(mute);
    }

    /// A gRPC handler is told which service called, through tonic's
    /// connection info, over a channel that verified the server's name.
    #[tokio::test]
    async fn a_handler_is_told_which_service_called_it() {
        struct Trust;
        #[tonic::async_trait]
        impl TrustService for Trust {
            async fn verify_soul(&self, _: tonic::Request<VerifySoulRequest>) -> Result<tonic::Response<VerifySoulResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_soul_status(&self, _: tonic::Request<GetSoulStatusRequest>) -> Result<tonic::Response<GetSoulStatusResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_sealed_soul(&self, _: tonic::Request<GetSealedSoulRequest>) -> Result<tonic::Response<GetSealedSoulResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn generate_certificate(&self, _: tonic::Request<GenerateCertRequest>) -> Result<tonic::Response<GenerateCertResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn get_ca_certificate(&self, _: tonic::Request<GetCaRequest>) -> Result<tonic::Response<GetCaResponse>, tonic::Status> {
                Err(tonic::Status::unimplemented("a stand-in"))
            }
            async fn health_check(&self, request: tonic::Request<HealthCheckRequest>) -> Result<tonic::Response<HealthCheckResponse>, tonic::Status> {
                let caller = Caller::of(&request).and_then(|caller| caller.service.clone()).unwrap_or_else(|| "nobody".into());
                Ok(tonic::Response::new(HealthCheckResponse { details: [("caller".to_string(), caller)].into(), ..Default::default() }))
            }
        }
        let ca = TestCa::new();
        let (listener, address) = listener().await;
        let callers = Callers::OneOfOrNone(vec!["embra-web".into()]);
        let config = server_config(&ca.authority(), &ca.service("embra-trustd", Usage::Server), &callers, ALPN_H2).unwrap();
        let connections = incoming(listener, config, callers);
        tokio::spawn(tonic::transport::Server::builder().add_service(TrustServiceServer::new(Trust)).serve_with_incoming(connections));
        let caller_of = |identity: Option<Identity>| {
            let config = client_config(&ca.authority(), identity.as_ref(), ALPN_H2).unwrap();
            async move {
                let mut client = TrustServiceClient::new(channel(config, address, "embra-trustd", None));
                client.health_check(HealthCheckRequest {}).await.map(|r| r.into_inner().details["caller"].clone())
            }
        };
        assert_eq!(caller_of(Some(ca.service("embra-web", Usage::Client))).await.unwrap(), "embra-web");
        assert_eq!(caller_of(None).await.unwrap(), "nobody");
        let wrong_name = client_config(&ca.authority(), None, ALPN_H2).unwrap();
        let mut client = TrustServiceClient::new(channel(wrong_name, address, "embra-brain", None));
        assert!(client.health_check(HealthCheckRequest {}).await.is_err(), "a channel that names another service fails");
    }

    /// A service's certificate holds at any clock a machine can read at
    /// boot: from the epoch to the year 9998. The CA's own dates are not
    /// asked, and its limits are.
    #[test]
    fn a_clock_at_the_epoch_or_in_year_9998_changes_no_verdict() {
        let ca = TestCa::new();
        let identity = ca.service("embra-apid", Usage::Both);
        let roots = ca.authority().roots;
        let server = WebPkiServerVerifier::builder_with_provider(roots.clone(), provider()).build().unwrap();
        let client = WebPkiClientVerifier::builder_with_provider(roots, provider()).build().unwrap();
        let name = ServerName::try_from(name_of("embra-apid")).unwrap();
        let year_9998 = UnixTime::since_unix_epoch(Duration::from_secs(253_370_764_800));
        for now in [UnixTime::since_unix_epoch(Duration::from_secs(1)), UnixTime::now(), year_9998] {
            assert!(server.verify_server_cert(&identity.chain[0], &[], &name, &[], now).is_ok());
            assert!(client.verify_client_cert(&identity.chain[0], &[], now).is_ok());
        }
        // A dated certificate is still asked its dates.
        let dated = ca.issue(&[&name_of("embra-apid")], &[], Usage::Both, 2026, 2027);
        assert!(server.verify_server_cert(&dated.chain[0], &[], &name, &[], year_9998).is_err());
        // The CA's limits: a name outside `localhost` is refused.
        let outside = ca.issue(&["embra-apid.example"], &[], Usage::Both, 1970, 9999);
        let elsewhere = ServerName::try_from("embra-apid.example").unwrap();
        assert!(server.verify_server_cert(&outside.chain[0], &[], &elsewhere, &[], UnixTime::now()).is_err());
    }

    /// Every config of the module names its provider; no file of the
    /// workspace builds one from the process's default or with tonic's TLS.
    /// A file is read whole, its tests included: the look stopped at a
    /// file's first `#[cfg(test)]`, and code that stands after one (a
    /// helper kept for tests near a file's top, a module of tests in its
    /// middle) was not read (the second look, 2026-12-17). The words are
    /// put together here, so that this file holds none of them.
    #[test]
    fn no_config_is_built_without_naming_its_provider() {
        let words: Vec<String> = ["Server", "Client"].iter().flat_map(|side| [format!("{side}TlsConfig"), format!("{side}Config::builder()")]).collect();
        let named_in = |text: &str| -> Vec<String> { words.iter().filter(|word| text.contains(word.as_str())).cloned().collect() };
        // The look finds a word wherever it stands in a file.
        let after_tests = format!("fn a() {{}}\n\n#[cfg(test)]\nmod tests {{}}\n\nfn b() {{ let _ = tonic::transport::{}::new(); }}\n", words[0]);
        assert_eq!(named_in(&after_tests), [words[0].clone()]);
        assert_eq!(named_in(&format!("let config = rustls::{};", words[3])), [words[3].clone()]);
        assert!(named_in("rustls::ServerConfig::builder_with_provider(provider())").is_empty());

        let code = include_str!("tls.rs");
        let code = code.split("#[cfg(any(test, feature = \"test-support\"))]").next().unwrap();
        assert_eq!(code.matches("builder_with_provider(").count(), 6, "two configs with their two verifiers, and the two an authority is tried with");
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut found = Vec::new();
        let mut read = 0;
        for entry in std::fs::read_dir(&crates).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "wardsondb" || name == "embra-web-ui" {
                continue;
            }
            visit(&entry.path().join("src"), &mut |path, text| {
                read += 1;
                for word in named_in(text) {
                    found.push(format!("{}: {word}", path.display()));
                }
            });
        }
        assert!(found.is_empty(), "{found:#?}");
        assert!(read > 200, "the workspace's files were read: {read}");
    }

    fn visit(dir: &std::path::Path, check: &mut dyn FnMut(&std::path::Path, &str)) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, check);
            } else if path.extension().is_some_and(|e| e == "rs") && let Ok(text) = std::fs::read_to_string(&path) {
                check(&path, &text);
            }
        }
    }

    /// A token file holds one token, and anything else is none; the request
    /// for an identity carries the token in its metadata, never in a field.
    #[test]
    fn a_token_is_read_whole_and_travels_in_the_requests_metadata() {
        let dir = std::env::temp_dir().join(format!("embra-common-tokens-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = token_path(&dir, "embra-apid");
        assert_eq!(path, dir.join("embra-apid.token"));
        assert_eq!(read_token(&path), None, "no file");
        let token = "0123456789abcdef0123456789abcdef";
        // Of a file that is longer than any token no more than its start is
        // read, and that start is no token: a caller holds what it reads.
        let long = format!("{token}\n{}", " ".repeat(1 << 20));
        for (text, read) in [(format!("{token}\n"), Some(token)), (String::new(), None), (token[..20].to_string(), None), (token.to_uppercase(), None), (long, None)] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(read_token(&path).as_deref(), read);
        }
        let code = include_str!("tls.rs").split("\npub fn read_token(").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("its body");
        assert!(code.contains(".take(TOKEN_FILE_MAX + 1)"), "read with a bound: {code}");
        let request = with_token(loopback_request("embra-apid", CertRole::Client), token);
        assert_eq!(token_of(&request), Some(token));
        assert!(request.metadata().get("authorization").unwrap().is_sensitive());
        assert_eq!((request.get_ref().common_name.as_str(), request.get_ref().san_dns.clone()), ("embra-apid", vec!["embra-apid.localhost".to_string()]));
        assert!(request.get_ref().san_ip.is_empty() && request.get_ref().role == CertRole::Client as i32);
        assert!(!format!("{:?}", request.get_ref()).contains(token), "no field carries it");
        assert_eq!(token_of(&tonic::Request::new(())), None, "a request without one");
        let mut other = tonic::Request::new(());
        other.metadata_mut().insert("authorization", format!("Basic {token}").parse().unwrap());
        assert_eq!(token_of(&other), None, "another scheme is no token");
        assert!(same_token(token, token) && !same_token(token, &token.replace('0', "1")) && !same_token(token, &token[1..]) && !same_token(token, &token[..31]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A service's own certificate is asked with its token, again while the
    /// trust service does not answer, and a refusal is said at once; without
    /// its token file nothing is asked. The OS's paths are the contract's.
    #[tokio::test]
    async fn a_services_own_certificate_is_asked_with_its_token_again_while_unanswered_and_a_refusal_at_once() {
        use test_support::{StandInTrust, TrustAsked};
        let dir = std::env::temp_dir().join(format!("embra-common-own-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        let trust = StandInTrust::start(TestCa::new(), &dir, &[("embra-console", token)]).await;
        std::fs::write(token_path(&dir, "embra-console"), format!("{token}\n")).unwrap();
        let at = trust.trust(&dir);
        assert!(own_identity_within(&at, "embra-console", CertRole::Client, 2, Duration::from_millis(10)).await.is_ok());
        assert_eq!(trust.asked(), [TrustAsked { service: "embra-console".into(), role: CertRole::Client, dns: vec!["embra-console.localhost".into()], ips: vec![], token: Some(token.into()) }]);
        // A token that is not the trust service's: refused, and said at once.
        std::fs::write(token_path(&dir, "embra-console"), "fedcba9876543210fedcba9876543210\n").unwrap();
        let refused = own_identity_within(&at, "embra-console", CertRole::Client, 5, Duration::from_secs(30)).await.err().unwrap();
        assert!(refused.0.contains("minted no certificate for embra-console"), "{refused}");
        assert_eq!(trust.asked().len(), 2, "asked once");
        // A trust service that does not answer: asked again, then said.
        let away = Trust { address: "127.0.0.1:1".parse().unwrap(), ..at.clone() };
        let unanswered = own_identity_within(&away, "embra-console", CertRole::Client, 2, Duration::from_millis(10)).await.err().unwrap();
        assert!(unanswered.0.contains("the trust service did not answer embra-console"), "{unanswered}");
        // No token file: nothing asked.
        std::fs::remove_file(token_path(&dir, "embra-console")).unwrap();
        let none = own_identity_within(&at, "embra-console", CertRole::Client, 2, Duration::from_millis(10)).await.err().unwrap();
        assert!(none.0.contains("token for the trust service could not be read"), "{none}");
        assert_eq!(trust.asked().len(), 2);
        let os = Trust::os();
        assert_eq!((os.ca.as_path(), os.address, os.tokens.as_path()), (Path::new(CA_PATH), TRUST_ADDRESS, Path::new(TOKENS_DIR)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The table: every service but the trust service holds a token, the
    /// trust service's own row is a server's on loopback, and the copy of
    /// the CA certificate is in the tokens' directory.
    #[test]
    fn every_service_but_the_trust_service_holds_a_token_and_the_cas_copy_is_beside_them() {
        assert_eq!(token_holders(), ["wardsondb", "embra-apid", "embra-brain", "embra-web", "embra-console", "embra-swarmd", "wardsondb-ledger", "embra-qnmd"]);
        assert_eq!(IDENTITIES[0], (TRUST_SERVICE, CertRole::Server, Reach::Loopback));
        assert_eq!(Path::new(TOKENS_DIR).join(CA_FILE), Path::new(CA_PATH));
        assert_eq!(TRUST_ADDRESS.to_string(), "127.0.0.1:50001");
        assert_eq!(QNM_ADDRESS.to_string(), "127.0.0.1:50004");
        assert_eq!(reach_of(QNM_SERVICE, CertRole::Server), Some(Reach::Loopback));
        assert_eq!(reach_of(QNM_SERVICE, CertRole::Client), None);
        assert_eq!(reach_of("embra-web", CertRole::Server), Some(Reach::Machine));
        assert_eq!(reach_of("embra-web", CertRole::Client), Some(Reach::Loopback));
        assert_eq!(reach_of("embra-web", CertRole::Peer), None);
        assert_eq!(reach_of("embra-elsewhere", CertRole::Server), None);
        assert_eq!(roles_of("embra-swarmd"), [CertRole::Server, CertRole::Client, CertRole::Peer]);
        // The database: its URL is its own name under `localhost` at its
        // port, and its files are in the keys' directory.
        assert_eq!(DATABASE_URL, format!("https://{}:{}", name_of(DATABASE_SERVICE), DATABASE_ADDRESS.port()));
        assert_eq!(DATABASE_ADDRESS.to_string(), "127.0.0.1:8090");
        for file in [DATABASE_API_KEY, DATABASE_CERT, DATABASE_CERT_KEY] {
            assert_eq!(Path::new(file).parent(), Some(Path::new("/run/embra/keys")), "{file}");
        }
        assert_eq!(reach_of(DATABASE_SERVICE, CertRole::Server), Some(Reach::Loopback));
        // The ledger's database: the same of its API, its files in a
        // directory of their own, and a server's and a client's
        // certificate, neither of them good for both ends.
        assert_eq!(LEDGER_URL, format!("https://{}:{}", name_of(LEDGER_SERVICE), LEDGER_ADDRESS.port()));
        assert_eq!(LEDGER_ADDRESS.to_string(), "127.0.0.1:8092");
        for file in [LEDGER_API_KEY, LEDGER_CERT, LEDGER_CERT_KEY, LEDGER_CLIENT_CERT, LEDGER_CLIENT_CERT_KEY] {
            assert_eq!(Path::new(file).parent(), Some(Path::new("/run/embra/ledger")), "{file}");
        }
        assert_eq!(roles_of(LEDGER_SERVICE), [CertRole::Server, CertRole::Client]);
        assert_eq!(reach_of(LEDGER_SERVICE, CertRole::Peer), None);
    }

    /// One row of the table alone is good for both ends of a connection:
    /// the swarm service's link certificate, which another machine takes
    /// for this machine's swarm identity whatever it names. Every other row
    /// is one usage, and no row is the wire's zero value.
    #[test]
    fn only_the_swarm_services_link_certificate_is_good_for_both_ends() {
        let both: Vec<_> = IDENTITIES.iter().filter(|(_, role, _)| matches!(role, CertRole::Peer | CertRole::Unspecified)).collect();
        assert_eq!(both, [&("embra-swarmd", CertRole::Peer, Reach::Links)]);
        // The links' name is no service's own on loopback, and no machine's.
        assert!(IDENTITIES.iter().all(|(name, _, _)| name_of(name) != LINK_NAME) && roles_of("swarm-link").is_empty());
        assert_eq!(IDENTITIES.iter().filter(|(_, _, reach)| *reach == Reach::Machine).collect::<Vec<_>>(), [&("embra-web", CertRole::Server, Reach::Machine)], "the web console's alone names the machine");
        for (name, role, _) in IDENTITIES {
            assert_eq!(IDENTITIES.iter().filter(|(n, r, _)| n == name && r == role).count(), 1, "{name} {role:?} once");
        }
    }
}
