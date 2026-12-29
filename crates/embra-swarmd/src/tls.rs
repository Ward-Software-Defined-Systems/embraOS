//! A link's TLS: who is at the other end.
//!
//! Every link is TLS 1.3 with a certificate shown by both ends, and no
//! session is ever resumed: a resumed session would skip the verifier.
//! Two protocols are spoken, told apart by ALPN:
//!
//! - **A member's link** (`embra-swarm/1`). The other end's certificate
//!   has to verify to the CA key of a member of this machine's epoch, as
//!   that key was when the machine was admitted
//!   (`embra_swarm::chain::verify`): for server and for client usage both,
//!   whatever names it carries, and under no other CA. Which member it is
//!   follows from which key it verified to.
//! - **A candidate's link** (`embra-swarm-pair/1`). Nothing is known of
//!   the other end yet. It shows its certificate and its CA's, and the two
//!   have to hold together (`chain::candidate`). Who it is, is then
//!   settled by the pairing, over the session's exported secret.
//!
//! The provider is ring, named in every config: it is what the protocol
//! signs and seals with.

use std::sync::{Arc, RwLock};

use anyhow::Context as _;
use embra_swarm::chain::{self, LeafKey, Pin};
use embra_swarm::pairing::{EXPORT_LABEL, EXPORT_LEN};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite};

pub const ALPN_MEMBER: &[u8] = b"embra-swarm/1";
pub const ALPN_PAIR: &[u8] = b"embra-swarm-pair/1";

pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// This start's certificate, its CA's, and the key: what both ends of a
/// link show, and what signs this machine's answers.
pub struct Leaf {
    certified: Arc<CertifiedKey>,
    leaf: Vec<u8>,
    ca: Vec<u8>,
}

impl std::fmt::Debug for Leaf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Leaf(..)")
    }
}

impl Leaf {
    /// Of what trustd returned: the certificate and its key, and the CA's
    /// certificate. A key that is not the certificate's is refused.
    pub fn new(cert_pem: &[u8], key_pem: &[u8], ca_pem: &[u8]) -> anyhow::Result<Self> {
        let leaf = CertificateDer::from_pem_slice(cert_pem).context("the certificate from trustd does not read")?;
        let ca = CertificateDer::from_pem_slice(ca_pem).context("the CA certificate from trustd does not read")?;
        let key = PrivateKeyDer::from_pem_slice(key_pem).context("the key from trustd does not read")?;
        let signing = provider().key_provider.load_private_key(key).context("the key from trustd is not one this service signs with")?;
        let certified = CertifiedKey::new(vec![leaf.clone(), ca.clone()], signing);
        certified.keys_match().context("the key is not the certificate's")?;
        Ok(Self { certified: Arc::new(certified), leaf: leaf.as_ref().to_vec(), ca: ca.as_ref().to_vec() })
    }

    /// The CA's certificate, in DER: what the charter names this machine
    /// by.
    pub fn ca_certificate(&self) -> &[u8] {
        &self.ca
    }
}

impl LeafKey for Leaf {
    fn certificate(&self) -> &[u8] {
        &self.leaf
    }

    fn sign(&self, message: &[u8]) -> Option<Vec<u8>> {
        self.certified.key.choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])?.sign(message).ok()
    }
}

#[derive(Debug)]
struct Shows(Arc<Leaf>);

impl rustls::server::ResolvesServerCert for Shows {
    fn resolve(&self, _hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.certified.clone())
    }
}

