//! PKI management for embraOS.
//!
//! Generates a Root CA and service certificates for mTLS.
//! All PKI material is stored on the STATE partition.

use anyhow::{Context, Result};
use embra_boot::names::{CaSet, CA_ID_FILE, CA_NAMES_FILE, PRIVATE_V4, PRIVATE_V6};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CidrSubnet, DistinguishedName, DnType, DnValue, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    KeyPair, KeyUsagePurpose, NameConstraints, SanType, SerialNumber,
};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

// What the OS mints, for which service and role, is one table
// (`embra_common::tls::IDENTITIES`): a certificate between the services on
// loopback names the service under `localhost` and holds at any clock, the
// swarm service's links' names `swarm-link.localhost` alone, and the web
// console's, which a browser verifies, names this machine
// (`embra_boot::names::leaf_names`): the RPC fills the names in, refuses a listed one the machine does not hold
// (`main.rs::requested`), and the Root CA's name constraints ([`ca_params`])
// keep its key from signing for a name or an address outside `localhost`,
// the machine's name and the private ranges, whoever holds the key.

/// How far before the clock's reading a certificate begins: a browser whose
/// clock is a little behind this machine's does not find it "not valid yet".
const DATED_BACK: time::Duration = time::Duration::hours(1);
const CA_VALID: time::Duration = time::Duration::days(3650);
const LEAF_VALID: time::Duration = time::Duration::days(365);

/// How long a certificate holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Validity {
    /// From an hour before the clock's reading to a year after it: what a
    /// browser or another machine verifies by its own clock.
    Year,
    /// From 1970-01-01 to 9999-12-31: a certificate between the OS's
    /// services on loopback, which a clock that is wrong at boot must not
    /// stop. A year before 1970 is refused by rustls-webpki.
    Always,
}

/// The two ends of [`Validity::Always`].
fn always() -> (time::OffsetDateTime, time::OffsetDateTime) {
    let until = time::OffsetDateTime::from_unix_timestamp(253_402_300_799).expect("9999-12-31T23:59:59Z is a time");
    (time::OffsetDateTime::UNIX_EPOCH, until)
}

/// The Root CA's parameters, one definition for a fresh install
/// (`generate_ca`), for every reboot (`load_ca`, which signs the issuer
/// again from the stored key) and for a certificate issued again
/// (`reissue`): the issuer identity cannot drift between them (#41). The
/// validity window and the serial are the caller's.
///
/// The name constraints (#10) are the set's: none for an authority from
/// before them, and for every other one `localhost`, the default name, the
/// operator's name when there is one, and the loopback and private address
/// ranges. A public name or address is in no set. A limit to one label
/// admits every name under it as well, and an operator may name a machine
/// like a public domain (`studio`, `dev`), so what stands under the
/// operator's name is excluded (a leading dot: the names under it and not
/// the name itself). Under `localhost` stand the services' own names.
fn ca_params(set: &CaSet) -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, DnValue::Utf8String("embraOS Root CA".to_string()));
    dn.push(DnType::OrganizationName, DnValue::Utf8String("embraOS".to_string()));
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.name_constraints = match set {
        CaSet::Unconstrained => None,
        CaSet::Private { hostname, .. } => Some(NameConstraints {
            permitted_subtrees: set
                .permitted_names()
                .into_iter()
                .map(GeneralSubtree::DnsName)
                .chain(PRIVATE_V4.iter().map(|(net, bits)| GeneralSubtree::IpAddress(CidrSubnet::from_addr_prefix(IpAddr::V4(*net), *bits))))
                .chain(PRIVATE_V6.iter().map(|(net, bits)| GeneralSubtree::IpAddress(CidrSubnet::from_addr_prefix(IpAddr::V6(*net), *bits))))
                .collect(),
            excluded_subtrees: hostname.iter().map(|name| GeneralSubtree::DnsName(format!(".{name}"))).collect(),
        }),
    };
    params
}

/// A serial of its own for every certificate: rcgen's default is derived
/// from the key alone, so two certificates of one key (the authority's,
/// issued again) would share it. Sixteen bytes of a hash over the key and
/// the moment, positive.
fn serial_for(public_key: &[u8], at: time::OffsetDateTime) -> ([u8; 16], SerialNumber) {
    let mut hash = Sha256::new();
    hash.update(public_key);
    hash.update(at.unix_timestamp_nanos().to_be_bytes());
    let digest = hash.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[0] &= 0x7f;
    (bytes, SerialNumber::from_slice(&bytes))
}

/// The DER of the first certificate in a PEM text.
fn first_certificate(pem: &[u8]) -> Option<Vec<u8>> {
    use rustls_pki_types::pem::PemObject;
    rustls_pki_types::CertificateDer::from_pem_slice(pem).ok().map(|der| der.to_vec())
}

/// Whether a certificate carries the name constraints extension: its
/// object identifier (2.5.29.30) as DER encodes it, looked for in the
/// certificate's bytes. trustd parses no X.509; the five bytes do not occur
/// by chance in a certificate of this size.
fn has_name_constraints(der: &[u8]) -> bool {
    const NAME_CONSTRAINTS_OID: [u8; 5] = [0x06, 0x03, 0x55, 0x1d, 0x1e];
    der.windows(NAME_CONSTRAINTS_OID.len()).any(|w| w == NAME_CONSTRAINTS_OID)
}

/// The file a write of `path` is made in.
fn beside(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    path.with_file_name(format!(".{name}.tmp-{}", std::process::id()))
}

