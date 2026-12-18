//! X.509, for the questions the swarm asks of a certificate.
//!
//! A member of an epoch is its machine's CA key. `embra-trustd` signs the
//! swarm service a certificate with that key, for server and for client
//! usage both, and a member shows it on a link and in the first entry of
//! every start of its log. This module answers: whose key is in this CA
//! certificate ([`key_fp`]); to which admitted machine does this
//! certificate chain ([`verify`]); does a machine that is not admitted yet
//! hold together, its certificate under the CA it shows ([`candidate`]);
//! and did the certificate's key sign this ([`leaf_signed`]).
//!
//! A machine is pinned by its key, never by its certificate. trustd issues
//! the CA certificate again, with the same key, when the operator names the
//! machine, and the new certificate has other name constraints. So a
//! [`Pin`] keeps the key and drops the constraints: what a member's
//! certificate names is not what the swarm checks.

use rustls_pki_types::{CertificateDer, TrustAnchor, UnixTime};
use sha2::{Digest, Sha256};
use webpki::{EndEntityCert, KeyUsage, anchor_from_trusted_cert};

use crate::charter::Sealed;
use crate::id::{EpochId, KeyFp, StartId};
use crate::log::Entry;
use crate::wire::{CTX_BUS_KEY, CTX_ENTRY};

/// Why a certificate is not taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainError {
    /// The bytes are no certificate.
    NotACertificate(String),
    /// The certificate chains to no pinned key, for server and client usage
    /// both, at the time asked. The reason is the verifier's for the last
    /// pin it tried.
    NotVerified(String),
    /// It chains to a pinned key, and is not good at the time asked: it
    /// ended, or has not begun, by the verifier's clock. Said only of a
    /// certificate that verifies to a pin at a time inside its own dates:
    /// the verifier looks at a certificate's dates before it looks for who
    /// issued it, so its own word for the dates is said of any certificate,
    /// whoever signed it.
    Dates(String),
}

impl std::fmt::Display for ChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChainError::NotACertificate(why) => write!(f, "not a certificate: {why}"),
            ChainError::NotVerified(why) => write!(f, "the certificate chains to no admitted machine's key: {why}"),
            ChainError::Dates(why) => write!(f, "the certificate is not good by this machine's clock: {why}"),
        }
    }
}

/// The fingerprint of the key in a certificate: the SHA-256 of its
/// SubjectPublicKeyInfo, the outer SEQUENCE included (the value RFC 7469
/// pins).
pub fn key_fp(certificate: &[u8]) -> Result<KeyFp, ChainError> {
    let der = CertificateDer::from(certificate);
    let parsed = EndEntityCert::try_from(&der).map_err(|e| ChainError::NotACertificate(format!("{e:?}")))?;
    let mut fp = [0u8; 32];
    fp.copy_from_slice(&Sha256::digest(parsed.subject_public_key_info().as_ref()));
    Ok(KeyFp(fp))
}

/// A machine as a verifier holds it: the key of its CA, from the
/// certificate the machine showed when it was admitted.
#[derive(Clone, Debug)]
pub struct Pin {
    fp: KeyFp,
    anchor: TrustAnchor<'static>,
}

impl Pin {
    /// The pin of a CA certificate: its subject and its key. Its name
    /// constraints are left out: the certificate is issued again when the
    /// machine is named, with the same key and other constraints, and a pin
    /// that kept the first ones would refuse the machine from then on.
    pub fn of(ca_certificate: &[u8]) -> Result<Self, ChainError> {
        let fp = key_fp(ca_certificate)?;
        let der = CertificateDer::from(ca_certificate);
        let mut anchor = anchor_from_trusted_cert(&der).map_err(|e| ChainError::NotACertificate(format!("{e:?}")))?.to_owned();
        anchor.name_constraints = None;
        Ok(Self { fp, anchor })
    }

    pub fn fp(&self) -> KeyFp {
        self.fp
    }
}

fn at(wall_secs: u64) -> UnixTime {
    UnixTime::since_unix_epoch(std::time::Duration::from_secs(wall_secs))
}

