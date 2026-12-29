//! The peers of a database: the replicas it serves its journals to and
//! reads the journals of.
//!
//! A peer is known by a certificate, its **anchor**: the peer shows that
//! very certificate, or one that was issued under it and is within its
//! dates. No name in a certificate is looked at, and nothing else is
//! trusted: not the system's roots, and not what another peer says of a
//! third.
//!
//! A peer is given, for each collection, whether this database serves it
//! the collection's journal and whether it reads the peer's.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use aws_lc_rs::digest;
use parking_lot::Mutex;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, SignatureVerificationAlgorithm, UnixTime};
use serde::{Deserialize, Serialize};

use crate::engine::backend::StorageBackend;
use crate::engine::document::segment_fault;
use crate::engine::storage::Storage;
use crate::error::AppError;

use super::apply::source_fault;
use super::change::{JournalId, Origin};
use super::seal::Seal;
use super::{Replication, StreamHead, hex, internal, journal};

/// The most addresses a peer is reached at, and the most collections it
/// is given.
const ADDRESSES_MAX: usize = 16;
const COLLECTIONS_MAX: usize = 4096;
/// The longest reason that is kept of a reading that ended, in bytes.
const ERROR_MAX: usize = 512;

/// The provider every TLS configuration of the replication names.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn fingerprint(certificate: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, certificate).as_ref())
}

/// What this database shows on the replication port and to the peers it
/// reads from: one certificate, with what it was issued under if the file
/// carries that, and its key.
pub struct Identity {
    pub(crate) chain: Vec<CertificateDer<'static>>,
    pub(crate) key: PrivateKeyDer<'static>,
    /// The SHA-256 of the certificate, in hex.
    pub fingerprint: String,
}

impl Identity {
    pub fn from_pem(certificates: &[u8], key: &[u8]) -> Result<Identity, String> {
        let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(certificates)
            .collect::<Result<_, _>>()
            .map_err(|e| format!("the certificate does not read: {e}"))?;
        let Some(own) = chain.first() else {
            return Err("the certificate file holds no certificate".to_string());
        };
        let fingerprint = fingerprint(own.as_ref());
        let key = PrivateKeyDer::from_pem_slice(key)
            .map_err(|e| format!("the key does not read: {e}"))?;
        Ok(Identity {
            chain,
            key,
            fingerprint,
        })
    }

    pub fn load(certificates: &Path, key: &Path) -> Result<Identity, String> {
        let read =
            |path: &Path| std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()));
        Identity::from_pem(&read(certificates)?, &read(key)?)
    }
}

/// What a peer is given of one collection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Share {
    /// This database serves the peer the collection's journal.
    #[serde(default)]
    pub serve: bool,
    /// This database reads the peer's journal of the collection.
    #[serde(default)]
    pub pull: bool,
}

/// A peer as it is configured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// The certificate the peer is known by, as PEM.
    pub anchor: String,
    /// Where its replication port is reached, tried in this order: an
    /// address and a port, or a name and a port. An IPv6 address of a link
    /// carries its scope as the interface's number: `[fe80::1%3]:8081`.
    #[serde(default)]
    pub addresses: Vec<String>,
    #[serde(default)]
    pub collections: BTreeMap<String, Share>,
}

/// What a peer's last answers said of one collection, and how the reading
/// of its journal goes.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Link {
    /// When the peer last answered, and at which of its addresses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reached_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Why the last try did not get an answer, or stopped, and when: an
    /// answer since then takes the reason away and leaves the time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_at: Option<String>,
    /// The peer's own stream of the collection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_id: Option<JournalId>,
    /// The peer's journal's last place on its disk.
    pub head: u64,
    /// Each stream's head as the peer tells it.
    pub streams: Vec<StreamHead>,
    /// The label the collection is frozen under at the peer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen: Option<String>,
    /// The collection's seal at the peer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealed: Option<Seal>,
    /// How often the peer's journal was read from its start again: it was
    /// another journal, or shorter than what was read of it.
    pub restarts: u64,
}