/// Writes `bytes` to `path` whole: a temporary file beside it, created
/// exclusively with `mode`, written, synced and renamed into place. One
/// that a power cut left there goes first: trustd often has the same
/// process id at every boot, and a boot whose authority cannot be written
/// halts.
fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    let tmp = beside(path);
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let result = (|| -> Result<()> {
        let mut f = options.open(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path).with_context(|| format!("rename {} into place", tmp.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// What a certificate is for: its common name, the names and addresses it
/// carries, and the ends of a connection it is good for.
struct Subject<'a> {
    common_name: &'a str,
    dns: &'a [String],
    ips: &'a [IpAddr],
    server: bool,
    client: bool,
}

/// A certificate for `subject` with a key of its own, signed by `authority`.
fn signed(authority: &Certificate, authority_key: &KeyPair, subject: &Subject<'_>, validity: Validity) -> Result<Minted> {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, DnValue::Utf8String(subject.common_name.to_string()));
    dn.push(DnType::OrganizationName, DnValue::Utf8String("embraOS".to_string()));
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;

    // Set key usages based on role
    let mut extended_usages = Vec::new();
    if subject.server {
        extended_usages.push(ExtendedKeyUsagePurpose::ServerAuth);
    }
    if subject.client {
        extended_usages.push(ExtendedKeyUsagePurpose::ClientAuth);
    }
    params.extended_key_usages = extended_usages;

    // SANs
    let mut sans = Vec::new();
    for dns in subject.dns {
        sans.push(SanType::DnsName(dns.clone().try_into()?));
    }
    sans.extend(subject.ips.iter().map(|ip| SanType::IpAddress(*ip)));
    params.subject_alt_names = sans;

    let key = KeyPair::generate()?;
    let now = time::OffsetDateTime::now_utc();
    let (not_before, not_after) = match validity {
        Validity::Year => (now - DATED_BACK, now + LEAF_VALID),
        Validity::Always => always(),
    };
    params.not_before = not_before;
    params.not_after = not_after;
    let (bytes, number) = serial_for(&key.public_key_der(), now);
    params.serial_number = Some(number);
    let cert = params.signed_by(&key, authority, authority_key)?;
    Ok(Minted {
        cert_pem: cert.pem().into_bytes(),
        key_pem: key.serialize_pem().into_bytes(),
        serial: bytes.iter().map(|b| format!("{b:02x}")).collect(),
        expires_at: not_after.unix_timestamp(),
    })
}

/// Whether a service's certificate under this authority is one the other
/// services take ([`embra_common::tls::verify_service`]): what an authority
/// has to pass before it takes another's place.
fn tried(authority: &Certificate, key: &KeyPair) -> Result<()> {
    use embra_common::tls::{Authority, Identity, TRUST_SERVICE, name_of, verify_service};
    let subject = Subject { common_name: TRUST_SERVICE, dns: &[name_of(TRUST_SERVICE)], ips: &[], server: true, client: true };
    let minted = signed(authority, key, &subject, Validity::Always)?;
    verify_service(&Authority::from_pem(authority.pem().as_bytes())?, &Identity::from_pem(&minted.cert_pem, &minted.key_pem)?, TRUST_SERVICE)?;
    Ok(())
}

/// Whether the certificate on disk is the key's beside it: what the key
/// signs verifies under it. A directory put together from two (one file
/// restored beside another machine's) would have the services handed one
/// authority and their certificates signed by another, and none would take
/// the other.
fn is_the_keys(cert_pem: &[u8], set: &CaSet, key: Option<&KeyPair>) -> bool {
    use embra_common::tls::{Authority, Identity, TRUST_SERVICE, name_of, verify_service};
    let Some(key) = key else { return false };
    let verified = || -> Result<()> {
        let subject = Subject { common_name: TRUST_SERVICE, dns: &[name_of(TRUST_SERVICE)], ips: &[], server: true, client: true };
        let minted = signed(&ca_params(set).self_signed(key)?, key, &subject, Validity::Always)?;
        verify_service(&Authority::from_pem(cert_pem)?, &Identity::from_pem(&minted.cert_pem, &minted.key_pem)?, TRUST_SERVICE)?;
        Ok(())
    };
    verified().is_ok()
}

/// A certificate trustd minted, with what the caller needs to know of it.
pub struct Minted {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
    /// The serial, in hex.
    pub serial: String,
    /// When the certificate ends, in seconds after the epoch.
    pub expires_at: i64,
}

pub struct PKIManager {
    pki_dir: PathBuf,
    ca_cert: Option<Certificate>,
    ca_key: Option<KeyPair>,
    /// Stored separately for distribution — ca_cert.pem() is only available
    /// when the cert was just generated, so we persist the PEM.
    ca_cert_pem_bytes: Option<Vec<u8>>,
    /// What the certificate on disk permits its key to sign.
    set: CaSet,
}

impl PKIManager {
    pub fn new(pki_dir: PathBuf) -> Self {
        Self { pki_dir, ca_cert: None, ca_key: None, ca_cert_pem_bytes: None, set: CaSet::Private { hostname: None, local: None } }
    }

    /// What the authority's certificate permits.
    pub fn set(&self) -> &CaSet {
        &self.set
    }

    /// Initialize PKI — load the existing CA or generate a new one, record
    /// its key's fingerprint, then make sure the operator's name for the
    /// machine, and its name under `.local` while mDNS is on, are names it
    /// may sign.
    pub fn init(&mut self, operator_hostname: Option<&str>, mdns: bool) -> Result<()> {
        std::fs::create_dir_all(&self.pki_dir)?;

        let ca_cert_path = self.pki_dir.join("ca.crt");
        let ca_key_path = self.pki_dir.join("ca.key");

        if ca_cert_path.exists() && ca_key_path.exists() {
            info!("Loading existing CA from {}", self.pki_dir.display());
            self.load_ca(&ca_cert_path, &ca_key_path)?;
        } else {
            info!("Generating new Root CA");
            self.generate_ca()?;
            self.save_ca(&ca_cert_path, &ca_key_path)?;
        }
        self.record_id()?;
        self.admit(operator_hostname, mdns)?;
        Ok(())
    }

    /// The fingerprint of the authority's key, as [`CA_ID_FILE`] holds it:
    /// SHA-256 over its SubjectPublicKeyInfo, which is the swarm's id of the
    /// machine (`embra_swarm::chain::key_fp`). `None` before `init`.
    pub fn ca_id(&self) -> Option<String> {
        let key = self.ca_key.as_ref()?;
        Some(embra_boot::names::ca_id_text(&Sha256::digest(key.public_key_der()).into()))
    }

    /// Writes the fingerprint beside the authority, at every start: the
    /// brain and embrad read it to name a machine nobody named under
    /// `.local`, and neither hashes.
    fn record_id(&self) -> Result<()> {
        let id = self.ca_id().ok_or_else(|| anyhow::anyhow!("CA not initialized"))?;
        write_atomic(&self.pki_dir.join(CA_ID_FILE), format!("{id}\n").as_bytes(), 0o644)
    }

    fn generate_ca(&mut self) -> Result<()> {
        let set = CaSet::Private { hostname: None, local: None };
        let key_pair = KeyPair::generate()?;
        let now = time::OffsetDateTime::now_utc();
        let mut params = ca_params(&set);
        // 10 year validity for the CA
        params.not_before = now - DATED_BACK;
        params.not_after = now + CA_VALID;
        params.serial_number = Some(serial_for(&key_pair.public_key_der(), now).1);
        let cert = params.self_signed(&key_pair)?;

        self.ca_cert_pem_bytes = Some(cert.pem().into_bytes());
        self.ca_cert = Some(cert);
        self.ca_key = Some(key_pair);
        self.set = set;

        info!("Root CA generated");
        Ok(())
    }

    fn load_ca(&mut self, cert_path: &Path, key_path: &Path) -> Result<()> {
        let key_pem = std::fs::read_to_string(key_path).context("Failed to read CA key")?;
        let key_pair = KeyPair::from_pem(&key_pem).context("Failed to parse CA key")?;
        let cert_pem = std::fs::read(cert_path).context("Failed to read CA cert")?;
        self.ca_key = Some(key_pair);

        // What the certificate permits is in the record beside it. An
        // authority from before the record has none: one without name
        // constraints signs anything and is left as it is; one with them is
        // limited to the names of QEMU's own network and is issued again,
        // once, with its key, for the names a machine on a network has. So
        // is one whose record holds a name this release does not take: it
        // was made for that name (digits alone, under which nothing
        // verifies).
        match CaSet::read(&self.pki_dir) {
            Some(set) if !is_the_keys(&cert_pem, &set, self.ca_key.as_ref()) => {
                warn!("{} is not the certificate of the key beside it: issued again from the key", cert_path.display());
                self.reissue(set)?;
            }
            Some(set) => {
                self.set = set;
                self.ca_cert_pem_bytes = Some(cert_pem);
            }
            None => match first_certificate(&cert_pem) {
                Some(der) if !has_name_constraints(&der) => {
                    self.set = CaSet::Unconstrained;
                    self.ca_cert_pem_bytes = Some(cert_pem);
                    write_atomic(&self.pki_dir.join(CA_NAMES_FILE), self.set.to_text().as_bytes(), 0o644)?;
                    info!("The CA is from before the name constraints: it signs any name and stays as it is");
                }
                Some(_) => {
                    info!("The CA's certificate has limits that no record this release takes describes: it is issued again, with its key, for localhost, the machine's name and the private address ranges");
                    self.reissue(CaSet::Private { hostname: None, local: None })?;
                }
                None => {
                    warn!("{} holds no certificate that can be read: issued again from its key", cert_path.display());
                    self.reissue(CaSet::Private { hostname: None, local: None })?;
                }
            },
        }

        // To sign new certs with a loaded CA, we reconstruct the CA params
        // and re-self-sign with the loaded key. This produces a Certificate
        // object usable as an issuer in signed_by(). rcgen 0.13 has no
        // load-a-certificate-as-issuer path; the one `ca_params` keeps the
        // issuer identity the same on a fresh install and on every reboot.
        if self.ca_cert.is_none() {
            let key = self.ca_key.as_ref().ok_or_else(|| anyhow::anyhow!("CA not initialized"))?;
            self.ca_cert = Some(ca_params(&self.set).self_signed(key).context("Failed to reconstruct CA certificate from loaded key")?);
        }

        info!("CA loaded from {}", self.pki_dir.display());
        Ok(())
    }

    /// The certificate, the key and the record of what the certificate
    /// permits, each written whole: to a temporary file beside its place,
    /// created with its final mode (the key is 0600 from its first byte,
    /// never at the umask and then restricted, #31), synced and renamed
    /// over. A boot that stops between the first two leaves one file at
    /// most, and `init` generates both again; one that stops before the
    /// record finds a certificate with constraints and no record, and
    /// issues it again.
    fn save_ca(&self, cert_path: &Path, key_path: &Path) -> Result<()> {
        if let (Some(cert_pem), Some(key)) = (&self.ca_cert_pem_bytes, &self.ca_key) {
            write_atomic(cert_path, cert_pem, 0o644)?;
            write_atomic(key_path, key.serialize_pem().as_bytes(), 0o600)?;
            write_atomic(&self.pki_dir.join(CA_NAMES_FILE), self.set.to_text().as_bytes(), 0o644)?;
            info!("CA saved to {}", self.pki_dir.display());
        }
        Ok(())
    }

    /// The authority's certificate issued again for another set
    /// ([`Self::issued_for`]) and put in place ([`Self::put`]).
    fn reissue(&mut self, set: CaSet) -> Result<()> {
        let (cert, pem) = self.issued_for(&set)?;
        self.put(set, cert, pem)
    }

    /// An authority's certificate for another set, with the key it has: the
    /// same subject and the same key, so every certificate it signed still
    /// chains, and a serial of its own. It is tried on a service's
    /// certificate ([`tried`]) before anything is written.
    fn issued_for(&self, set: &CaSet) -> Result<(Certificate, Vec<u8>)> {
        let key = self.ca_key.as_ref().ok_or_else(|| anyhow::anyhow!("CA not initialized"))?;
        let now = time::OffsetDateTime::now_utc();
        let mut params = ca_params(set);
        params.not_before = now - DATED_BACK;
        params.not_after = now + CA_VALID;
        params.serial_number = Some(serial_for(&key.public_key_der(), now).1);
        let cert = params.self_signed(key).context("Failed to issue the CA certificate again")?;
        tried(&cert, key).context("a service's certificate does not verify under the CA certificate issued again")?;
        let pem = cert.pem().into_bytes();
        Ok((cert, pem))
    }

    /// The certificate first, then the record: a stop between the two is a
    /// certificate with constraints and a record that says less than it
    /// permits, or none, and the next start issues it again.
    fn put(&mut self, set: CaSet, cert: Certificate, pem: Vec<u8>) -> Result<()> {
        write_atomic(&self.pki_dir.join("ca.crt"), &pem, 0o644)?;
        write_atomic(&self.pki_dir.join(CA_NAMES_FILE), set.to_text().as_bytes(), 0o644)?;
        self.ca_cert_pem_bytes = Some(pem);
        self.ca_cert = Some(cert);
        self.set = set;
        Ok(())
    }

    /// The operator's name for the machine, and while mDNS is on its name
    /// under `.local`, made names the authority may sign: the set they want
    /// is worked out once, and the certificate issued again once when its
    /// constraints do not admit them. `true` when it was. A browser that
    /// imported the certificate imports it again; one that holds the former
    /// one keeps the former limits. A name taken away later stays admitted,
    /// and so does the `.local` name when mDNS is switched off: nothing is
    /// issued for a name that is no longer used. An authority without limits
    /// admits every name and is left as it is.
    pub fn admit(&mut self, operator_hostname: Option<&str>, mdns: bool) -> Result<bool> {
        let CaSet::Private { hostname, local } = &self.set else { return Ok(false) };
        let operator = operator_hostname.filter(|n| embra_boot::net::hostname_ok(n));
        let wanted_host = match operator {
            Some(name) if !self.set.admits_name(name) => Some(name.to_string()),
            _ => hostname.clone(),
        };
        let wanted_local = match mdns.then(|| embra_boot::names::local_name(operator, self.ca_id().as_deref())).flatten() {
            Some(name) if !self.set.admits_name(&name) => Some(name),
            _ => local.clone(),
        };
        let wanted = CaSet::Private { hostname: wanted_host, local: wanted_local };
        if wanted == self.set {
            return Ok(false);
        }
        self.replace(wanted)
    }

    /// Puts an authority for `wanted` in the place of the one that stands;
    /// `true` when it did. One under which a service's certificate does not
    /// verify is logged and not used: a name nobody knew to do that costs
    /// the machine that name on its certificate, and not its next boot.
    fn replace(&mut self, wanted: CaSet) -> Result<bool> {
        let named = wanted.permitted_names().into_iter().filter(|name| !self.set.admits_name(name)).collect::<Vec<_>>().join(" and ");
        let (cert, pem) = match self.issued_for(&wanted) {
            Ok(made) => made,
            Err(e) => {
                warn!("The CA certificate stays as it is, and the web console's certificate goes without {named}: {e:#}");
                return Ok(false);
            }
        };
        info!("The CA certificate is issued again, with its key, to admit {named}");
        self.put(wanted, cert, pem)?;
        Ok(true)
    }

    /// A certificate of a year, as the tests mint one.
    #[cfg(test)]
    pub fn generate_service_cert(&self, common_name: &str, san_dns: &[String], san_ip: &[IpAddr], is_server: bool, is_client: bool) -> Result<Minted> {
        self.mint(common_name, san_dns, san_ip, is_server, is_client, Validity::Year)
    }

    /// Generate a service certificate signed by the CA, with the names
    /// given. The names are the RPC's (`main.rs`): the service's own name
    /// under `localhost`, or this machine's own by its gate
    /// (`main.rs::requested`) and, under a constrained CA, by its name
    /// constraints; this function signs what it is given. A certificate of
    /// a year begins an hour before the clock's reading and ends a year
    /// after it; one between the services runs from 1970 to 9999
    /// ([`Validity`]).
    pub fn mint(&self, common_name: &str, san_dns: &[String], san_ip: &[IpAddr], is_server: bool, is_client: bool, validity: Validity) -> Result<Minted> {
        let ca_key = self.ca_key.as_ref().ok_or_else(|| anyhow::anyhow!("CA not initialized"))?;
        let ca_cert = self.ca_cert.as_ref().ok_or_else(|| anyhow::anyhow!("CA cert not available"))?;
        let subject = Subject { common_name, dns: san_dns, ips: san_ip, server: is_server, client: is_client };
        let minted = signed(ca_cert, ca_key, &subject, validity)?;
        debug!("Generated certificate for {}", common_name);
        Ok(minted)
    }

    /// Get the CA certificate PEM for distribution to clients.
    pub fn ca_cert_pem(&self) -> Result<Vec<u8>> {
        if let Some(pem) = &self.ca_cert_pem_bytes {
            Ok(pem.clone())
        } else {
            // Fall back to reading from disk
            let path = self.pki_dir.join("ca.crt");
            Ok(std::fs::read(&path).context("Failed to read CA cert")?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use std::sync::Arc;
    use std::time::Duration;

    fn temp_pki(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-trustd-pki-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn ips(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    /// The power can go between a write and its rename, and trustd has the
    /// same process id at the next boot as a rule. What was left there is no
    /// reason to end, which halts the machine.
    #[test]
    fn a_file_a_power_cut_left_beside_its_place_stops_no_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_pki("left-behind");
        std::fs::create_dir_all(&dir).unwrap();
        let place = dir.join("ca.id");
        std::fs::write(beside(&place), "half a fing").unwrap();
        write_atomic(&place, b"the whole fingerprint", 0o600).unwrap();
        assert_eq!(std::fs::read(&place).unwrap(), b"the whole fingerprint");
        assert_eq!(place.metadata().unwrap().permissions().mode() & 0o777, 0o600, "by the mode asked for, not the leftover's");
        assert!(!beside(&place).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    /// A verifier that trusts one CA certificate and nothing else, as a
    /// browser that imported it does: the chain, the names, the dates and
    /// the CA's name constraints.
    fn trusting(ca_pem: &[u8]) -> Arc<rustls::client::WebPkiServerVerifier> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(ca_pem).unwrap()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build().unwrap()
    }

    fn verifies(verifier: &rustls::client::WebPkiServerVerifier, leaf_pem: &[u8], name: &str, at: UnixTime) -> Result<(), rustls::Error> {
        let leaf = CertificateDer::from_pem_slice(leaf_pem).unwrap();
        verifier.verify_server_cert(&leaf, &[], &ServerName::try_from(name.to_string()).unwrap(), &[], at).map(|_| ())
    }

    /// The serial of a certificate, read from its DER: the first INTEGER of
    /// the to-be-signed part, after the version when there is one.
    fn serial_of(pem: &[u8]) -> Vec<u8> {
        fn tlv(b: &[u8]) -> (u8, &[u8], &[u8]) {
            let (len, header) = if b[1] < 0x80 {
                (usize::from(b[1]), 2)
            } else {
                let n = usize::from(b[1] & 0x7f);
                (b[2..2 + n].iter().fold(0usize, |a, x| a << 8 | usize::from(*x)), 2 + n)
            };
            (b[0], &b[header..header + len], &b[header + len..])
        }
        let der = first_certificate(pem).unwrap();
        let (_, certificate, _) = tlv(&der);
        let (_, to_be_signed, _) = tlv(certificate);
        let (tag, first, rest) = tlv(to_be_signed);
        if tag == 0xa0 { tlv(rest).1.to_vec() } else { first.to_vec() }
    }

    /// A CA as an instance from before this change has it: the key, the
    /// certificate and no record. `constrained` is the set of v0.23.0 and
    /// v0.24.0 (the names of QEMU's own network); without it, the CA of the
    /// releases before.
    fn ca_from_before(dir: &Path, constrained: bool) -> (Vec<u8>, Vec<u8>) {
        ca_permitting(dir, constrained.then_some(["localhost", "embraos", "buildroot"].as_slice()))
    }

    /// A CA whose certificate permits these names and nothing is excluded
    /// from under them, without a record; with no names, one without limits.
    fn ca_permitting(dir: &Path, permitted: Option<&[&str]>) -> (Vec<u8>, Vec<u8>) {
        std::fs::create_dir_all(dir).unwrap();
        let key = KeyPair::generate().unwrap();
        let mut params = ca_params(&CaSet::Unconstrained);
        if let Some(permitted) = permitted {
            params.name_constraints = Some(NameConstraints {
                permitted_subtrees: permitted
                    .iter()
                    .map(|n| GeneralSubtree::DnsName(n.to_string()))
                    .chain(["127.0.0.1", "10.0.2.15"].iter().map(|a| GeneralSubtree::IpAddress(CidrSubnet::from_addr_prefix(a.parse().unwrap(), 32))))
                    .collect(),
                excluded_subtrees: vec![],
            });
        }
        params.not_before = time::OffsetDateTime::now_utc();
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(3650);
        let cert = params.self_signed(&key).unwrap();
        let (cert_pem, key_pem) = (cert.pem().into_bytes(), key.serialize_pem().into_bytes());
        std::fs::write(dir.join("ca.crt"), &cert_pem).unwrap();
        std::fs::write(dir.join("ca.key"), &key_pem).unwrap();
        (cert_pem, key_pem)
    }

    /// The key is 0600 from its creation, the three files are written whole
    /// (no temporary file stays behind), a second manager over the same
    /// directory loads what the first wrote byte for byte, and the loaded
    /// CA signs a service certificate (#31, #52).
    #[cfg(unix)]
    #[test]
    fn the_ca_key_is_private_from_its_first_byte_and_a_reload_keeps_the_pair() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_pki("mode");
        let mut first = PKIManager::new(dir.clone());
        first.init(None, false).expect("a fresh CA");
        let key = dir.join("ca.key");
        let cert = dir.join("ca.crt");
        assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&cert).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap(), "set=private.v1\n");
        let listed: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(listed.iter().all(|n| !n.contains(".tmp-")), "{listed:?}");
        let key_bytes = std::fs::read(&key).unwrap();
        let cert_bytes = std::fs::read(&cert).unwrap();

        let mut second = PKIManager::new(dir.clone());
        second.init(None, false).expect("the CA loads");
        assert_eq!(std::fs::read(&key).unwrap(), key_bytes);
        assert_eq!(std::fs::read(&cert).unwrap(), cert_bytes, "a CA with its record is never issued again by a reload");
        assert_eq!(second.ca_cert_pem().unwrap(), cert_bytes);
        let minted = second.generate_service_cert("embra-apid", &names(&["embra-apid"]), &ips(&["127.0.0.1"]), true, false).expect("the loaded CA signs");
        assert!(String::from_utf8_lossy(&minted.cert_pem).contains("BEGIN CERTIFICATE"));
        assert!(String::from_utf8_lossy(&minted.key_pem).contains("PRIVATE KEY"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What trustd mints verifies the way a client verifies it (#31; #52
    /// item 5): a server certificate chains to the first-boot `ca.crt` and
    /// carries the names asked for and the server usage; a client
    /// certificate carries the client usage and not the server one; a name
    /// that was not asked for does not verify; a certificate of another CA
    /// does not chain; the CA loaded on a reboot signs the same chain.
    #[test]
    fn a_minted_certificate_chains_to_the_ca_and_carries_its_names_and_usage() {
        let dir = temp_pki("verify");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let ca = CertificateDer::from_pem_slice(&pki.ca_cert_pem().unwrap()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca).unwrap();
        let roots = Arc::new(roots);
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let servers = rustls::client::WebPkiServerVerifier::builder_with_provider(roots.clone(), provider.clone()).build().unwrap();
        let clients = rustls::server::WebPkiClientVerifier::builder_with_provider(roots, provider).build().unwrap();
        let now = UnixTime::now;
        let leaf = |pem: &[u8]| CertificateDer::from_pem_slice(pem).unwrap();
        let name = |n: &str| ServerName::try_from(n.to_string()).unwrap();

        let server_pem = pki.generate_service_cert("embra-web", &names(&["localhost", "embraos"]), &ips(&["127.0.0.1"]), true, false).unwrap().cert_pem;
        let server = leaf(&server_pem);
        for asked in ["localhost", "embraos", "127.0.0.1"] {
            let _ = servers.verify_server_cert(&server, &[], &name(asked), &[], now()).unwrap_or_else(|e| panic!("{asked}: {e}"));
        }
        assert!(servers.verify_server_cert(&server, &[], &name("other.host"), &[], now()).is_err(), "a name not asked for");
        assert!(clients.verify_client_cert(&server, &[], now()).is_err(), "a server certificate is not a client certificate");

        let client_pem = pki.generate_service_cert("embra-console", &[], &[], false, true).unwrap().cert_pem;
        let client = leaf(&client_pem);
        let _ = clients.verify_client_cert(&client, &[], now()).expect("the client usage");
        assert!(servers.verify_server_cert(&client, &[], &name("localhost"), &[], now()).is_err(), "a client certificate is not a server certificate");

        // Another CA's certificate with the same name does not chain.
        let other_dir = temp_pki("other-ca");
        let mut other = PKIManager::new(other_dir.clone());
        other.init(None, false).unwrap();
        let foreign_pem = other.generate_service_cert("embra-web", &names(&["localhost"]), &[], true, false).unwrap().cert_pem;
        assert!(servers.verify_server_cert(&leaf(&foreign_pem), &[], &name("localhost"), &[], now()).is_err(), "another CA");

        // The CA loaded on a reboot signs certificates the same roots verify.
        let mut reloaded = PKIManager::new(dir.clone());
        reloaded.init(None, false).expect("the CA loads");
        let again_pem = reloaded.generate_service_cert("embra-web", &names(&["embraos"]), &[], true, true).unwrap().cert_pem;
        let again = leaf(&again_pem);
        let _ = servers.verify_server_cert(&again, &[], &name("embraos"), &[], now()).expect("the reloaded CA chains");
        let _ = clients.verify_client_cert(&again, &[], now()).expect("both usages");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other_dir);
    }

    /// A Root CA made here permits `localhost`, the default name and the
    /// loopback and private address ranges (#10): a leaf its own key signs
    /// for a public name or address — minted straight through
    /// `generate_service_cert`, past the RPC's gate — does not verify under
    /// the root, and neither does any other name on that leaf: one name
    /// outside the set fails the whole certificate, which is why the names
    /// on a leaf are cut to the set before it is minted.
    #[test]
    fn a_new_ca_admits_private_addresses_and_no_public_one() {
        let dir = temp_pki("constrained");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let browser = trusting(&pki.ca_cert_pem().unwrap());
        let now = UnixTime::now;

        let inside = pki
            .generate_service_cert("embra-web", &names(&["localhost", "embraos"]), &ips(&["127.0.0.1", "::1", "10.0.2.15", "172.20.3.4", "192.168.1.9", "169.254.7.7", "fd00::9"]), true, false)
            .unwrap()
            .cert_pem;
        for asked in ["localhost", "embraos", "127.0.0.1", "::1", "10.0.2.15", "172.20.3.4", "192.168.1.9", "169.254.7.7", "fd00::9"] {
            verifies(&browser, &inside, asked, now()).unwrap_or_else(|e| panic!("{asked}: {e}"));
        }

        for (dns, addresses, asked) in [
            (vec!["evil.example"], vec![], "evil.example"),
            (vec![], vec!["203.0.113.7"], "203.0.113.7"),
            (vec![], vec!["2001:db8::7"], "2001:db8::7"),
            (vec!["axiom"], vec![], "axiom"),
        ] {
            let outside = pki.generate_service_cert("embra-web", &names(&dns), &ips(&addresses), true, false).expect("the key signs anything; the constraint is the root's").cert_pem;
            assert!(verifies(&browser, &outside, asked, now()).is_err(), "{asked} verifies under no root made here");
        }

        // One name outside the set fails every name on the certificate.
        let mixed = pki.generate_service_cert("embra-web", &names(&["localhost"]), &ips(&["127.0.0.1", "203.0.113.7"]), true, false).unwrap().cert_pem;
        assert!(verifies(&browser, &mixed, "localhost", now()).is_err());
        assert!(verifies(&browser, &mixed, "127.0.0.1", now()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_constrained_ca_from_before_is_issued_again_once_with_its_key_and_a_new_serial() {
        let dir = temp_pki("from-before");
        let (old_cert, old_key) = ca_from_before(&dir, true);
        assert!(has_name_constraints(&first_certificate(&old_cert).unwrap()));

        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("the CA loads and is issued again");
        let new_cert = std::fs::read(dir.join("ca.crt")).unwrap();
        assert_ne!(new_cert, old_cert, "the certificate was issued again");
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), old_key, "with the key it had");
        assert_ne!(serial_of(&new_cert), serial_of(&old_cert), "and a serial of its own");
        assert_eq!(std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap(), "set=private.v1\n");
        assert_eq!(pki.ca_cert_pem().unwrap(), new_cert);

        // A leaf for a leased address: the new certificate admits it, the
        // former one, in a browser that still holds it, does not.
        let leaf = pki.generate_service_cert("embra-web", &names(&["localhost"]), &ips(&["127.0.0.1", "192.168.1.42"]), true, false).unwrap().cert_pem;
        let now = UnixTime::now;
        verifies(&trusting(&new_cert), &leaf, "192.168.1.42", now()).expect("under the certificate issued again");
        verifies(&trusting(&new_cert), &leaf, "localhost", now()).expect("under the certificate issued again");
        assert!(verifies(&trusting(&old_cert), &leaf, "localhost", now()).is_err(), "the former certificate keeps the former limits");

        // Once: the next start finds the record and changes nothing.
        let mut again = PKIManager::new(dir.clone());
        again.init(None, false).unwrap();
        assert_eq!(std::fs::read(dir.join("ca.crt")).unwrap(), new_cert);

        // A record that was lost is written again, with a certificate.
        std::fs::remove_file(dir.join(CA_NAMES_FILE)).unwrap();
        let mut third = PKIManager::new(dir.clone());
        third.init(None, false).unwrap();
        assert_ne!(std::fs::read(dir.join("ca.crt")).unwrap(), new_cert);
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), old_key);
        assert_eq!(std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap(), "set=private.v1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_ca_without_constraints_is_left_alone() {
        let dir = temp_pki("unconstrained");
        let (old_cert, old_key) = ca_from_before(&dir, false);
        assert!(!has_name_constraints(&first_certificate(&old_cert).unwrap()));

        let mut pki = PKIManager::new(dir.clone());
        pki.init(Some("orrery"), false).expect("the CA loads");
        assert_eq!(std::fs::read(dir.join("ca.crt")).unwrap(), old_cert, "byte for byte, an operator's name or not");
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), old_key);
        assert_eq!(std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap(), "set=none\n");
        assert_eq!(pki.set(), &CaSet::Unconstrained);
        assert!(!pki.admit(Some("another"), false).unwrap());

        // It admits whatever the machine is called and holds.
        let leaf = pki.generate_service_cert("embra-web", &names(&["localhost", "node-7"]), &ips(&["192.168.1.42"]), true, false).unwrap().cert_pem;
        for asked in ["localhost", "node-7", "192.168.1.42"] {
            verifies(&trusting(&old_cert), &leaf, asked, UnixTime::now()).unwrap_or_else(|e| panic!("{asked}: {e}"));
        }
        // A file that is no certificate is replaced from the key.
        std::fs::write(dir.join("ca.crt"), b"not a certificate").unwrap();
        std::fs::remove_file(dir.join(CA_NAMES_FILE)).unwrap();
        let mut repaired = PKIManager::new(dir.clone());
        repaired.init(None, false).expect("issued again from the key");
        assert!(first_certificate(&std::fs::read(dir.join("ca.crt")).unwrap()).is_some());
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), old_key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The swarm knows a machine by the key of its CA, and not by the CA's
    /// certificate: the certificate is issued again when the operator
    /// names the machine, with the same key, other name constraints and
    /// another serial. A pin made of the first certificate, with its
    /// constraints left out (`embra_swarm::chain::Pin::of`), verifies a
    /// certificate minted after the CA was issued again, and the key's
    /// fingerprint is what it was. With the first certificate's
    /// constraints kept, the same certificate fails: that is why the pin
    /// leaves them out.
    #[test]
    fn a_ca_key_pinned_before_its_certificate_was_issued_again_still_verifies_its_leaves() {
        use embra_swarm::chain::{Pin, key_fp, verify};
        let dir = temp_pki("pinned");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let first = pki.ca_cert_pem().unwrap();
        let first_der = first_certificate(&first).unwrap();
        let pinned = Pin::of(&first_der).expect("the pin of the first certificate");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

        assert!(pki.admit(Some("aspen"), false).unwrap(), "the operator names the machine: the certificate is issued again");
        let second = pki.ca_cert_pem().unwrap();
        let second_der = first_certificate(&second).unwrap();
        assert_ne!(second_der, first_der);
        assert_eq!(key_fp(&second_der).unwrap(), pinned.fp(), "the key is the one that was pinned");
        let key = KeyPair::from_pem(&String::from_utf8(std::fs::read(dir.join("ca.key")).unwrap()).unwrap()).unwrap();
        assert_eq!(pinned.fp().0, <[u8; 32]>::from(Sha256::digest(key.public_key_der())), "the fingerprint is of the key's SubjectPublicKeyInfo");

        // The swarm service's certificate, with the machine's new name on it.
        let leaf_pem = pki.generate_service_cert("embra-swarmd", &names(&["localhost", "aspen"]), &ips(&["127.0.0.1"]), true, true).unwrap().cert_pem;
        let leaf = first_certificate(&leaf_pem).unwrap();
        assert_eq!(verify(&leaf, &[], std::slice::from_ref(&pinned), now), Ok(0), "the pin of the first certificate verifies it");
        assert_eq!(verify(&leaf, &[], &[Pin::of(&second_der).unwrap()], now), Ok(0));
        // A verifier that holds the first certificate whole, constraints and all, refuses it.
        assert!(verifies(&trusting(&first), &leaf_pem, "localhost", UnixTime::now()).is_err(), "the first certificate does not admit the name");
        verifies(&trusting(&second), &leaf_pem, "localhost", UnixTime::now()).expect("the one issued again does");

        // The web console's certificate is a server's alone: no pin takes it for a swarm identity.
        let web = pki.generate_service_cert("embra-web", &names(&["localhost"]), &[], true, false).unwrap().cert_pem;
        assert!(verify(&first_certificate(&web).unwrap(), &[], std::slice::from_ref(&pinned), now).is_err());
        // Another machine's CA is another key.
        let other_dir = temp_pki("pinned-other");
        let mut other = PKIManager::new(other_dir.clone());
        other.init(None, false).unwrap();
        let foreign = other.generate_service_cert("embra-swarmd", &names(&["localhost"]), &[], true, true).unwrap().cert_pem;
        assert!(verify(&first_certificate(&foreign).unwrap(), &[], std::slice::from_ref(&pinned), now).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other_dir);
    }

    #[test]
    fn an_operators_hostname_outside_the_set_issues_the_ca_again() {
        let dir = temp_pki("hostname");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let first = pki.ca_cert_pem().unwrap();
        let key = std::fs::read(dir.join("ca.key")).unwrap();
        // The default name and no name need nothing.
        assert!(!pki.admit(Some("embraos"), false).unwrap());
        assert!(!pki.admit(None, false).unwrap());
        assert!(!pki.admit(Some("not a name"), false).unwrap());
        assert_eq!(pki.ca_cert_pem().unwrap(), first);

        assert!(pki.admit(Some("orrery"), false).unwrap(), "a name the certificate does not permit");
        let second = pki.ca_cert_pem().unwrap();
        assert_ne!(second, first);
        assert_eq!(std::fs::read(dir.join("ca.crt")).unwrap(), second);
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), key);
        assert_ne!(serial_of(&second), serial_of(&first));
        assert_eq!(std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap(), "set=private.v1\nhostname=orrery\n");

        let leaf = pki.generate_service_cert("embra-web", &names(&["localhost", "orrery"]), &ips(&["127.0.0.1"]), true, false).unwrap().cert_pem;
        let now = UnixTime::now;
        verifies(&trusting(&second), &leaf, "orrery", now()).expect("the certificate issued again admits the name");
        assert!(verifies(&trusting(&first), &leaf, "orrery", now()).is_err(), "the former one does not");

        // The same name again, the default and none: nothing more is issued.
        assert!(!pki.admit(Some("orrery"), false).unwrap());
        assert!(!pki.admit(Some("ORRERY"), false).unwrap());
        assert!(!pki.admit(None, false).unwrap());
        // A start with the name finds it admitted; one with another issues again.
        let mut reloaded = PKIManager::new(dir.clone());
        reloaded.init(Some("orrery"), false).unwrap();
        assert_eq!(reloaded.ca_cert_pem().unwrap(), second);
        let mut renamed = PKIManager::new(dir.clone());
        renamed.init(Some("meridian"), false).unwrap();
        assert_ne!(renamed.ca_cert_pem().unwrap(), second);
        assert_eq!(renamed.set(), &CaSet::Private { hostname: Some("meridian".into()), local: None });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether the certificate a service gets under this authority is one
    /// the other services take, as its client and as the server it calls.
    fn a_service_verifies(pki: &PKIManager) -> Result<(), rustls::Error> {
        let name = embra_common::tls::name_of("embra-brain");
        let minted = pki.mint("embra-brain", std::slice::from_ref(&name), &[], true, true, Validity::Always).unwrap();
        verifies(&trusting(&pki.ca_cert_pem().unwrap()), &minted.cert_pem, &name, UnixTime::now())
    }

    /// A verifier takes a limit whose last label is digits alone for
    /// malformed, and refuses every name under an authority that has one,
    /// the services' own included: a machine named `42` would start no
    /// service at its next boot, nor at any after it (#74).
    #[test]
    fn a_name_of_digits_alone_never_reaches_the_authority() {
        for digits in ["42", "007", "2001"] {
            let dir = temp_pki(&format!("digits-{digits}"));
            let mut pki = PKIManager::new(dir.clone());
            pki.init(None, false).expect("a fresh CA");
            let first = pki.ca_cert_pem().unwrap();
            assert!(!pki.admit(Some(digits), false).unwrap(), "{digits}");
            assert_eq!(pki.ca_cert_pem().unwrap(), first, "{digits}");
            a_service_verifies(&pki).unwrap_or_else(|e| panic!("{digits}: {e}"));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The machine an earlier release let be named so: its authority is
    /// issued again at the first start, with its key and without the name,
    /// whether its settings still hold the name or not.
    #[test]
    fn an_authority_made_for_digits_alone_is_issued_again_and_the_services_start() {
        for (tag, record) in [("alone", "set=private.v1\nhostname=42\n"), ("mdns", "set=private.v1\nhostname=42\nlocal=42.local\n")] {
            let dir = temp_pki(&format!("repaired-{tag}"));
            let (old_cert, old_key) = ca_permitting(&dir, Some(&["localhost", "embraos", "42"]));
            std::fs::write(dir.join(CA_NAMES_FILE), record).unwrap();
            // What it was: a certificate for a service verifies under nothing that holds it.
            let leaf_of = |pki: &PKIManager| pki.mint("embra-brain", &names(&["embra-brain.localhost"]), &[], true, true, Validity::Always).unwrap().cert_pem;

            let mut pki = PKIManager::new(dir.clone());
            pki.init(Some("42"), tag == "mdns").expect("the CA loads");
            assert!(verifies(&trusting(&old_cert), &leaf_of(&pki), "embra-brain.localhost", UnixTime::now()).is_err(), "the premise: nothing verified under the old one");
            a_service_verifies(&pki).unwrap_or_else(|e| panic!("{tag}: {e}"));
            assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), old_key, "with the key it had");
            // The name is gone from the record. Its lines are looked at, and not its digits:
            // without a name of its own the machine answers under `.local` to one made of its
            // key's first digits, and those can be 42 as well.
            let record = std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap();
            assert!(!record.lines().any(|line| line == "hostname=42" || line == "local=42.local"), "{record}");
            // Once: the next start changes nothing.
            let repaired = std::fs::read(dir.join("ca.crt")).unwrap();
            let mut again = PKIManager::new(dir.clone());
            again.init(Some("42"), tag == "mdns").unwrap();
            assert_eq!(std::fs::read(dir.join("ca.crt")).unwrap(), repaired);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A limit to one label admits every name under it too, and a machine
    /// may be named like a public domain (`studio`, `dev`): what stands
    /// under the operator's name is excluded, so the key signs for no site
    /// a browser that imported the certificate would then trust (#74).
    #[test]
    fn the_authority_signs_for_the_machines_name_and_for_nothing_under_it() {
        let dir = temp_pki("under-the-name");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(Some("studio"), true).expect("a fresh CA for a named machine, mDNS on");
        let browser = trusting(&pki.ca_cert_pem().unwrap());
        let own = pki.generate_service_cert("embra-web", &names(&["localhost", "studio", "studio.local"]), &ips(&["127.0.0.1", "10.0.2.9"]), true, false).unwrap().cert_pem;
        for asked in ["localhost", "studio", "studio.local", "10.0.2.9"] {
            verifies(&browser, &own, asked, UnixTime::now()).unwrap_or_else(|e| panic!("{asked}: {e}"));
        }
        a_service_verifies(&pki).expect("a service's name under localhost is none of these");
        for site in ["www.studio", "a.b.studio"] {
            let foreign = pki.generate_service_cert("embra-web", &names(&[site]), &[], true, false).unwrap().cert_pem;
            assert!(verifies(&browser, &foreign, site, UnixTime::now()).is_err(), "{site}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory put together from two machines': the certificate beside the
    /// key is another key's. It is issued again from the key, once, with the
    /// names its record holds.
    #[test]
    fn a_certificate_that_is_not_the_keys_is_issued_again_from_the_key() {
        let (dir, other) = (temp_pki("pair"), temp_pki("pair-other"));
        for at in [&dir, &other] {
            PKIManager::new(at.clone()).init(Some("orrery"), false).expect("a fresh CA");
        }
        let (key, anothers) = (std::fs::read(dir.join("ca.key")).unwrap(), std::fs::read(other.join("ca.crt")).unwrap());
        std::fs::write(dir.join("ca.crt"), &anothers).unwrap();
        let mut pki = PKIManager::new(dir.clone());
        pki.init(Some("orrery"), false).expect("the CA loads");
        a_service_verifies(&pki).expect("a service's certificate verifies under the one the clients are handed");
        let made = std::fs::read(dir.join("ca.crt")).unwrap();
        assert_ne!(made, anothers);
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), key, "the key is the authority, and stays");
        assert_eq!(pki.set(), &CaSet::Private { hostname: Some("orrery".into()), local: None }, "with the names the record holds");
        PKIManager::new(dir.clone()).init(Some("orrery"), false).expect("the next start");
        assert_eq!(std::fs::read(dir.join("ca.crt")).unwrap(), made, "a pair is left alone");
        for at in [&dir, &other] {
            let _ = std::fs::remove_dir_all(at);
        }
    }

    /// An authority under which a service's certificate does not verify
    /// takes nobody's place, whatever name made it so: the certificate, its
    /// record and what this process signs with stay as they were.
    #[test]
    fn a_new_authority_is_tried_before_it_takes_the_old_ones_place() {
        let dir = temp_pki("tried");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(Some("orrery"), false).expect("a fresh CA");
        let (cert, record) = (pki.ca_cert_pem().unwrap(), std::fs::read(dir.join(CA_NAMES_FILE)).unwrap());
        let broken = || CaSet::Private { hostname: Some("42".into()), local: None };
        let refused = pki.reissue(broken()).expect_err("nothing verifies under it");
        assert!(format!("{refused:#}").contains("does not verify"), "{refused:#}");
        assert!(!pki.replace(broken()).expect("the machine goes on without the name"), "the operator's name is left out");
        assert_eq!((pki.ca_cert_pem().unwrap(), std::fs::read(dir.join("ca.crt")).unwrap()), (cert.clone(), cert));
        assert_eq!(std::fs::read(dir.join(CA_NAMES_FILE)).unwrap(), record);
        assert_eq!(pki.set(), &CaSet::Private { hostname: Some("orrery".into()), local: None });
        a_service_verifies(&pki).expect("the one that stands");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fingerprint of the authority's key is recorded beside it at
    /// every start, and it is the swarm's id of the machine; a certificate
    /// issued again keeps the key, and so the fingerprint.
    #[test]
    fn the_ca_keys_fingerprint_is_recorded_and_is_the_swarms_id_of_the_machine() {
        use embra_swarm::chain::key_fp;
        let dir = temp_pki("ca-id");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let der = first_certificate(&pki.ca_cert_pem().unwrap()).unwrap();
        let id = embra_boot::names::ca_id_text(&key_fp(&der).unwrap().0);
        assert_eq!(std::fs::read_to_string(dir.join(CA_ID_FILE)).unwrap(), format!("{id}\n"));
        assert_eq!(embra_boot::names::ca_id(&dir), Some(id.clone()));
        assert_eq!(pki.ca_id(), Some(id.clone()));
        // Written again at a start that finds none, the certificate issued again for a name.
        std::fs::remove_file(dir.join(CA_ID_FILE)).unwrap();
        let mut again = PKIManager::new(dir.clone());
        again.init(Some("orrery"), false).unwrap();
        assert_ne!(again.ca_cert_pem().unwrap(), pki.ca_cert_pem().unwrap());
        assert_eq!(embra_boot::names::ca_id(&dir), Some(id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// mDNS switched on issues the certificate again, once, for the
    /// machine's name under `.local`; switched off it issues nothing, and
    /// the name stays admitted.
    #[test]
    fn switching_mdns_on_issues_the_ca_again_once_for_the_local_name_and_off_issues_nothing() {
        let dir = temp_pki("mdns-on");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let first = pki.ca_cert_pem().unwrap();
        let local = format!("embraos-{}.local", &pki.ca_id().unwrap()[..4]);
        assert!(pki.admit(None, true).unwrap(), "mDNS on: the local name is not admitted yet");
        let second = pki.ca_cert_pem().unwrap();
        assert_ne!(second, first);
        assert_eq!(std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap(), format!("set=private.v1\nlocal={local}\n"));
        assert!(!pki.admit(None, true).unwrap(), "once");
        assert!(!pki.admit(None, false).unwrap(), "off issues nothing");
        assert_eq!(pki.ca_cert_pem().unwrap(), second);
        assert!(pki.set().admits_name(&local), "the name stays admitted");
        let leaf = pki.generate_service_cert("embra-web", &names(&["localhost", &local]), &ips(&["127.0.0.1"]), true, false).unwrap().cert_pem;
        verifies(&trusting(&second), &leaf, &local, UnixTime::now()).expect("under the certificate issued again");
        assert!(verifies(&trusting(&first), &leaf, &local, UnixTime::now()).is_err(), "not under the former one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The operator names the machine while mDNS is on: both its name and
    /// that name under `.local` are admitted by one certificate issued
    /// again, not by two.
    #[test]
    fn a_new_name_while_mdns_is_on_issues_the_ca_once_for_both_names() {
        let dir = temp_pki("mdns-name");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, true).expect("a fresh CA, mDNS on");
        let unnamed = pki.ca_cert_pem().unwrap();
        assert!(pki.set().admits_name(&format!("embraos-{}.local", &pki.ca_id().unwrap()[..4])));
        assert!(pki.admit(Some("orrery"), true).unwrap());
        assert_ne!(pki.ca_cert_pem().unwrap(), unnamed);
        assert_eq!(std::fs::read_to_string(dir.join(CA_NAMES_FILE)).unwrap(), "set=private.v1\nhostname=orrery\nlocal=orrery.local\n");
        let named = pki.ca_cert_pem().unwrap();
        assert!(!pki.admit(Some("orrery"), true).unwrap());
        assert_eq!(pki.ca_cert_pem().unwrap(), named);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An authority from before the constraints signs any name: mDNS on
    /// changes nothing of it, and its certificate names the `.local` name.
    #[test]
    fn an_authority_without_limits_is_left_alone_and_signs_the_local_name() {
        let dir = temp_pki("mdns-unconstrained");
        let (old_cert, _) = ca_from_before(&dir, false);
        let mut pki = PKIManager::new(dir.clone());
        pki.init(Some("orrery"), true).expect("the CA loads");
        assert!(!pki.admit(None, true).unwrap());
        assert_eq!(std::fs::read(dir.join("ca.crt")).unwrap(), old_cert, "byte for byte");
        let leaf = pki.generate_service_cert("embra-web", &names(&["localhost", "orrery.local"]), &ips(&["127.0.0.1"]), true, false).unwrap().cert_pem;
        verifies(&trusting(&old_cert), &leaf, "orrery.local", UnixTime::now()).expect("an authority without limits signs it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_leaf_is_dated_an_hour_back_and_says_when_it_ends() {
        let dir = temp_pki("dates");
        let mut pki = PKIManager::new(dir.clone());
        pki.init(None, false).expect("a fresh CA");
        let browser = trusting(&pki.ca_cert_pem().unwrap());
        let before = time::OffsetDateTime::now_utc().unix_timestamp();
        let minted = pki.generate_service_cert("embra-web", &names(&["localhost"]), &ips(&["127.0.0.1"]), true, false).unwrap();
        let after = time::OffsetDateTime::now_utc().unix_timestamp();
        let at = |secs: i64| UnixTime::since_unix_epoch(Duration::from_secs(secs as u64));

        // A browser whose clock is half an hour behind accepts it; two hours behind, not yet.
        verifies(&browser, &minted.cert_pem, "localhost", at(before - 1800)).expect("half an hour behind");
        assert!(verifies(&browser, &minted.cert_pem, "localhost", at(before - 7200)).is_err(), "two hours behind");
        // It ends a year on, and says so.
        let year = 365 * 86_400;
        assert!(minted.expires_at >= before + year && minted.expires_at <= after + year, "{}", minted.expires_at);
        verifies(&browser, &minted.cert_pem, "localhost", at(minted.expires_at - 60)).expect("a minute before its end");
        assert!(verifies(&browser, &minted.cert_pem, "localhost", at(minted.expires_at + 60)).is_err(), "a minute after its end");
        // Its serial is its own, in hex.
        let other = pki.generate_service_cert("embra-web", &names(&["localhost"]), &[], true, false).unwrap();
        assert_eq!(minted.serial.len(), 32);
        assert!(minted.serial.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(minted.serial, other.serial);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `write_atomic` leaves the target untouched when it cannot write: a
    /// temporary file that cannot be created is no write at all.
    #[test]
    fn write_atomic_leaves_the_target_alone_when_it_cannot_write() {
        let dir = temp_pki("atomic");
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("ca.crt");
        std::fs::write(&target, b"before").unwrap();
        let err = write_atomic(&dir.join("missing-dir").join("ca.crt"), b"after", 0o644).unwrap_err();
        assert!(err.to_string().contains("create"), "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"before");
        write_atomic(&target, b"after", 0o644).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"after");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