/// Whether `leaf` verifies to `anchor` for both usages at `wall_secs`.
fn verifies(leaf: &EndEntityCert<'_>, intermediates: &[CertificateDer<'_>], anchor: &TrustAnchor<'_>, wall_secs: u64) -> Result<(), webpki::Error> {
    let anchors = std::slice::from_ref(anchor);
    for usage in [KeyUsage::server_auth(), KeyUsage::client_auth()] {
        leaf.verify_for_usage(webpki::ALL_VERIFICATION_ALGS, anchors, intermediates, at(wall_secs), usage, None, None)?;
    }
    Ok(())
}

/// Which of `pins` the certificate `leaf` chains to, at the wall clock's
/// `wall_secs` (seconds since 1970): the index of the pin.
///
/// The certificate must be good for server and for client usage both: a
/// link is one connection whichever side dialled, and the web console's
/// certificate, which trustd signs with the same key for server usage
/// alone, is no swarm identity. Names and addresses are not looked at.
pub fn verify(leaf: &[u8], intermediates: &[&[u8]], pins: &[Pin], wall_secs: u64) -> Result<usize, ChainError> {
    let der = CertificateDer::from(leaf);
    let parsed = EndEntityCert::try_from(&der).map_err(|e| ChainError::NotACertificate(format!("{e:?}")))?;
    let intermediates: Vec<CertificateDer<'_>> = intermediates.iter().map(|der| CertificateDer::from(*der)).collect();
    let mut last = String::from("no machine is admitted");
    let mut dates = None;
    for (index, pin) in pins.iter().enumerate() {
        match verifies(&parsed, &intermediates, &pin.anchor, wall_secs) {
            Ok(()) => return Ok(index),
            Err(e) => {
                // A time inside the certificate's own dates, when its dates
                // are what the verifier names: read at that time it chains
                // to this pin, or its dates are not why it is refused.
                let inside = match &e {
                    webpki::Error::CertExpired { not_after, .. } => Some(not_after.as_secs().saturating_sub(1)),
                    webpki::Error::CertNotValidYet { not_before, .. } => Some(not_before.as_secs()),
                    _ => None,
                };
                last = format!("{e:?}");
                if inside.is_some_and(|inside| verifies(&parsed, &intermediates, &pin.anchor, inside).is_ok()) {
                    dates = Some(last.clone());
                }
            }
        }
    }
    Err(match dates {
        Some(why) => ChainError::Dates(why),
        None => ChainError::NotVerified(last),
    })
}