/// A peer.
pub struct Peer {
    pub name: String,
    pub config: PeerConfig,
    pub(crate) anchor: CertificateDer<'static>,
    /// Another number at every put: what the pullers' keeper tells a
    /// changed peer by.
    pub(crate) generation: u64,
    pub(crate) links: Mutex<BTreeMap<String, Link>>,
}

impl Peer {
    /// Note what became of the reading of one collection.
    pub(crate) fn note(&self, collection: &str, note: impl FnOnce(&mut Link)) {
        note(self.links.lock().entry(collection.to_string()).or_default());
    }

    /// Note why the reading of one collection ended. What a peer's answer
    /// said can stand in it: as much is kept as somebody reads.
    pub(crate) fn note_error(&self, collection: &str, mut why: String) {
        if why.len() > ERROR_MAX {
            let end = (0..=ERROR_MAX).rev().find(|end| why.is_char_boundary(*end));
            why.truncate(end.unwrap_or(0));
            why.push('…');
        }
        self.note(collection, |link| {
            link.error = Some(why);
            link.error_at = Some(chrono::Utc::now().to_rfc3339());
        });
    }
}

/// A peer as its status says it.
#[derive(Debug, Serialize)]
pub struct PeerStatus {
    pub name: String,
    /// The SHA-256 of the anchor certificate, in hex.
    pub anchor: String,
    pub addresses: Vec<String>,
    pub collections: BTreeMap<String, ShareStatus>,
}

#[derive(Debug, Serialize)]
pub struct ShareStatus {
    pub serve: bool,
    pub pull: bool,
    /// How far the peer's journal is read here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<u64>,
    /// What the reading met, once it began.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
}

/// What a certificate is shown for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Shown {
    /// By a peer that reads this database's journals.
    ByAReader,
    /// By the replication port of a peer this database reads from.
    ByAPort,
}

/// Whether the certificate a peer shows is the one it is known by: the
/// anchor itself, or one that was issued under the anchor, is within its
/// dates at `now` and may be used the way it is shown.
pub(crate) fn known_by(
    anchor: &CertificateDer<'_>,
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    shown: Shown,
    now: UnixTime,
    algorithms: &[&dyn SignatureVerificationAlgorithm],
) -> Result<(), String> {
    if end_entity.as_ref() == anchor.as_ref() {
        return Ok(());
    }
    let trusted = webpki::anchor_from_trusted_cert(anchor)
        .map_err(|e| format!("the anchor does not read as a certificate: {e}"))?;
    let certificate = webpki::EndEntityCert::try_from(end_entity)
        .map_err(|e| format!("the certificate does not read: {e}"))?;
    let usage = match shown {
        Shown::ByAReader => webpki::KeyUsage::client_auth(),
        Shown::ByAPort => webpki::KeyUsage::server_auth(),
    };
    certificate
        .verify_for_usage(
            algorithms,
            &[trusted],
            intermediates,
            now,
            usage,
            None,
            None,
        )
        .map(|_| ())
        .map_err(|e| format!("the certificate is not the peer's: {e}"))
}

/// The one certificate of an anchor's PEM.
fn anchor_of(pem: &str) -> Result<CertificateDer<'static>, AppError> {
    let invalid = |why: String| AppError::InvalidReplication(format!("a peer's anchor {why}"));
    let mut certificates: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(pem.as_bytes())
            .collect::<Result<_, _>>()
            .map_err(|e| invalid(format!("does not read as PEM: {e}")))?;
    let (Some(anchor), true) = (certificates.pop(), certificates.is_empty()) else {
        return Err(invalid("is one certificate, as PEM".to_string()));
    };
    webpki::EndEntityCert::try_from(&anchor)
        .map_err(|e| invalid(format!("does not read as a certificate: {e}")))?;
    Ok(anchor)
}