impl rustls::client::ResolvesClientCert for Shows {
    fn resolve(&self, _hints: &[&[u8]], _schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.0.certified.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// Whom a verifier takes.
#[derive(Debug)]
enum Whom {
    /// A member: its certificate verifies to one of these keys.
    Pinned(Vec<Pin>),
    /// A candidate: its certificate and its CA's hold together.
    Candidate,
}

#[derive(Debug)]
struct Verifier {
    whom: Whom,
    provider: Arc<CryptoProvider>,
}

fn refused(why: impl std::fmt::Display) -> rustls::Error {
    rustls::Error::General(why.to_string())
}

/// A chain that does not verify, as TLS says it: one that fails on its
/// dates is rustls's own date error, so that a call can tell it apart.
fn chain_refused(e: chain::ChainError) -> rustls::Error {
    match e {
        chain::ChainError::Dates(why) if why.contains("NotValidYet") => rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidYet),
        chain::ChainError::Dates(_) => rustls::Error::InvalidCertificate(rustls::CertificateError::Expired),
        other => refused(other),
    }
}

/// Whether a call failed on the other end's certificate's dates, by this
/// machine's clock.
pub fn refused_for_dates(e: &anyhow::Error) -> bool {
    let dates = |e: &rustls::Error| matches!(e, rustls::Error::InvalidCertificate(rustls::CertificateError::Expired | rustls::CertificateError::NotValidYet));
    // The handshake's error is the stream's, with rustls's inside it.
    e.chain().any(|cause| cause.downcast_ref::<std::io::Error>().and_then(std::io::Error::get_ref).and_then(|inner| inner.downcast_ref::<rustls::Error>()).is_some_and(dates))
}

impl Verifier {
    fn check(&self, end_entity: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>], now: UnixTime) -> Result<(), rustls::Error> {
        match &self.whom {
            Whom::Pinned(pins) => chain::verify(end_entity.as_ref(), &[], pins, now.as_secs()).map(|_| ()).map_err(chain_refused),
            Whom::Candidate => match intermediates {
                [ca] => chain::candidate(end_entity.as_ref(), ca.as_ref(), now.as_secs()).map(|_| ()).map_err(chain_refused),
                _ => Err(refused("a candidate shows its certificate and its CA's, and nothing else")),
            },
        }
    }

    fn signed(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }
}