/// A machine that is not admitted yet shows its certificate and its CA's.
/// The two hold together when the certificate verifies to the key in that
/// CA certificate, for both usages: the pin of that key comes back, and its
/// fingerprint is who the machine says it is. Whether to admit it is the
/// operator's, by the pairing.
pub fn candidate(leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> Result<Pin, ChainError> {
    let pin = Pin::of(ca_certificate)?;
    verify(leaf, &[], std::slice::from_ref(&pin), wall_secs)?;
    Ok(pin)
}

/// As [`candidate`], for a certificate that may have been made after
/// `wall_secs`: it is read at `wall_secs`, or at the first moment of its
/// own dates when they begin later. What is refused is a certificate that
/// had ended by `wall_secs`, and one that does not chain. The answer is
/// the same whenever it is asked: no clock is read.
pub fn candidate_since(leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> Result<Pin, ChainError> {
    let pin = Pin::of(ca_certificate)?;
    let der = CertificateDer::from(leaf);
    let parsed = EndEntityCert::try_from(&der).map_err(|e| ChainError::NotACertificate(format!("{e:?}")))?;
    let read_at = match verifies(&parsed, &[], &pin.anchor, wall_secs) {
        Err(webpki::Error::CertNotValidYet { not_before, .. }) => not_before.as_secs(),
        _ => wall_secs,
    };
    verify(leaf, &[], std::slice::from_ref(&pin), read_at)?;
    Ok(pin)
}

/// Whether `signature` is the certificate's key's over `message`: ECDSA
/// P-256 with SHA-256, the signature in ASN.1 as TLS writes one. The
/// certificate itself is verified by [`verify`]; this says only that its
/// key signed.
pub fn leaf_signed(leaf: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let der = CertificateDer::from(leaf);
    EndEntityCert::try_from(&der).is_ok_and(|parsed| parsed.verify_signature(webpki::ring::ECDSA_P256_SHA256, message, signature).is_ok())
}

/// What a voucher signs: a start's bus key is this member's, in this epoch.
/// The certificate's key signs it; the signature is the `voucher` of the
/// start's `key` entry.
pub fn voucher_message(epoch: &EpochId, start: StartId, bus_public_key: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(CTX_BUS_KEY.len() + 16 + 8 + bus_public_key.len());
    message.extend_from_slice(CTX_BUS_KEY);
    message.extend_from_slice(&epoch.0);
    message.extend_from_slice(&start.0.to_be_bytes());
    message.extend_from_slice(bus_public_key);
    message
}

/// The key a start's first entry vouches for, when the entry holds: it is
/// the `key` entry of a machine of this epoch, names its own start and
/// this charter, its certificate chains to its machine's CA at the time
/// the entry names, the certificate's key signed the voucher, and the
/// entry is signed with the key it brings. It is read from the entry and
/// the charter alone, so it holds the same whenever and wherever it is
/// read: by a member that takes the entry into a log, and by a machine
/// that reads a sealed ledger's statement.
pub fn start_key(sealed: &Sealed, trust: &dyn Trust, entry: &Entry) -> Option<Vec<u8>> {
    let author = entry.body.author as usize;
    if entry.body.epoch_id != sealed.view.epoch.0 || entry.body.kind != crate::frame::KEY || author >= sealed.view.len() {
        return None;
    }
    let record = <crate::proto::KeyRecord as prost::Message>::decode(entry.body.payload.as_slice()).ok()?;
    let machine = &sealed.view.charter.members[author];
    let vouched = voucher_message(&sealed.view.epoch, StartId(entry.body.start_id), &record.bus_public_key);
    let holds = record.start_id == entry.body.start_id
        && record.charter_sha256 == sealed.view.sha256
        && trust.chains(&record.leaf_certificate, &machine.ca_certificate, entry.body.wall_ms / 1000)
        && trust.leaf_signed(&record.leaf_certificate, &vouched, &record.voucher)
        && crate::crypto::verify(&record.bus_public_key, CTX_ENTRY, &entry.envelope.body, &entry.envelope.signature);
    holds.then_some(record.bus_public_key)
}

/// The swarm's questions of X.509 as the protocol asks them. The service
/// answers with this module's functions ([`X509`]); a simulated network
/// answers from its seed, with no certificate in it.
pub trait Trust {
    /// The fingerprint of the key in a CA certificate; `None` for bytes
    /// that are none.
    fn key_fp(&self, ca_certificate: &[u8]) -> Option<KeyFp>;
    /// Whether `leaf` chains to the key in `ca_certificate`, for server and
    /// client usage both, at `wall_secs`.
    fn chains(&self, leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> bool;
    /// The same of a certificate that may have been made after
    /// `wall_secs`: whether it chains and had not ended by then
    /// ([`candidate_since`]).
    fn chains_since(&self, leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> bool;
    /// Whether `signature` is the certificate's key's over `message`.
    fn leaf_signed(&self, leaf: &[u8], message: &[u8], signature: &[u8]) -> bool;
}

/// The answers of real certificates.
pub struct X509;

impl Trust for X509 {
    fn key_fp(&self, ca_certificate: &[u8]) -> Option<KeyFp> {
        key_fp(ca_certificate).ok()
    }

    fn chains(&self, leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> bool {
        candidate(leaf, ca_certificate, wall_secs).is_ok()
    }

    fn chains_since(&self, leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> bool {
        candidate_since(leaf, ca_certificate, wall_secs).is_ok()
    }

    fn leaf_signed(&self, leaf: &[u8], message: &[u8], signature: &[u8]) -> bool {
        leaf_signed(leaf, message, signature)
    }
}

impl<T: Trust + ?Sized> Trust for std::sync::Arc<T> {
    fn key_fp(&self, ca_certificate: &[u8]) -> Option<KeyFp> {
        (**self).key_fp(ca_certificate)
    }

    fn chains(&self, leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> bool {
        (**self).chains(leaf, ca_certificate, wall_secs)
    }

    fn chains_since(&self, leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> bool {
        (**self).chains_since(leaf, ca_certificate, wall_secs)
    }

    fn leaf_signed(&self, leaf: &[u8], message: &[u8], signature: &[u8]) -> bool {
        (**self).leaf_signed(leaf, message, signature)
    }
}

/// The key of this start's certificate, as the protocol uses it: it signs
/// a start's voucher and this machine's answer to a charter. The service
/// holds the key (the one its links are made with); the protocol is handed
/// this and never the key.
pub trait LeafKey {
    /// The certificate, in DER.
    fn certificate(&self) -> &[u8];
    /// The key's signature over `message`, as [`Trust::leaf_signed`] reads
    /// one; `None` when the key cannot sign.
    fn sign(&self, message: &[u8]) -> Option<Vec<u8>>;
}

impl<T: LeafKey + ?Sized> LeafKey for std::sync::Arc<T> {
    fn certificate(&self) -> &[u8] {
        (**self).certificate()
    }

    fn sign(&self, message: &[u8]) -> Option<Vec<u8>> {
        (**self).sign(message)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! Machines without certificates, for the tests of what stands above
    //! X.509: a "CA certificate" is a machine's name, a "certificate" names
    //! its machine, and a "signature" is a hash anyone can make who knows
    //! the certificate. What X.509 itself holds is this module's own tests.

    use super::{KeyFp, Trust};
    use sha2::{Digest, Sha256};

    pub(crate) struct FakeTrust;

    pub(crate) fn ca(machine: &str) -> Vec<u8> {
        format!("ca:{machine}").into_bytes()
    }

    /// The certificate of `machine`'s start number `start`.
    pub(crate) fn leaf(machine: &str, start: u64) -> Vec<u8> {
        format!("leaf:{machine}:{start}").into_bytes()
    }

    pub(crate) fn sign(leaf: &[u8], message: &[u8]) -> Vec<u8> {
        let mut hash = Sha256::new();
        hash.update(leaf);
        hash.update(message);
        hash.finalize().to_vec()
    }

    /// The fake certificate of a machine's start, with the key that signs
    /// as the fake trust reads signatures.
    pub(crate) struct FakeLeaf(pub(crate) Vec<u8>);

    impl super::LeafKey for FakeLeaf {
        fn certificate(&self) -> &[u8] {
            &self.0
        }

        fn sign(&self, message: &[u8]) -> Option<Vec<u8>> {
            Some(sign(&self.0, message))
        }
    }

    impl Trust for FakeTrust {
        fn key_fp(&self, ca_certificate: &[u8]) -> Option<KeyFp> {
            ca_certificate.starts_with(b"ca:").then(|| KeyFp(Sha256::digest(ca_certificate).into()))
        }

        fn chains(&self, leaf: &[u8], ca_certificate: &[u8], _wall_secs: u64) -> bool {
            let Some(machine) = ca_certificate.strip_prefix(b"ca:") else { return false };
            leaf.strip_prefix(b"leaf:").and_then(|rest| rest.strip_prefix(machine)).is_some_and(|rest| rest.starts_with(b":"))
        }

        fn chains_since(&self, leaf: &[u8], ca_certificate: &[u8], wall_secs: u64) -> bool {
            self.chains(leaf, ca_certificate, wall_secs)
        }

        fn leaf_signed(&self, leaf: &[u8], message: &[u8], signature: &[u8]) -> bool {
            sign(leaf, message) == signature
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! The CAs and certificates trustd would mint, for this crate's tests.

    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType, DnValue, ExtendedKeyUsagePurpose, GeneralSubtree,
        IsCa, KeyPair, KeyUsagePurpose, NameConstraints, SanType,
    };

    /// The middle of 2026, in seconds since 1970: inside every test
    /// certificate's dates.
    pub(crate) const NOW: u64 = 1_784_505_600;

    pub(crate) struct Ca {
        pub(crate) key: KeyPair,
        pub(crate) cert: Certificate,
    }

    impl Ca {
        pub(crate) fn der(&self) -> Vec<u8> {
            self.cert.der().to_vec()
        }

        /// The CA certificate issued again with the same key, admitting
        /// `names` as DNS names: what trustd does when the operator names
        /// the machine.
        pub(crate) fn issued_again(&self, names: &[&str]) -> Ca {
            Ca::with(clone_key(&self.key), names)
        }

        pub(crate) fn new(names: &[&str]) -> Ca {
            Ca::with(KeyPair::generate().unwrap(), names)
        }

        fn with(key: KeyPair, names: &[&str]) -> Ca {
            let mut params = CertificateParams::default();
            let mut dn = DistinguishedName::new();
            dn.push(DnType::CommonName, DnValue::Utf8String("embraOS Root CA".to_string()));
            dn.push(DnType::OrganizationName, DnValue::Utf8String("embraOS".to_string()));
            params.distinguished_name = dn;
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            params.not_before = rcgen::date_time_ymd(2026, 1, 1);
            params.not_after = rcgen::date_time_ymd(2036, 1, 1);
            if !names.is_empty() {
                params.name_constraints = Some(NameConstraints {
                    permitted_subtrees: names.iter().map(|n| GeneralSubtree::DnsName((*n).to_string())).collect(),
                    excluded_subtrees: Vec::new(),
                });
            }
            let cert = params.self_signed(&key).unwrap();
            Ca { key, cert }
        }

        /// A certificate of this CA's for `usages`, naming `names`, with
        /// its key.
        pub(crate) fn leaf(&self, usages: &[ExtendedKeyUsagePurpose], names: &[&str]) -> (Vec<u8>, KeyPair) {
            self.leaf_dated(usages, names, (2026, 1, 1), (2027, 1, 1))
        }

        pub(crate) fn leaf_dated(
            &self,
            usages: &[ExtendedKeyUsagePurpose],
            names: &[&str],
            from: (i32, u8, u8),
            to: (i32, u8, u8),
        ) -> (Vec<u8>, KeyPair) {
            let mut params = CertificateParams::default();
            let mut dn = DistinguishedName::new();
            dn.push(DnType::CommonName, DnValue::Utf8String("embra-swarmd".to_string()));
            params.distinguished_name = dn;
            params.is_ca = IsCa::NoCa;
            params.extended_key_usages = usages.to_vec();
            params.subject_alt_names = names.iter().map(|n| SanType::DnsName((*n).to_string().try_into().unwrap())).collect();
            params.not_before = rcgen::date_time_ymd(from.0, from.1, from.2);
            params.not_after = rcgen::date_time_ymd(to.0, to.1, to.2);
            let key = KeyPair::generate().unwrap();
            let cert = params.signed_by(&key, &self.cert, &self.key).unwrap();
            (cert.der().to_vec(), key)
        }

        /// The swarm service's certificate: both usages.
        pub(crate) fn peer(&self) -> (Vec<u8>, KeyPair) {
            self.leaf(&[ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth], &["localhost"])
        }

        /// The same, good from one day to another.
        pub(crate) fn peer_dated(&self, from: (i32, u8, u8), to: (i32, u8, u8)) -> (Vec<u8>, KeyPair) {
            self.leaf_dated(&[ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth], &["localhost"], from, to)
        }
    }

    fn clone_key(key: &KeyPair) -> KeyPair {
        KeyPair::try_from(key.serialize_der()).unwrap()
    }

    /// What a certificate's key signs with: ECDSA P-256 with SHA-256, the
    /// signature in ASN.1, as the service's TLS library signs.
    pub(crate) fn sign(key: &KeyPair, message: &[u8]) -> Vec<u8> {
        use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
        let rng = ring::rand::SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &key.serialize_der(), &rng).unwrap();
        pair.sign(&rng, message).unwrap().as_ref().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Ca, NOW, sign};
    use super::*;
    use rcgen::ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};

    /// A member's certificate chains to its machine's pinned key and to no
    /// other machine's, whatever it names.
    #[test]
    fn a_certificate_chains_to_the_key_its_machine_was_admitted_with_and_to_no_other() {
        let (mine, theirs) = (Ca::new(&["localhost", "embraos"]), Ca::new(&["localhost", "embraos"]));
        let pins = [Pin::of(&theirs.der()).unwrap(), Pin::of(&mine.der()).unwrap()];
        let (leaf, _key) = mine.peer();
        assert_eq!(verify(&leaf, &[], &pins, NOW), Ok(1), "the second pin is its machine's");
        assert_eq!(pins[1].fp(), key_fp(&mine.der()).unwrap());
        assert_ne!(pins[0].fp(), pins[1].fp(), "two machines, one subject, two keys");

        let stranger = Ca::new(&[]);
        let (strangers_leaf, _key) = stranger.peer();
        assert!(matches!(verify(&strangers_leaf, &[], &pins, NOW), Err(ChainError::NotVerified(_))), "a CA nobody admitted");
        assert!(matches!(verify(&leaf, &[], &[], NOW), Err(ChainError::NotVerified(_))), "no machine is admitted");
        assert!(matches!(verify(b"not DER", &[], &pins, NOW), Err(ChainError::NotACertificate(_))));
        assert!(matches!(key_fp(b"not DER"), Err(ChainError::NotACertificate(_))));
    }

    /// trustd issues a machine's CA certificate again, with the same key,
    /// when its operator names it; the certificates it signs afterwards
    /// carry the new name. The pin is the key: the fingerprint is the same
    /// before and after, and a pin made of the first certificate verifies a
    /// certificate signed after the second. Kept, the first certificate's
    /// name constraints would refuse it, which is why a pin drops them.
    #[test]
    fn a_ca_key_pinned_before_its_certificate_was_issued_again_still_verifies_its_certificates() {
        let first = Ca::new(&["localhost", "embraos"]);
        let again = first.issued_again(&["localhost", "embraos", "aspen"]);
        assert_eq!(key_fp(&first.der()), key_fp(&again.der()), "one key, two certificates");
        assert_ne!(first.der(), again.der());

        let (leaf, _key) = again.leaf(&[ServerAuth, ClientAuth], &["localhost", "aspen"]);
        let pin = Pin::of(&first.der()).unwrap();
        assert_eq!(verify(&leaf, &[], std::slice::from_ref(&pin), NOW), Ok(0));

        // The same verification with the first certificate's constraints kept.
        let der = CertificateDer::from(first.der());
        let constrained = anchor_from_trusted_cert(&der).unwrap().to_owned();
        assert!(constrained.name_constraints.is_some(), "the test's CA has constraints, as trustd's has");
        let leaf_der = CertificateDer::from(leaf.as_slice());
        let parsed = EndEntityCert::try_from(&leaf_der).unwrap();
        assert!(verifies(&parsed, &[], &constrained, NOW).is_err(), "`aspen` is outside the first certificate's names");
    }

    /// The swarm service's certificate is good for server and for client
    /// usage. The web console's, of the same CA, is for server usage alone,
    /// and a certificate for client usage alone is none either.
    #[test]
    fn a_certificate_for_one_usage_is_no_swarm_identity() {
        let ca = Ca::new(&["localhost"]);
        let pins = [Pin::of(&ca.der()).unwrap()];
        let (web, _key) = ca.leaf(&[ServerAuth], &["localhost"]);
        let (client, _key) = ca.leaf(&[ClientAuth], &["localhost"]);
        let (peer, _key) = ca.peer();
        assert!(matches!(verify(&web, &[], &pins, NOW), Err(ChainError::NotVerified(_))), "the web console's certificate");
        assert!(matches!(verify(&client, &[], &pins, NOW), Err(ChainError::NotVerified(_))));
        assert_eq!(verify(&peer, &[], &pins, NOW), Ok(0));
    }

    /// A certificate is good between its two dates, by the clock of the
    /// machine that verifies.
    #[test]
    fn a_certificate_is_good_between_its_dates_by_the_verifiers_clock() {
        let ca = Ca::new(&["localhost"]);
        let pins = [Pin::of(&ca.der()).unwrap()];
        let (ended, _key) = ca.leaf_dated(&[ServerAuth, ClientAuth], &["localhost"], (2026, 1, 1), (2026, 2, 1));
        let (to_come, _key) = ca.leaf_dated(&[ServerAuth, ClientAuth], &["localhost"], (2027, 1, 1), (2028, 1, 1));
        for (leaf, what) in [(&ended, "ended"), (&to_come, "not begun")] {
            let Err(ChainError::Dates(why)) = verify(leaf, &[], &pins, NOW) else { panic!("{what}: refused for its dates") };
            assert!(why.contains("Expired") || why.contains("NotValidYet"), "{what}: {why}");
        }
        assert_eq!(verify(&ended, &[], &pins, NOW - 190 * 86_400), Ok(0), "good by a clock inside its dates");

        // A certificate of another machine's CA whose dates do not hold is
        // one that chains to no admitted key, and its dates are not why.
        // The verifier looks at the dates before it looks for the issuer,
        // so its word was "dates" for any such certificate: whatever
        // answered at a member's place with a certificate not yet good made
        // that member's row say that one of the two clocks is off (the
        // second look at the swarm, 2026-12-17).
        let other = Ca::new(&["localhost"]);
        let (theirs_ended, _key) = other.leaf_dated(&[ServerAuth, ClientAuth], &["localhost"], (2026, 1, 1), (2026, 2, 1));
        let (theirs_to_come, _key) = other.leaf_dated(&[ServerAuth, ClientAuth], &["localhost"], (2027, 1, 1), (2028, 1, 1));
        for (leaf, what) in [(&theirs_ended, "ended"), (&theirs_to_come, "not begun")] {
            assert!(matches!(verify(leaf, &[], &pins, NOW), Err(ChainError::NotVerified(_))), "{what}: {:?}", verify(leaf, &[], &pins, NOW));
        }
        // Among several pins, the one it chains to is found whatever the order.
        let both = [Pin::of(&other.der()).unwrap(), Pin::of(&ca.der()).unwrap()];
        assert!(matches!(verify(&ended, &[], &both, NOW), Err(ChainError::Dates(_))));
        assert!(matches!(verify(&theirs_to_come, &[], &both, NOW), Err(ChainError::Dates(_))));
    }

    /// A certificate that was made after a moment had not ended by it: it
    /// is read at its own first moment. One that ended before the moment
    /// is refused for its dates, and another machine's for its key,
    /// whatever its dates.
    #[test]
    fn a_certificate_made_after_a_moment_is_read_at_its_own_first() {
        let ca = Ca::new(&["localhost"]);
        let other = Ca::new(&["localhost"]);
        let dated = |ca: &Ca, from, to| ca.leaf_dated(&[ServerAuth, ClientAuth], &["localhost"], from, to).0;
        let within = dated(&ca, (2026, 1, 1), (2027, 1, 1));
        let later = dated(&ca, (2027, 1, 1), (2028, 1, 1));
        let ended = dated(&ca, (2026, 1, 1), (2026, 2, 1));
        assert!(candidate_since(&within, &ca.der(), NOW).is_ok(), "inside its dates, as `candidate` reads it");
        assert!(matches!(candidate(&later, &ca.der(), NOW), Err(ChainError::Dates(_))), "by the moment itself it is not begun");
        assert_eq!(candidate_since(&later, &ca.der(), NOW).map(|pin| pin.fp), Ok(key_fp(&ca.der()).unwrap()), "read at its own first moment");
        assert!(matches!(candidate_since(&ended, &ca.der(), NOW), Err(ChainError::Dates(_))), "it had ended by then");
        for theirs in [dated(&other, (2027, 1, 1), (2028, 1, 1)), dated(&other, (2026, 1, 1), (2027, 1, 1))] {
            assert!(matches!(candidate_since(&theirs, &ca.der(), NOW), Err(ChainError::NotVerified(_))), "another machine's");
        }
        // Server usage alone is no swarm identity, at its first moment as at any.
        let (server_only, _key) = ca.leaf_dated(&[ServerAuth], &["localhost"], (2027, 1, 1), (2028, 1, 1));
        assert!(candidate_since(&server_only, &ca.der(), NOW).is_err());
        assert!(matches!(candidate_since(b"not DER", &ca.der(), NOW), Err(ChainError::NotACertificate(_))));
        assert!(X509.chains_since(&later, &ca.der(), NOW) && !X509.chains(&later, &ca.der(), NOW) && !X509.chains_since(&ended, &ca.der(), NOW));
    }

    /// Every embraOS CA has the same subject, so the pins of an epoch's
    /// members differ by their keys alone: the right one is found among
    /// sixteen.
    #[test]
    fn the_right_machine_is_found_among_sixteen_with_one_subject() {
        let cas: Vec<Ca> = (0..crate::MAX_MEMBERS).map(|_| Ca::new(&["localhost"])).collect();
        let pins: Vec<Pin> = cas.iter().map(|ca| Pin::of(&ca.der()).unwrap()).collect();
        for index in [0, 7, 15] {
            let (leaf, _key) = cas[index].peer();
            assert_eq!(verify(&leaf, &[], &pins, NOW), Ok(index));
        }
    }

    /// A machine that is not admitted shows its certificate and its CA's:
    /// they hold together when the first is signed with the key in the
    /// second, and the fingerprint that comes back is that key's.
    #[test]
    fn a_candidates_certificate_and_ca_hold_together_or_it_is_refused() {
        let (ca, other) = (Ca::new(&["localhost"]), Ca::new(&["localhost"]));
        let (leaf, _key) = ca.peer();
        let pin = candidate(&leaf, &ca.der(), NOW).expect("its own CA");
        assert_eq!(pin.fp(), key_fp(&ca.der()).unwrap());
        assert!(matches!(candidate(&leaf, &other.der(), NOW), Err(ChainError::NotVerified(_))), "a CA that did not sign it");
        let (web, _key) = ca.leaf(&[ServerAuth], &["localhost"]);
        assert!(candidate(&web, &ca.der(), NOW).is_err(), "and both usages, as for a member");
        assert!(matches!(candidate(&leaf, b"not DER", NOW), Err(ChainError::NotACertificate(_))));
    }

    /// The voucher is the certificate's key's signature over the epoch, the
    /// start and the start's bus key: it holds for those and no others, and
    /// for that certificate alone.
    #[test]
    fn a_voucher_is_the_certificates_keys_over_this_epoch_this_start_and_this_bus_key() {
        let ca = Ca::new(&["localhost"]);
        let (leaf, key) = ca.peer();
        let (other_leaf, _other_key) = ca.peer();
        let (epoch, start, bus_key) = (EpochId([4; 16]), StartId(77), [9u8; 32]);
        let message = voucher_message(&epoch, start, &bus_key);
        let voucher = sign(&key, &message);

        assert!(leaf_signed(&leaf, &message, &voucher));
        assert!(!leaf_signed(&other_leaf, &message, &voucher), "another certificate's key did not sign it");
        assert!(!leaf_signed(&leaf, &voucher_message(&EpochId([5; 16]), start, &bus_key), &voucher), "another epoch");
        assert!(!leaf_signed(&leaf, &voucher_message(&epoch, StartId(78), &bus_key), &voucher), "another start");
        assert!(!leaf_signed(&leaf, &voucher_message(&epoch, start, &[8u8; 32]), &voucher), "another bus key");
        assert!(!leaf_signed(b"not DER", &message, &voucher));
        assert!(message.starts_with(CTX_BUS_KEY));
    }
}