/// What is wrong with an address a peer is reached at.
fn address_fault(address: &str) -> Option<&'static str> {
    if address.parse::<std::net::SocketAddr>().is_ok() {
        return None;
    }
    let Some((host, port)) = address.rsplit_once(':') else {
        return Some("is an address or a name, a colon and a port");
    };
    if port.parse::<u16>().is_err() {
        return Some("ends in a port");
    }
    let name = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
    if host.is_empty() || host.len() > 253 || !host.chars().all(name) {
        return Some("names its host by letters, digits, hyphens and dots, or by an address");
    }
    None
}

fn peer_key(name: &str) -> String {
    format!("replpeer:{name}")
}

impl Replication {
    /// Wake the pullers' keeper: a peer was put or removed, or a
    /// collection began to be replicated.
    pub(crate) fn note_peers_changed(&self) {
        self.peers_changed
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    pub fn peers(&self) -> Vec<Arc<Peer>> {
        self.peers.read().values().cloned().collect()
    }

    pub fn peer(&self, name: &str) -> Option<Arc<Peer>> {
        self.peers.read().get(name).cloned()
    }

    fn make_peer(&self, name: &str, config: PeerConfig) -> Result<Arc<Peer>, AppError> {
        let anchor = anchor_of(&config.anchor)?;
        Ok(Arc::new(Peer {
            name: name.to_string(),
            config,
            anchor,
            generation: self.generation.fetch_add(1, Ordering::Relaxed),
            links: Mutex::new(BTreeMap::new()),
        }))
    }
}

impl Storage {
    /// Read the peers `_meta` names, at open.
    pub(crate) fn load_peers(&self) -> Result<(), AppError> {
        let mut stored: Vec<(String, PeerConfig)> = Vec::new();
        let mut fault = false;
        self.engine
            .scan_prefix(&self.meta, b"replpeer:", &mut |key, value| {
                let name = std::str::from_utf8(key)
                    .ok()
                    .and_then(|key| key.strip_prefix("replpeer:"));
                match (name, serde_json::from_slice::<PeerConfig>(value)) {
                    (Some(name), Ok(config)) => {
                        stored.push((name.to_string(), config));
                        std::ops::ControlFlow::Continue(())
                    }
                    _ => {
                        fault = true;
                        std::ops::ControlFlow::Break(())
                    }
                }
            })?;
        if fault {
            return Err(internal("a stored peer does not read"));
        }
        let mut peers = self.replication.peers.write();
        for (name, config) in stored {
            let peer = self.replication.make_peer(&name, config)?;
            peers.insert(name, peer);
        }
        Ok(())
    }

    /// Forget how far `source`'s journal of `collection` was read: it is
    /// read from its start.
    pub(crate) fn reset_pull(&self, collection: &str, source: &str) -> Result<(), AppError> {
        let replicated = self.replicated(collection)?;
        // Under the journal's lock: an apply that holds it has written its
        // checkpoint, and the next one finds none.
        let _state = replicated.state.lock();
        let mut batch = self.write_batch();
        batch.remove(&replicated.partition, &journal::pull_key(source))?;
        self.commit_batch(batch)
    }