impl ServerCertVerifier for Verifier {
    /// The name that was dialled is not looked at: a member is its key.
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity, intermediates, now).map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, _message: &[u8], _cert: &CertificateDer<'_>, _dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(refused("a link is TLS 1.3"))
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.signed(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

impl ClientCertVerifier for Verifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(&self, end_entity: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>], now: UnixTime) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity, intermediates, now).map(|()| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, _message: &[u8], _cert: &CertificateDer<'_>, _dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(refused("a link is TLS 1.3"))
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.signed(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Who is at the other end of a link, as TLS told it.
#[derive(Debug, PartialEq)]
pub enum Peer {
    /// A member of this machine's epoch, by its number.
    Member(usize),
    /// A machine that is no member: its certificate and its CA's, and the
    /// session's exported secret.
    Candidate { leaf: Vec<u8>, ca_certificate: Vec<u8>, exporter: Vec<u8> },
}

/// The configs of this start's links.
pub struct Tls {
    leaf: Arc<Leaf>,
    provider: Arc<CryptoProvider>,
    /// The members a link is taken from and made to: each one's number
    /// and the pin of its CA key.
    pins: RwLock<Arc<Vec<(usize, Pin)>>>,
}

impl Tls {
    pub fn new(leaf: Arc<Leaf>) -> Self {
        Self { leaf, provider: provider(), pins: RwLock::new(Arc::new(Vec::new())) }
    }

    #[cfg(test)]
    pub(crate) fn leaf(&self) -> &Arc<Leaf> {
        &self.leaf
    }

    /// The members from now on: each one's number and its CA certificate
    /// as the charter has it. One that does not read is left out.
    pub fn set_members(&self, members: &[(usize, Vec<u8>)]) {
        let pins = members.iter().filter_map(|(member, ca)| Pin::of(ca).ok().map(|pin| (*member, pin))).collect();
        *self.pins.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(pins);
    }

    fn pins(&self) -> Arc<Vec<(usize, Pin)>> {
        self.pins.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn verifier(&self, whom: Whom) -> Arc<Verifier> {
        Arc::new(Verifier { whom, provider: self.provider.clone() })
    }

    fn server(&self, whom: Whom, alpn: &[u8]) -> anyhow::Result<Arc<ServerConfig>> {
        let mut config = ServerConfig::builder_with_provider(self.provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(self.verifier(whom))
            .with_cert_resolver(Arc::new(Shows(self.leaf.clone())));
        config.alpn_protocols = vec![alpn.to_vec()];
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.max_early_data_size = 0;
        Ok(Arc::new(config))
    }

    fn client(&self, whom: Whom, alpn: &[u8]) -> anyhow::Result<Arc<ClientConfig>> {
        let mut config = ClientConfig::builder_with_provider(self.provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(self.verifier(whom))
            .with_client_cert_resolver(Arc::new(Shows(self.leaf.clone())));
        config.alpn_protocols = vec![alpn.to_vec()];
        config.resumption = rustls::client::Resumption::disabled();
        config.enable_sni = false;
        config.enable_early_data = false;
        Ok(Arc::new(config))
    }

    /// Which member a certificate that was verified on a member's link is.
    fn member_of(&self, leaf: &[u8], now_secs: u64) -> Option<usize> {
        let pins = self.pins();
        let only: Vec<Pin> = pins.iter().map(|(_, pin)| pin.clone()).collect();
        chain::verify(leaf, &[], &only, now_secs).ok().and_then(|index| pins.get(index)).map(|(member, _)| *member)
    }

    fn peer(&self, certificates: Option<&[CertificateDer<'static>]>, member: bool, exporter: impl FnOnce() -> Result<[u8; EXPORT_LEN], rustls::Error>, now_secs: u64) -> anyhow::Result<Peer> {
        let certificates = certificates.context("the other end showed no certificate")?;
        let leaf = certificates.first().context("the other end showed no certificate")?;
        if member {
            return self.member_of(leaf.as_ref(), now_secs).map(Peer::Member).context("the other end's certificate is no member's any more");
        }
        let ca = certificates.get(1).context("a candidate shows its CA's certificate")?;
        let exporter = exporter().context("the session's secret could not be exported")?;
        Ok(Peer::Candidate { leaf: leaf.as_ref().to_vec(), ca_certificate: ca.as_ref().to_vec(), exporter: exporter.to_vec() })
    }

    /// Takes a connection: the protocol is the one the other end asked
    /// for, and its certificate is verified for that protocol.
    pub async fn accept<IO>(&self, io: IO, now_secs: u64) -> anyhow::Result<(tokio_rustls::server::TlsStream<IO>, Peer)>
    where
        IO: AsyncRead + AsyncWrite + Unpin,
    {
        let start = tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), io).await.context("no TLS greeting")?;
        let offered: Vec<Vec<u8>> = start.client_hello().alpn().map(|offered| offered.map(<[u8]>::to_vec).collect()).unwrap_or_default();
        let member = offered.iter().any(|alpn| alpn == ALPN_MEMBER);
        let config = if member {
            let pins = self.pins();
            anyhow::ensure!(!pins.is_empty(), "this instance is in no epoch: a member's link has nobody to be");
            self.server(Whom::Pinned(pins.iter().map(|(_, pin)| pin.clone()).collect()), ALPN_MEMBER)?
        } else if offered.iter().any(|alpn| alpn == ALPN_PAIR) {
            self.server(Whom::Candidate, ALPN_PAIR)?
        } else {
            anyhow::bail!("the other end speaks neither of a link's protocols");
        };
        let stream = start.into_stream(config).await.context("the TLS handshake")?;
        let conn = stream.get_ref().1;
        let peer = self.peer(conn.peer_certificates(), member, || conn.export_keying_material([0u8; EXPORT_LEN], EXPORT_LABEL, None), now_secs)?;
        Ok((stream, peer))
    }

    /// Makes a link to a member: its certificate has to verify to that
    /// member's key and no other's.
    pub async fn connect_member<IO>(&self, io: IO, member: usize, address: std::net::IpAddr, now_secs: u64) -> anyhow::Result<(tokio_rustls::client::TlsStream<IO>, Peer)>
    where
        IO: AsyncRead + AsyncWrite + Unpin,
    {
        let pin = self.pins().iter().find(|(pinned, _)| *pinned == member).map(|(_, pin)| pin.clone()).context("that machine is no member")?;
        let config = self.client(Whom::Pinned(vec![pin]), ALPN_MEMBER)?;
        let stream = tokio_rustls::TlsConnector::from(config).connect(ServerName::IpAddress(address.into()), io).await.context("the TLS handshake")?;
        anyhow::ensure!(stream.get_ref().1.alpn_protocol() == Some(ALPN_MEMBER), "the other end did not take a member's link");
        let _ = now_secs;
        Ok((stream, Peer::Member(member)))
    }

    /// Makes a link to a machine that is no member yet.
    pub async fn connect_candidate<IO>(&self, io: IO, address: std::net::IpAddr, now_secs: u64) -> anyhow::Result<(tokio_rustls::client::TlsStream<IO>, Peer)>
    where
        IO: AsyncRead + AsyncWrite + Unpin,
    {
        let config = self.client(Whom::Candidate, ALPN_PAIR)?;
        let stream = tokio_rustls::TlsConnector::from(config).connect(ServerName::IpAddress(address.into()), io).await.context("the TLS handshake")?;
        let conn = stream.get_ref().1;
        anyhow::ensure!(conn.alpn_protocol() == Some(ALPN_PAIR), "the other end did not take a candidate's link");
        let peer = self.peer(conn.peer_certificates(), false, || conn.export_keying_material([0u8; EXPORT_LEN], EXPORT_LABEL, None), now_secs)?;
        Ok((stream, peer))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! The CAs and the certificates trustd would mint.

    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};

    pub(crate) struct Ca {
        pub(crate) pem: String,
        cert: rcgen::Certificate,
        key: KeyPair,
    }

    impl Ca {
        pub(crate) fn new(machine: &str) -> Self {
            let key = KeyPair::generate().unwrap();
            let mut params = CertificateParams::default();
            let mut name = DistinguishedName::new();
            name.push(DnType::CommonName, format!("{machine} Root CA"));
            params.distinguished_name = name;
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
            let cert = params.self_signed(&key).unwrap();
            Self { pem: cert.pem(), cert, key }
        }

        pub(crate) fn der(&self) -> Vec<u8> {
            self.cert.der().as_ref().to_vec()
        }

        /// A CA whose certificate this one signed.
        pub(crate) fn under(&self, name: &str) -> Self {
            let key = KeyPair::generate().unwrap();
            let mut params = CertificateParams::default();
            let mut subject = DistinguishedName::new();
            subject.push(DnType::CommonName, format!("{name} CA"));
            params.distinguished_name = subject;
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
            let cert = params.signed_by(&key, &self.cert, &self.key).unwrap();
            Self { pem: cert.pem(), cert, key }
        }

        /// A certificate of this CA with these usages: both for the swarm
        /// service, a server's alone for the web console.
        pub(crate) fn leaf(&self, usages: &[ExtendedKeyUsagePurpose]) -> Leaf {
            let (cert, key) = self.leaf_pems(usages);
            Leaf::new(cert.as_bytes(), key.as_bytes(), self.pem.as_bytes()).unwrap()
        }

        pub(crate) fn leaf_pems(&self, usages: &[ExtendedKeyUsagePurpose]) -> (String, String) {
            let key = KeyPair::generate().unwrap();
            let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
            let mut name = DistinguishedName::new();
            name.push(DnType::CommonName, "embra-swarmd");
            params.distinguished_name = name;
            params.extended_key_usages = usages.to_vec();
            let cert = params.signed_by(&key, &self.cert, &self.key).unwrap();
            (cert.pem(), key.serialize_pem())
        }

        pub(crate) fn peer(&self) -> Leaf {
            self.leaf(&[ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth])
        }

        /// A swarm certificate of this CA good from `from` to `to` alone.
        pub(crate) fn peer_dated(&self, from: (i32, u8, u8), to: (i32, u8, u8)) -> Leaf {
            let key = KeyPair::generate().unwrap();
            let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
            let mut name = DistinguishedName::new();
            name.push(DnType::CommonName, "embra-swarmd");
            params.distinguished_name = name;
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
            params.not_before = rcgen::date_time_ymd(from.0, from.1, from.2);
            params.not_after = rcgen::date_time_ymd(to.0, to.1, to.2);
            let cert = params.signed_by(&key, &self.cert, &self.key).unwrap();
            Leaf::new(cert.pem().as_bytes(), key.serialize_pem().as_bytes(), self.pem.as_bytes()).unwrap()
        }
    }

    pub(crate) fn now_secs() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Ca, now_secs};
    use super::*;
    use embra_swarm::chain::X509;
    use embra_swarm::id::KeyFp;
    use embra_swarm::pairing::{Invited, Inviter};
    use rcgen::ExtendedKeyUsagePurpose;
    use std::net::{IpAddr, Ipv4Addr};

    /// An address no certificate names.
    const ELSEWHERE: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9));

    fn tls_of(leaf: Leaf) -> Tls {
        Tls::new(Arc::new(leaf))
    }

    /// One connection in memory: `dialler` calls `listener`, a member by
    /// its number or a candidate, and what each end made of it.
    ///
    /// In TLS 1.3 the calling end's handshake is over before the answering
    /// end has looked at the caller's certificate: a caller that is
    /// refused learns it from the connection, which is closed under it.
    /// So the calling end's result here is its handshake and one byte
    /// read after it.
    async fn link(dialler: &Tls, listener: &Tls, member: Option<usize>) -> (anyhow::Result<Peer>, anyhow::Result<Peer>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (a, b) = tokio::io::duplex(64 << 10);
        let now = now_secs();
        let call = async {
            let (mut stream, peer) = match member {
                Some(member) => dialler.connect_member(a, member, ELSEWHERE, now).await.map(|(stream, peer)| (tokio_rustls::TlsStream::from(stream), peer))?,
                None => dialler.connect_candidate(a, ELSEWHERE, now).await.map(|(stream, peer)| (tokio_rustls::TlsStream::from(stream), peer))?,
            };
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.context("the answering end closed the link")?;
            Ok(peer)
        };
        let take = async {
            let (mut stream, peer) = listener.accept(b, now).await?;
            stream.write_all(b"!").await?;
            stream.flush().await?;
            Ok(peer)
        };
        tokio::join!(call, take)
    }

    /// A member's link is made to a key and taken from a key: each end
    /// finds the other to be the member whose CA key signed its
    /// certificate, at an address its certificate does not name.
    #[tokio::test]
    async fn a_link_verifies_its_peer_to_the_pinned_key_and_ignores_its_names() {
        let (embra, aspen, cerulean) = (Ca::new("Embra"), Ca::new("Aspen"), Ca::new("Cerulean"));
        let first = tls_of(embra.peer());
        let second = tls_of(aspen.peer());
        first.set_members(&[(1, aspen.der()), (2, cerulean.der())]);
        second.set_members(&[(0, embra.der()), (2, cerulean.der())]);
        let (dialled, taken) = link(&first, &second, Some(1)).await;
        assert_eq!(dialled.unwrap(), Peer::Member(1));
        assert_eq!(taken.unwrap(), Peer::Member(0), "the listener tells which member called by its key");

        // The third member's key is not the second machine's: a call to "member 2" that the second machine answers fails.
        let (dialled, _) = link(&first, &second, Some(2)).await;
        assert!(dialled.is_err(), "the machine that answered is not the member that was called");
        // A machine that is called as a member it does not pin is called by nobody.
        let (dialled, _) = link(&first, &second, Some(5)).await;
        assert_eq!(dialled.unwrap_err().to_string(), "that machine is no member");
    }

    /// A member whose certificate is not good by the caller's clock (its
    /// clock is ahead, and its certificate begins after the caller's now;
    /// or one that ended) is refused, and the call says it was for the
    /// certificate's dates. A refusal for another reason says nothing of
    /// dates.
    #[tokio::test]
    async fn a_call_refused_for_the_other_ends_dates_says_so() {
        let (embra, aspen) = (Ca::new("Embra"), Ca::new("Aspen"));
        let first = tls_of(embra.peer());
        first.set_members(&[(1, aspen.der())]);
        for (dated, what, said) in [(aspen.peer_dated((2099, 1, 1), (2100, 1, 1)), "not begun", "NotValidYet"), (aspen.peer_dated((2020, 1, 1), (2021, 1, 1)), "ended", "Expired")] {
            let second = tls_of(dated);
            second.set_members(&[(0, embra.der())]);
            let (dialled, _) = link(&first, &second, Some(1)).await;
            let refused = dialled.unwrap_err();
            assert!(refused_for_dates(&refused), "{what}: {refused:#}");
            assert!(format!("{refused:#}").contains(said), "the log says which: {refused:#}");
        }
        let second = tls_of(Ca::new("Stranger").peer());
        second.set_members(&[(0, embra.der())]);
        let (dialled, _) = link(&first, &second, Some(1)).await;
        assert!(!refused_for_dates(&dialled.unwrap_err()), "another key");
    }

    /// A certificate of a CA that no member has is refused on a member's
    /// link, on either end; and with no epoch there is no member to be.
    #[tokio::test]
    async fn a_leaf_of_another_ca_is_refused_on_a_link() {
        let (embra, aspen, stranger) = (Ca::new("Embra"), Ca::new("Aspen"), Ca::new("Stranger"));
        let first = tls_of(embra.peer());
        first.set_members(&[(1, aspen.der())]);
        // The stranger knows the first machine's key, and calls.
        let other = tls_of(stranger.peer());
        other.set_members(&[(0, embra.der())]);
        let (dialled, taken) = link(&other, &first, Some(0)).await;
        assert!(taken.is_err(), "its certificate verifies to no member's key");
        assert!(dialled.is_err());
        // The first machine calls its member, and the stranger answers.
        let (dialled, _) = link(&first, &other, Some(1)).await;
        assert!(dialled.is_err());

        // A certificate of the right name under another CA is still another key.
        let forged = tls_of(Ca::new("Aspen").peer());
        forged.set_members(&[(0, embra.der())]);
        let (_, taken) = link(&forged, &first, Some(0)).await;
        assert!(taken.is_err(), "a CA of the same name is another key");

        let idle = tls_of(Ca::new("Idle").peer());
        let (_, taken) = link(&first, &idle, Some(1)).await;
        assert!(taken.unwrap_err().to_string().contains("is in no epoch"));
    }

    /// A caller that shows no certificate has no link, a member's or a
    /// candidate's.
    #[tokio::test]
    async fn a_caller_without_a_certificate_has_no_link() {
        let (embra, aspen) = (Ca::new("Embra"), Ca::new("Aspen"));
        let first = tls_of(embra.peer());
        first.set_members(&[(1, aspen.der())]);
        for (alpn, whom) in [(ALPN_MEMBER, Whom::Pinned(vec![Pin::of(&embra.der()).unwrap()])), (ALPN_PAIR, Whom::Candidate)] {
            let mut config = ClientConfig::builder_with_provider(first.provider.clone())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(first.verifier(whom))
                .with_no_client_auth();
            config.alpn_protocols = vec![alpn.to_vec()];
            let (a, b) = tokio::io::duplex(64 << 10);
            let call = async {
                use tokio::io::AsyncReadExt as _;
                let mut stream = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(ServerName::IpAddress(ELSEWHERE.into()), a).await?;
                stream.read_u8().await
            };
            let (called, taken) = tokio::join!(call, first.accept(b, now_secs()));
            assert!(taken.is_err(), "{}", String::from_utf8_lossy(alpn));
            assert!(called.is_err(), "and the caller is told by the end of the connection");
        }
    }

    /// A member is the key of its CA, and what that key signed itself: a
    /// certificate under another that the member's CA signed is refused on a
    /// member's link, with the one between them shown or not.
    #[tokio::test]
    async fn a_certificate_under_one_the_members_ca_signed_is_no_members() {
        let (embra, aspen) = (Ca::new("Embra"), Ca::new("Aspen"));
        let first = tls_of(embra.peer());
        first.set_members(&[(1, aspen.der())]);
        let between = aspen.under("Between");
        let (cert, key) = between.leaf_pems(&[ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth]);
        for shown in [&between.pem, &aspen.pem] {
            let second = tls_of(Leaf::new(cert.as_bytes(), key.as_bytes(), shown.as_bytes()).unwrap());
            second.set_members(&[(0, embra.der())]);
            assert!(link(&second, &first, Some(0)).await.1.is_err(), "as the calling end");
            assert!(link(&first, &second, Some(1)).await.0.is_err(), "as the answering end");
        }
    }

    /// The web console's certificate is signed by the same CA key as the
    /// swarm service's, for a server alone. It is no swarm identity: a
    /// member's link takes a certificate that is good for both ends.
    #[tokio::test]
    async fn the_web_consoles_certificate_is_no_swarm_identity() {
        let (embra, aspen) = (Ca::new("Embra"), Ca::new("Aspen"));
        let first = tls_of(embra.peer());
        first.set_members(&[(1, aspen.der())]);
        let with_the_web_consoles = tls_of(aspen.leaf(&[ExtendedKeyUsagePurpose::ServerAuth]));
        with_the_web_consoles.set_members(&[(0, embra.der())]);
        let (_, taken) = link(&with_the_web_consoles, &first, Some(0)).await;
        assert!(taken.is_err(), "as the calling end");
        let (dialled, _) = link(&first, &with_the_web_consoles, Some(1)).await;
        assert!(dialled.is_err(), "as the answering end");
        // And no candidate either.
        let (dialled, _) = link(&first, &with_the_web_consoles, None).await;
        assert!(dialled.is_err(), "a candidate that shows it is refused");
        let (_, taken) = link(&with_the_web_consoles, &first, None).await;
        assert!(taken.is_err());
        // With the swarm service's own certificate of that CA the same links are made.
        let proper = tls_of(aspen.peer());
        proper.set_members(&[(0, embra.der())]);
        assert!(link(&proper, &first, Some(0)).await.1.is_ok());
    }

    /// A candidate shows its certificate and its CA's. The two hold
    /// together or the link is refused: a certificate shown with another
    /// CA's certificate says nothing of who the machine is.
    #[tokio::test]
    async fn a_candidate_whose_chain_does_not_hold_together_is_refused() {
        let (embra, aspen, other) = (Ca::new("Embra"), Ca::new("Aspen"), Ca::new("Other"));
        let first = tls_of(embra.peer());
        let (cert, key) = aspen.leaf_pems(&[ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth]);
        let mismatched = tls_of(Leaf::new(cert.as_bytes(), key.as_bytes(), other.pem.as_bytes()).unwrap());
        let (dialled, taken) = link(&mismatched, &first, None).await;
        assert!(taken.is_err() && dialled.is_err());
        let (dialled, _) = link(&first, &mismatched, None).await;
        assert!(dialled.is_err());
        // A key that is not the certificate's is no certificate of this service at all.
        let (_, another_key) = aspen.leaf_pems(&[ExtendedKeyUsagePurpose::ServerAuth]);
        assert!(Leaf::new(cert.as_bytes(), another_key.as_bytes(), aspen.pem.as_bytes()).unwrap_err().to_string().contains("the key is not the certificate's"));
    }

    /// Two machines that know nothing of each other make a candidate's
    /// link: each learns the other's certificate and CA, both hold the
    /// same exported secret, and the pairing over it gives one code. The
    /// certificate's key signs what the protocol verifies with the
    /// certificate.
    #[tokio::test]
    async fn both_ends_of_one_connection_derive_one_code() {
        let (embra, aspen) = (Ca::new("Embra"), Ca::new("Aspen"));
        let first = tls_of(embra.peer());
        let second = tls_of(aspen.peer());
        let (dialled, taken) = link(&first, &second, None).await;
        let (Peer::Candidate { leaf: seconds_leaf, ca_certificate: seconds_ca, exporter: at_the_first }, Peer::Candidate { ca_certificate: firsts_ca, exporter: at_the_second, .. }) =
            (dialled.unwrap(), taken.unwrap())
        else {
            panic!("two candidates")
        };
        assert_eq!((seconds_ca.as_slice(), firsts_ca.as_slice()), (aspen.der().as_slice(), embra.der().as_slice()));
        assert_eq!(at_the_first, at_the_second, "one session, one secret");
        assert_eq!(at_the_first.len(), EXPORT_LEN);
        assert!(chain::candidate(&seconds_leaf, &seconds_ca, now_secs()).is_ok());

        struct Bytes(u8);
        impl embra_swarm::crypto::Entropy for Bytes {
            fn fill(&mut self, out: &mut [u8]) {
                out.fill(self.0);
            }
        }
        let (inviter_fp, invited_fp) = (chain::key_fp(&firsts_ca).unwrap(), chain::key_fp(&seconds_ca).unwrap());
        let inviter = Inviter::new(&mut Bytes(1));
        let (invited, nonce) = Invited::answer(&inviter.commit(&at_the_first), &mut Bytes(2)).unwrap();
        let (reveal, at_the_inviter) = inviter.reveal(&at_the_first, &nonce, &inviter_fp, &invited_fp, &[9; 16]).unwrap();
        assert_eq!(invited.revealed(&at_the_second, &reveal, &inviter_fp, &invited_fp, &[9; 16]).unwrap(), at_the_inviter);

        // Another connection between the same two machines is another secret.
        let (again, _) = link(&first, &second, None).await;
        let Peer::Candidate { exporter, .. } = again.unwrap() else { panic!("a candidate") };
        assert_ne!(exporter, at_the_first);

        let signed = first.leaf().sign(b"what this machine answers").expect("the key signs");
        assert!(chain::leaf_signed(first.leaf().certificate(), b"what this machine answers", &signed));
        assert!(!chain::leaf_signed(first.leaf().certificate(), b"something else", &signed));
        assert_ne!(inviter_fp, KeyFp([0; 32]));
        let _ = X509;
    }

    /// A member is taken from when it is one, and no longer when it is
    /// out: the keys follow the members.
    #[tokio::test]
    async fn the_keys_a_link_is_verified_to_follow_the_members() {
        let (embra, aspen) = (Ca::new("Embra"), Ca::new("Aspen"));
        let first = tls_of(embra.peer());
        let second = tls_of(aspen.peer());
        second.set_members(&[(0, embra.der())]);
        first.set_members(&[(1, aspen.der())]);
        assert!(link(&second, &first, Some(0)).await.1.is_ok());
        first.set_members(&[]);
        assert!(link(&second, &first, Some(0)).await.1.is_err(), "the member was removed");
        first.set_members(&[(1, b"not a certificate".to_vec())]);
        assert!(link(&second, &first, Some(0)).await.1.is_err(), "a certificate that does not read pins nobody");
    }
}