    fn forget_source(&self, source: &str) -> Result<(), AppError> {
        for collection in self.replication.names() {
            match self.reset_pull(&collection, source) {
                Ok(()) | Err(AppError::NotReplicated(_) | AppError::CollectionNotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Put a peer, or change one.
    pub fn put_peer(&self, name: &str, config: PeerConfig) -> Result<PeerStatus, AppError> {
        self.check_not_poisoned()?;
        if !self.replication.is_on() {
            return Err(AppError::ReplicationOff);
        }
        let invalid = |why: String| Err(AppError::InvalidReplication(why));
        if source_fault(name) {
            return invalid(
                "a peer's name is 1 to 128 bytes without a separator or a control character"
                    .to_string(),
            );
        }
        if config.addresses.len() > ADDRESSES_MAX {
            return invalid(format!("a peer has {ADDRESSES_MAX} addresses at most"));
        }
        for address in &config.addresses {
            if let Some(why) = address_fault(address) {
                return invalid(format!("a peer's address {why}: '{address}'"));
            }
        }
        if config.collections.len() > COLLECTIONS_MAX {
            return invalid(format!(
                "a peer is given {COLLECTIONS_MAX} collections at most"
            ));
        }
        for collection in config.collections.keys() {
            if let Some(why) = segment_fault(collection) {
                return invalid(format!("a peer's collection name {why}"));
            }
        }
        let peer = self.replication.make_peer(name, config)?;
        let known_before = self
            .replication
            .peer(name)
            .is_some_and(|before| before.anchor == peer.anchor);

        let mut batch = self.write_batch();
        batch.insert(
            &self.meta,
            peer_key(name).as_bytes(),
            &serde_json::to_vec(&peer.config)?,
        )?;
        self.commit_batch(batch)?;
        self.sync()?;
        // Another certificate is another replica: what was read under the
        // name was read of another journal.
        if !known_before {
            self.forget_source(name)?;
        }
        self.replication
            .peers
            .write()
            .insert(name.to_string(), peer);
        self.replication.note_peers_changed();
        self.peer_status(name)
    }

    /// Remove a peer: it is served nothing and read no more, and how far
    /// its journals were read is forgotten.
    pub fn remove_peer(&self, name: &str) -> Result<(), AppError> {
        self.check_not_poisoned()?;
        if !self.replication.is_on() {
            return Err(AppError::ReplicationOff);
        }
        if self.replication.peer(name).is_none() {
            return Err(AppError::PeerNotFound(name.to_string()));
        }
        let mut batch = self.write_batch();
        batch.remove(&self.meta, peer_key(name).as_bytes())?;
        self.commit_batch(batch)?;
        self.sync()?;
        self.replication.peers.write().remove(name);
        self.replication.note_peers_changed();
        self.forget_source(name)
    }

    fn status_of(&self, peer: &Peer) -> Result<PeerStatus, AppError> {
        let links = peer.links.lock().clone();
        let mut collections = BTreeMap::new();
        for (collection, share) in &peer.config.collections {
            let checkpoint = match self.replication.get(collection) {
                Some(replicated) => Some(replicated.pull_at(self, &peer.name)?.0),
                None => None,
            };
            collections.insert(
                collection.clone(),
                ShareStatus {
                    serve: share.serve,
                    pull: share.pull,
                    checkpoint,
                    link: links.get(collection).cloned(),
                },
            );
        }
        Ok(PeerStatus {
            name: peer.name.clone(),
            anchor: fingerprint(peer.anchor.as_ref()),
            addresses: peer.config.addresses.clone(),
            collections,
        })
    }

    pub fn peer_status(&self, name: &str) -> Result<PeerStatus, AppError> {
        if !self.replication.is_on() {
            return Err(AppError::ReplicationOff);
        }
        let peer = self
            .replication
            .peer(name)
            .ok_or_else(|| AppError::PeerNotFound(name.to_string()))?;
        self.status_of(&peer)
    }

    pub fn peers_status(&self) -> Result<Vec<PeerStatus>, AppError> {
        if !self.replication.is_on() {
            return Err(AppError::ReplicationOff);
        }
        self.replication
            .peers()
            .iter()
            .map(|peer| self.status_of(peer))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_an_address_or_a_name_with_a_port() {
        for good in [
            "192.0.2.7:8081",
            "[2001:db8::7]:8081",
            "[fe80::1%3]:8081",
            "replica-two.example:8081",
            "localhost:1",
        ] {
            assert_eq!(address_fault(good), None, "{good}");
        }
        for bad in [
            "192.0.2.7",
            "replica-two.example",
            ":8081",
            "replica two:8081",
            "replica:port",
            "replica:70000",
            "[fe80::1%eth0]:8081",
            "http://replica:8081",
            "",
        ] {
            assert!(address_fault(bad).is_some(), "{bad}");
        }
    }
}
