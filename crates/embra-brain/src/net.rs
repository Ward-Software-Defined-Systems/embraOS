//! The reqwest clients of the brain, built one way.
//!
//! Every client the brain talks to a provider or a git host with follows a
//! redirect to the same origin only ([`same_origin_redirect_policy`]).
//! reqwest's default follows up to ten hops and strips `Authorization`,
//! `Cookie` and `Proxy-Authorization` on a cross-host hop — and nothing
//! else, so `PRIVATE-TOKEN`, `x-api-key` and `x-goog-api-key` would travel
//! to a third host. A same-origin redirect (an endpoint behind a proxy)
//! still works; a cross-origin one comes back as the 3xx it is, and the
//! caller reports it. The database client follows no redirect at all: a
//! loopback API that redirects is a fault.
//!
//! Every client built here also trusts the certificate authorities the
//! image was built with and the operator's CA drop-ins beside the
//! compiled-in webpki roots ([`roots`]:
//! `/usr/share/embra/ca-certificates/` and `/embra/state/ca-certificates/`,
//! or `EMBRA_CA_DIR` alone when set), so a host behind the operator's own
//! certificate authority — a self-hosted GitLab, the provider gateway over
//! HTTPS — verifies. The directories are read at the first client built and
//! again at a reload ([`RootStore::reload`]); the long-lived clients are
//! built anew when the reading moved ([`SharedClient`]). The database client
//! is built apart: loopback, over the services' own TLS
//! (`embra_common::tls`), with none of these roots.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use reqwest::redirect::{Attempt, Policy};

use crate::ca::cert::Fingerprint;

/// The most same-origin hops a request follows, reqwest's own default.
const MAX_REDIRECTS: usize = 10;

/// A redirect is followed when its target has the scheme, host and port of
/// the URL that redirected, and the chain is under [`MAX_REDIRECTS`].
pub(crate) fn same_origin_redirect_policy() -> Policy {
    Policy::custom(|attempt: Attempt<'_>| {
        let from = attempt.previous().last();
        let to = attempt.url();
        let same_origin = from.is_some_and(|f| {
            f.scheme() == to.scheme()
                && f.host_str() == to.host_str()
                && f.port_or_known_default() == to.port_or_known_default()
        });
        if same_origin && attempt.previous().len() <= MAX_REDIRECTS {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// TCP + TLS establishment bound for every client built here.
pub(crate) const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Per-read idle bound of the brain's shared client (#26): Gemini, OpenAI,
/// the GitHub and GitLab tools. Inside a response body it starts again at
/// every frame, so a response that keeps flowing never trips it. Before
/// the response's headers it is one timer from the start of the request,
/// which nothing resets (reqwest 0.12): there it bounds the wait for the
/// answer to begin. Never a total `.timeout()`: a turn
/// legitimately runs many minutes. The local presets are not on it: a
/// local model is silent for longer than this while it is healthy, and
/// they wait under the model wait on a client of their own
/// (`provider::openai_compat`).
pub(crate) const READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// The operator's CA drop-in directory on STATE, seeded by `seed-state.sh
/// --ca-dir`. Kept in sync with `crates/embrad/src/ca_bundle.rs`, which
/// merges the same files into the bundle git reads.
pub(crate) const OPERATOR_CA_DIR: &str = "/embra/state/ca-certificates";
/// The certificate authorities the image was built with: the `*.pem` and
/// `*.crt` files of `Imported_CAs/` at build time, baked read-only into the
/// root filesystem (`scripts/lib/imported-cas.sh`), the same on every
/// machine of the build. A machine installed from the ISO, a hypervisor's
/// disk or bare metal has no step that fills STATE, so a CA it needs
/// travels in the image. Kept in sync with the build's
/// `IMPORTED_CAS_ROOTFS_DIR` and embrad's `CA_IMAGE_DIR`; guard
/// `the_image_s_ca_directory_is_the_one_the_build_bakes_and_embrad_merges`.
pub(crate) const IMAGE_CA_DIR: &str = "/usr/share/embra/ca-certificates";
/// Replaces [`IMAGE_CA_DIR`] and [`OPERATOR_CA_DIR`] when set and non-empty
/// (development).
pub(crate) const OPERATOR_CA_DIR_ENV: &str = "EMBRA_CA_DIR";

/// The directories in force, in reading order: the environment's alone
/// when it names one, else the image's and then the STATE one.
fn ca_dirs(dev_override: Option<String>) -> Vec<PathBuf> {
    match dev_override.filter(|d| !d.is_empty()) {
        Some(dir) => vec![PathBuf::from(dir)],
        None => vec![PathBuf::from(IMAGE_CA_DIR), PathBuf::from(OPERATOR_CA_DIR)],
    }
}

/// One reading of the certificate directories: what a client built from it
/// trusts beside the compiled-in webpki roots.
pub(crate) struct Roots {
    /// Which reading this is, from 1. A long-lived client is kept for as
    /// long as the reading it was built from is the newest
    /// ([`SharedClient`]).
    pub(crate) generation: u64,
    pub(crate) certs: Vec<reqwest::Certificate>,
    /// The SHA-256 of each certificate, in the order of `certs`: what the
    /// `/ca` command tells a trusted certificate by.
    pub(crate) fingerprints: Vec<Fingerprint>,
    /// Each certificate as DER, in the order of `certs`: what a TLS client
    /// that is not reqwest's takes ([`Roots::rustls_client_config`]).
    pub(crate) der: Vec<Vec<u8>>,
}

impl Roots {
    /// Whether a client built from this reading trusts the certificate.
    pub(crate) fn trusts(&self, fingerprint: &Fingerprint) -> bool {
        self.fingerprints.contains(fingerprint)
    }

    /// A TLS client configuration on this reading, for a client that speaks
    /// TLS itself (the WebSocket broker): the compiled-in webpki roots and
    /// the operator's, as every reqwest client of the brain trusts them,
    /// on the `ring` provider, with no client certificate, speaking
    /// HTTP/1.1. A certificate the store does not take is left out with a
    /// warning; the loader took each one once already.
    pub(crate) fn rustls_client_config(&self) -> Result<rustls::ClientConfig, String> {
        let mut store = rustls::RootCertStore::empty();
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for der in &self.der {
            if let Err(e) = store.add(rustls::pki_types::CertificateDer::from(der.clone())) {
                tracing::warn!("operator CA certificate left out of a TLS client: {e}");
            }
        }
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(store)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(config)
    }
}

/// The readings of the certificate directories, the newest in force. The
/// directories are read at the first asking and again at every
/// [`RootStore::reload`]: a certificate that comes in while the brain runs
/// is a root to every client built after the reload, with no restart. A
/// client keeps the roots it was built with. The process has one store
/// ([`process_roots`]); a test makes its own.
pub(crate) struct RootStore {
    current: Mutex<Option<Arc<Roots>>>,
}

impl RootStore {
    pub(crate) const fn new() -> Self {
        Self { current: Mutex::new(None) }
    }

    /// The reading in force. The first call reads `dirs()`; every later one
    /// answers from memory.
    pub(crate) fn current(&self, dirs: impl FnOnce() -> Vec<PathBuf>) -> Arc<Roots> {
        let mut current = self.current.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(roots) = current.as_ref() {
            return roots.clone();
        }
        let roots = Arc::new(read_roots(&dirs(), 1));
        *current = Some(roots.clone());
        roots
    }

    /// Reads `dirs` again and puts that reading in force.
    pub(crate) fn reload(&self, dirs: &[PathBuf]) -> Arc<Roots> {
        let mut current = self.current.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = current.as_ref().map_or(1, |roots| roots.generation + 1);
        let roots = Arc::new(read_roots(dirs, generation));
        *current = Some(roots.clone());
        roots
    }
}

/// One reading of `dirs`, in their order.
fn read_roots(dirs: &[PathBuf], generation: u64) -> Roots {
    let mut certs = Vec::new();
    let mut fingerprints = Vec::new();
    let mut ders = Vec::new();
    for dir in dirs {
        let found = loaded_roots_in(dir);
        if !found.is_empty() {
            // The operator's line reads as it always has; the image's has a
            // line of its own, so the journal says which trust came with
            // the build.
            let whose = if dir == Path::new(IMAGE_CA_DIR) {
                "image CA certificates"
            } else {
                "operator CA drop-ins"
            };
            tracing::info!("{whose}: {} certificate(s) from {}", found.len(), dir.display());
        }
        for (cert, der) in found {
            certs.push(cert);
            fingerprints.push(Fingerprint::of(&der));
            ders.push(der);
        }
    }
    Roots { generation, certs, fingerprints, der: ders }
}

/// The process's readings.
static PROCESS_ROOTS: RootStore = RootStore::new();

/// The process's store. The `/ca` command reloads it after it wrote or
/// removed a certificate: every client built from then on trusts what the
/// directories hold, the long-lived ones included, and a request in
/// flight keeps the client it was sent with.
pub(crate) fn process_roots() -> &'static RootStore {
    &PROCESS_ROOTS
}

/// The certificate directories in force: the image's and STATE's, or the
/// development override alone.
pub(crate) fn dirs_in_force() -> Vec<PathBuf> {
    ca_dirs(std::env::var(OPERATOR_CA_DIR_ENV).ok())
}

/// The certificate authorities of the image and the operator's CA drop-ins
/// as the process last read them, shared by every client of the brain and
/// by the Guardian transport.
pub(crate) fn roots() -> Arc<Roots> {
    PROCESS_ROOTS.current(dirs_in_force)
}

/// The certificates of the `*.pem` and `*.crt` files in `dir`. A missing
/// directory is no drop-in. A block that is no whole certificate, and a
/// certificate the root store refuses, are skipped with a warning and never
/// fail a client's build: `builder()` feeds every client of the brain, and a trust anchor
/// that is truly missing shows as the TLS error of the request itself.
fn loaded_roots_in(dir: &Path) -> Vec<(reqwest::Certificate, Vec<u8>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_cert_ext = matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("pem") | Some("crt")
        );
        if !path.is_file() || !is_cert_ext {
            continue;
        }
        // The reader embrad has too, so that git trusts what the brain does;
        // each certificate's bytes are in hand for its fingerprint.
        let Ok(found) = crate::ca::cert::of_drop_in(&path) else { continue };
        if let Some(fault) = found.fault() {
            tracing::warn!("operator CA file {}: {fault}", path.display());
        }
        for der in found.whole {
            // The reader asks the root store's parser, and the root store is
            // asked again when a client is built. `as_root` builds a
            // throwaway client to find that out here, so no
            // `build().expect(..)` of the brain is reachable through a bad
            // drop-in.
            match crate::ca::cert::as_root(&der) {
                Ok(cert) => roots.push((cert, der)),
                Err(e) => tracing::warn!("operator CA certificate skipped: {}: {e}", path.display()),
            }
        }
    }
    roots
}

/// The certificates of `dir` alone, as a client takes them.
#[cfg(test)]
fn operator_roots_in(dir: &Path) -> Vec<reqwest::Certificate> {
    loaded_roots_in(dir).into_iter().map(|(cert, _)| cert).collect()
}

/// A client that verifies no certificate and follows no redirect, for the
/// one caller that fetches a certificate authority's certificate before
/// anything can verify its host (`ca::fetch`). What it returns is trusted
/// by nothing but the fingerprint the operator confirms. Guard
/// `certificate_verification_is_switched_off_in_one_place_for_one_caller`.
/// It names the OS as every client here does (`builder_with`).
pub(crate) fn unverified(timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(embra_tools_core::USER_AGENT)
        .danger_accept_invalid_certs(true)
        .redirect(Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .expect("a reqwest client with two timeouts and no redirect builds")
}

/// A client builder with the redirect policy and the operator's roots set;
/// the caller adds its timeouts. Guard `every_net_builder_sets_a_timeout`.
pub(crate) fn builder() -> reqwest::ClientBuilder {
    builder_with(&roots().certs)
}

/// `builder()` on the roots given; `builder()` passes the reading in force.
/// Every client starts here, so every request the brain sends another host
/// names the OS: `User-Agent: embraOS/<workspace version>`
/// (`embra_tools_core::USER_AGENT`, the one the tools, the Guardian's broker
/// and the updater send) on a provider's API, on the provider gateway, where
/// it is the client a row names, on a probe, and on the hosts an image is
/// fetched from or put to. A request that sets the header itself is sent
/// with its own. Guard `every_client_the_brain_builds_names_the_os`.
fn builder_with(roots: &[reqwest::Certificate]) -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder().user_agent(embra_tools_core::USER_AGENT).redirect(same_origin_redirect_policy());
    for cert in roots {
        builder = builder.add_root_certificate(cert.clone());
    }
    builder
}

/// A client of its own with the redirect policy, the roots in force and the
/// two bounds (#26), as `shared` builds its long-lived one. The chat, GitHub
/// and GitLab paths take `shared`; a test that wants a client apart takes
/// this.
#[cfg(test)]
pub(crate) fn client() -> reqwest::Client {
    builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_IDLE_TIMEOUT)
        .build()
        .expect("a reqwest client with a redirect policy and the two bounds builds")
}

/// A long-lived client, one for each reading of the roots (#36). `reqwest`'s
/// connection pool lives inside the client: a client built per turn threw
/// every warm connection away, and the first call of the next turn paid a
/// new TCP and TLS handshake. So the client is kept until the roots are
/// read again and built anew then: a client keeps the roots it was built
/// with.
pub(crate) struct SharedClient {
    built: Mutex<Option<(u64, reqwest::Client)>>,
}

impl SharedClient {
    pub(crate) const fn new() -> Self {
        Self { built: Mutex::new(None) }
    }

    /// The client for `roots`: the one built from that reading, or `build`'s.
    /// A reading older than the client's is answered with the client: the
    /// directories were read again since, and the newer reading is in force.
    pub(crate) fn get(
        &self,
        roots: &Roots,
        build: impl FnOnce(&[reqwest::Certificate]) -> reqwest::Client,
    ) -> reqwest::Client {
        let mut built = self.built.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((generation, client)) = built.as_ref()
            && *generation >= roots.generation
        {
            return client.clone();
        }
        let client = build(&roots.certs);
        *built = Some((roots.generation, client.clone()));
        client
    }
}

/// `cell`'s client on the process's roots, finished by `finish` from a
/// builder that carries the redirect policy and the roots; the caller adds
/// its timeouts. Guard `every_net_builder_sets_a_timeout`.
pub(crate) fn shared_through(
    cell: &SharedClient,
    finish: impl FnOnce(reqwest::ClientBuilder) -> reqwest::Client,
) -> reqwest::Client {
    cell.get(&roots(), |certs| {
        let builder = builder_with(certs);
        // Every test has a runtime of its own and the mock servers reuse
        // their ports, so a connection kept from one test would be handed to
        // another after the runtime that drives it has ended ("runtime
        // dropped the dispatch task"). The brain has one runtime.
        #[cfg(test)]
        let builder = builder.pool_max_idle_per_host(0);
        finish(builder)
    })
}

/// The brain's long-lived `client()` (#36). The key is a per-request header
/// on every provider and the bounds are fixed, so one client serves Gemini,
/// OpenAI and the GitHub and GitLab tools. The Anthropic client keeps its
/// own pair of bounds and its own instance
/// (`provider::anthropic::shared_client`); the local presets' has a connect
/// bound alone, and their waits run under the model wait
/// (`provider::openai_compat::shared_client`).
pub(crate) fn shared() -> reqwest::Client {
    static SHARED: SharedClient = SharedClient::new();
    shared_through(&SHARED, |builder| {
        builder
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_IDLE_TIMEOUT)
            .build()
            .expect("a reqwest client with a redirect policy and the two bounds builds")
    })
}

/// What a request error says, its causes joined. reqwest's own line names
/// the kind and the URL and keeps the cause behind `source()` ("client
/// error (Connect)", then "invalid peer certificate: UnknownIssuer"), and
/// the operator needs the cause: the causes without the top line when there
/// are any, the top line otherwise. A cause already quoted by the one
/// before it is not repeated.
pub(crate) fn error_chain(e: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut parts: Vec<String> = Vec::new();
    let mut cause = e.source();
    while let Some(c) = cause {
        let text = c.to_string();
        if !parts.last().is_some_and(|prev| prev.contains(&text)) {
            parts.push(text);
        }
        cause = c.source();
    }
    if parts.is_empty() {
        e.to_string()
    } else {
        parts.join(": ")
    }
}

/// Why no connection came about: a refused one by its name, every other by
/// its cause (a name nobody knows, a certificate that is not trusted, no way
/// to the network). A socket that is not there is one nobody listens on.
pub(crate) fn connect_fault(e: &reqwest::Error) -> String {
    use std::error::Error as _;
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    let mut cause = e.source();
    while let Some(c) = cause {
        if c.downcast_ref::<std::io::Error>().is_some_and(|io| matches!(io.kind(), ConnectionRefused | NotFound)) {
            return "connection refused".to_string();
        }
        cause = c.source();
    }
    let chain = error_chain(e);
    chain.strip_prefix("client error (Connect): ").unwrap_or(&chain).to_string()
}

/// A certificate refused on its dates, as rustls reports it: "certificate
/// not valid yet: verification time N (UNIX), but certificate is not valid
/// before M (…)" and "certificate expired: verification time N (UNIX), but
/// certificate is not valid after M (…)", or the bare `NotValidYet` and
/// `Expired`. `at` is the clock the check ran against and `bound` the
/// certificate's first or last second, when the text carries them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DateRefusal {
    NotYet { at: Option<i64>, bound: Option<i64> },
    Expired { at: Option<i64>, bound: Option<i64> },
}

/// Reads a request error's cause (`error_chain`) for a date refusal. The
/// date check comes before the issuer check, so this is the whole reason:
/// such a cause says nothing about whether the certificate's CA is trusted.
pub(crate) fn date_refusal(cause: &str) -> Option<DateRefusal> {
    let lower = cause.to_ascii_lowercase();
    let number_after = |marker: &str| -> Option<i64> {
        let rest = &lower[lower.find(marker)? + marker.len()..];
        let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
        digits.parse().ok()
    };
    // rustls prints a variant without its times by name; a longer name that
    // starts the same (`ExpiredRevocationList`) is another error.
    let bare = |name: &str| lower.match_indices(name).any(|(i, m)| !lower[i + m.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()));
    let at = number_after("verification time ");
    if lower.contains("certificate not valid yet") || bare("certificate: notvalidyet") {
        Some(DateRefusal::NotYet { at, bound: number_after("not valid before ") })
    } else if lower.contains("certificate expired") || bare("certificate: expired") {
        Some(DateRefusal::Expired { at, bound: number_after("not valid after ") })
    } else {
        None
    }
}

/// What a date refusal means on this machine and what fixes it, for the
/// line an operator reads; `None` for any other cause. It reads what embrad
/// made of the clock at boot (`/run/embra/clock-status`).
pub(crate) fn certificate_date_hint(cause: &str) -> Option<String> {
    let refusal = date_refusal(cause)?;
    Some(date_hint(refusal, embra_boot::ClockStatus::read().as_ref(), chrono::Utc::now().timestamp()))
}

/// The hint itself. Which clock is wrong depends on what is known of this
/// machine's: a time server set it (the certificate's dates are the
/// fault), it is a floor — the last time this machine saved, or the
/// image's build time — and so certainly behind (a certificate that begins
/// later may well be in date, one that ended earlier has expired), or
/// nothing confirmed it (either).
pub(crate) fn date_hint(refusal: DateRefusal, clock: Option<&embra_boot::ClockStatus>, now: i64) -> String {
    use embra_boot::clock::{format_utc, Sync};
    const FIX: &str = "Set the date in the firmware setup (in UTC), or boot on a network where a time server answers (embra.ntp=<host> names one).";
    let (at, bound) = match refusal {
        DateRefusal::NotYet { at, bound } | DateRefusal::Expired { at, bound } => (format_utc(at.unwrap_or(now)), bound.map(format_utc)),
    };
    // What set the clock, and when: the newest check since the boot that
    // was applied, else the boot's own answer.
    let set_from = clock.and_then(|c| match (&c.checked, &c.sync) {
        (Some(check), _) => Some(format!("{} at {}", check.server, format_utc(check.at))),
        (None, Sync::Synchronized { server, .. }) => Some(format!("{server} at boot")),
        _ => None,
    });
    let guess = clock.is_some_and(|c| c.is_a_guess());
    // Why nothing confirmed the clock, as a sentence of its own.
    let unconfirmed = match clock {
        Some(c) => {
            let asked = match &c.sync {
                Sync::Failed { server, reason } => format!("no time came from {server} ({reason})"),
                Sync::Off => "no time server is asked (embra.ntp=off, or /network time off)".to_string(),
                Sync::Synchronized { .. } => String::new(),
            };
            match (c.floored_from, c.resumed_from) {
                (Some(was), Some(saved)) => format!(
                    " The hardware clock read {} at boot, earlier than this image was built, the clock resumed from the last time this machine saved ({}), and {asked}.",
                    format_utc(was),
                    format_utc(saved)
                ),
                (Some(was), None) => format!(" The hardware clock read {} at boot, earlier than this image was built, and {asked}.", format_utc(was)),
                (None, _) => format!(" At boot {asked}."),
            }
        }
        None => String::new(),
    };
    match (refusal, set_from) {
        (DateRefusal::NotYet { .. }, Some(server)) => {
            let begins = bound.map(|b| format!("begins {b}, after this machine's clock ({at})")).unwrap_or_else(|| format!("is not valid yet by this machine's clock ({at})"));
            format!(" The certificate {begins}, and that clock was set from {server}: the certificate is dated in the future. Check the clock of the machine that issued it.")
        }
        (DateRefusal::NotYet { .. }, None) => {
            let begins = bound.map(|b| format!(" and the certificate begins {b}")).unwrap_or_default();
            let verdict = if guess { "the clock is known to be behind, so the refusal says nothing against the certificate" } else { "either the clock is behind or the certificate is dated in the future, and nothing confirmed the clock" };
            format!(" This machine's clock reads {at}{begins}: {verdict}.{unconfirmed} {FIX}")
        }
        (DateRefusal::Expired { .. }, Some(server)) => {
            let ended = bound.map(|b| format!("ended {b}, before this machine's clock ({at})")).unwrap_or_else(|| format!("has ended by this machine's clock ({at})"));
            format!(" The certificate {ended}, and that clock was set from {server}: the certificate has expired, and the listener needs a new one.")
        }
        (DateRefusal::Expired { .. }, None) if guess => {
            let ended = bound.map(|b| format!("ended {b}")).unwrap_or_else(|| "has ended".to_string());
            format!(" The certificate {ended}, and this machine's clock ({at}) is behind if anything: the certificate has expired, and the listener needs a new one.{unconfirmed}")
        }
        (DateRefusal::Expired { .. }, None) => {
            let ended = bound.map(|b| format!(" and the certificate ended {b}")).unwrap_or_default();
            format!(" This machine's clock reads {at}{ended}: either the certificate has expired or the clock is ahead, and nothing confirmed the clock.{unconfirmed} {FIX}")
        }
    }
}

/// A body read whole, refused when it is more than `cap` bytes: by the
/// length it declares, before any of it is read, and chunk by chunk, so a
/// body that declares none or a false one is stopped at the cap too.
pub(crate) async fn read_capped(mut response: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    if let Some(declared) = response.content_length()
        && declared > cap as u64
    {
        return Err(format!("the answer is {declared} bytes, more than the {cap} taken"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("the answer broke off: {}", error_chain(&e)))?
    {
        if bytes.len() + chunk.len() > cap {
            return Err(format!("the answer is more than the {cap} bytes taken"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The most a provider's answer that is read whole may be: a server's list
/// of its models, its entry of one, what it says of itself. A host that
/// offers several hundred models sends a text with each of them, close to a
/// megabyte.
pub(crate) const WHOLE_ANSWER_MAX: usize = 8 * 1024 * 1024;

/// What is kept of an error's body.
const ERROR_BODY_MAX: usize = 64 * 1024;

/// The body of an answer that is an error, as text: the first
/// [`ERROR_BODY_MAX`] bytes of it, and what had arrived of one that broke
/// off. An error's words stand at its beginning.
pub(crate) async fn error_body(mut response: reqwest::Response) -> String {
    let mut bytes = Vec::new();
    while bytes.len() < ERROR_BODY_MAX
        && let Ok(Some(chunk)) = response.chunk().await
    {
        bytes.extend_from_slice(&chunk);
    }
    bytes.truncate(ERROR_BODY_MAX);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A URL an API handed back for the brain to fetch or to send to (a
/// generated picture, an upload slot), with the one client that may reach
/// it ([`public_url_client`]).
pub(crate) struct PublicUrl {
    pub(crate) url: reqwest::Url,
    pub(crate) client: reqwest::Client,
}

/// The URL as an error shows it: scheme, host, port and path, without the
/// query, which may hold a signature.
pub(crate) fn url_shown(url: &reqwest::Url) -> String {
    let mut shown = url.clone();
    shown.set_query(None);
    shown.set_fragment(None);
    shown.to_string()
}

/// A URL's host, and its port when the URL names one: what a log line says
/// of an address an API handed back. Never the address's path or query,
/// which can carry a signature that opens the file.
pub(crate) fn host_shown(url: &reqwest::Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => "no host".to_string(),
    }
}

/// The client for one URL an API handed back. The URL is `https` and
/// carries no user or password, and its host is an address, or a name
/// whose every address is, that `embra_guardian::caps::is_blocked_ip`
/// does not refuse: no loopback, private, link-local or reserved address.
/// The client is pinned to the addresses checked, so the name is not
/// looked up a second time between the check and the connection; it uses
/// no proxy (one would see a host the check never saw), follows no
/// redirect, sends no credential, and is bounded by `timeout`. `also` is
/// one more origin that is taken as it is, scheme and address unchecked:
/// a test's stand-in server, and nothing else passes one.
pub(crate) async fn public_url_client(
    url: &str,
    also: Option<&reqwest::Url>,
    timeout: std::time::Duration,
) -> Result<PublicUrl, String> {
    let url = reqwest::Url::parse(url).map_err(|e| format!("the address handed back is not a URL ({e})"))?;
    let shown = url_shown(&url);
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{shown} carries a user or a password"));
    }
    if also.is_some_and(|also| same_origin(&url, also)) {
        return Ok(PublicUrl { client: direct_client(None, timeout)?, url });
    }
    if url.scheme() != "https" {
        return Err(format!("{shown} is not https"));
    }
    let host = url.host_str().ok_or_else(|| format!("{shown} names no host"))?.to_string();
    let port = url.port_or_known_default().unwrap_or(443);
    let literal = host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().ok();
    let addrs: Vec<std::net::SocketAddr> = match literal {
        Some(ip) => vec![std::net::SocketAddr::new(ip, port)],
        None => tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| format!("{host} could not be looked up: {e}"))?
            .collect(),
    };
    if addrs.is_empty() {
        return Err(format!("{host} has no address"));
    }
    if let Some(refused) = addrs.iter().find(|a| embra_guardian::caps::is_blocked_ip(&a.ip())) {
        return Err(format!("{host} is at {}, which is not a public address", refused.ip()));
    }
    let pin = if literal.is_none() { Some((host.as_str(), addrs.as_slice())) } else { None };
    Ok(PublicUrl { client: direct_client(pin, timeout)?, url })
}

/// Scheme, host and port alike.
pub(crate) fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

/// The client of [`public_url_client`]: the roots in force, no redirect,
/// no proxy, both bounds, and a name pinned to the addresses checked.
fn direct_client(pin: Option<(&str, &[std::net::SocketAddr])>, timeout: std::time::Duration) -> Result<reqwest::Client, String> {
    let mut builder = builder().redirect(Policy::none()).no_proxy().connect_timeout(CONNECT_TIMEOUT).timeout(timeout);
    if let Some((name, addrs)) = pin {
        builder = builder.resolve_to_addrs(name, addrs);
    }
    builder.build().map_err(|e| format!("an HTTP client could not be built: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log line names the host an API's address is on and nothing of the
    /// address's path or query: a storage URL is signed there.
    #[test]
    fn a_log_line_names_the_host_of_an_address_and_never_its_path_or_query() {
        let host = |url: &str| host_shown(&reqwest::Url::parse(url).unwrap());
        assert_eq!(host("https://cdn.example.com/out/7f3a/p.png?X-Amz-Signature=abc123&X-Amz-Expires=3600#frag"), "cdn.example.com");
        assert_eq!(host("https://storage.example.com:8443/put/1?sig=s3cret"), "storage.example.com:8443");
        assert_eq!(host("https://user:pw@[2001:db8::1]/x"), "[2001:db8::1]");
        assert_eq!(host("http://10.0.2.2:28083/out/1.png"), "10.0.2.2:28083");
        assert_eq!(host("data:text/plain,x"), "no host");
    }

    /// #36: a long-lived client is one for each reading of the roots,
    /// however many turns and tools ask for it, and a reload makes the next
    /// asker build a new one. A caller that still holds the older reading
    /// gets the newer client. On a store and a cell of the test's own: the
    /// process's are every other test's too.
    #[test]
    fn a_shared_client_is_built_once_per_generation_of_the_roots() {
        let dir = fresh_dir("shared");
        let dirs = vec![dir.clone()];
        let store = RootStore::new();
        let cell = SharedClient::new();
        let builds = std::sync::atomic::AtomicUsize::new(0);
        let ask = |roots: &Roots| {
            cell.get(roots, |certs| {
                builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                builder_with(certs).timeout(CONNECT_TIMEOUT).build().unwrap()
            })
        };
        let built = || builds.load(std::sync::atomic::Ordering::SeqCst);
        let first = store.current(|| dirs.clone());
        for _ in 0..3 {
            let _ = ask(&store.current(|| dirs.clone()));
        }
        assert_eq!(built(), 1, "one client for the first reading");
        let second = store.reload(&dirs);
        assert_eq!((first.generation, second.generation), (1, 2));
        for _ in 0..3 {
            let _ = ask(&store.current(|| dirs.clone()));
        }
        assert_eq!(built(), 2, "one more after the reload");
        let _ = ask(&first);
        assert_eq!(built(), 2, "an older reading is answered with the newer client");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The directories are read at the first asking and kept, and read again
    /// at a reload: a certificate dropped in while the brain runs is no root
    /// until then and a root from then on, to a client built after it, and
    /// a certificate removed is no root after the next reload.
    #[tokio::test]
    async fn the_roots_are_read_again_on_a_reload_and_the_generation_moves() {
        let (ca_pem, leaf_der, leaf_key) = mint_ca_and_leaf();
        let dir = fresh_dir("reload");
        let dirs = vec![dir.clone()];
        let store = RootStore::new();
        let before = store.current(|| dirs.clone());
        assert_eq!((before.generation, before.certs.len()), (1, 0));

        std::fs::write(dir.join("gateway-ca.pem"), &ca_pem).unwrap();
        let kept = store.current(|| panic!("the directories are read once until a reload"));
        assert_eq!((kept.generation, kept.certs.len()), (1, 0), "a reading is kept until a reload");

        let after = store.reload(&dirs);
        assert_eq!((after.generation, after.certs.len()), (2, 1));
        assert_eq!(store.current(|| dirs.clone()).generation, 2, "the reload's reading is in force");

        // One listener, three handshakes: refused on the first reading,
        // served on the second, refused again once the file is gone.
        let addr = tls_listener(leaf_der, leaf_key, 3).await;
        let url = format!("https://{addr}/v1/models");
        let ask = |roots: Arc<Roots>| {
            let url = url.clone();
            async move {
                builder_with(&roots.certs).timeout(READ_IDLE_TIMEOUT).build().unwrap().get(url).send().await
            }
        };
        let refused = ask(before).await.unwrap_err();
        assert!(error_chain(&refused).contains("UnknownIssuer"), "{}", error_chain(&refused));
        // No connection came about, and none was refused.
        assert!(refused.is_connect());
        assert_eq!(connect_fault(&refused), "invalid peer certificate: UnknownIssuer");
        let nobody = reqwest::Client::new().get("http://127.0.0.1:1/").send().await.unwrap_err();
        assert_eq!(connect_fault(&nobody), "connection refused");
        assert_eq!(ask(after).await.unwrap().status(), 200);

        std::fs::remove_file(dir.join("gateway-ca.pem")).unwrap();
        let removed = store.reload(&dirs);
        assert_eq!((removed.generation, removed.certs.len()), (3, 0));
        assert!(ask(removed).await.is_err(), "a removed certificate is no root after the reload");
        std::fs::remove_dir_all(&dir).ok();
    }

    use rcgen::{
        BasicConstraints, CertificateParams, DnType, DnValue, ExtendedKeyUsagePurpose, IsCa,
        KeyPair, KeyUsagePurpose,
    };
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A CA and a leaf for `127.0.0.1` under it: the CA's PEM (what an
    /// operator drops in), the leaf's DER and its PKCS#8 key (what a server
    /// presents).
    fn mint_ca_and_leaf() -> (String, rustls::pki_types::CertificateDer<'static>, Vec<u8>) {
        mint_ca_and_leaf_dated(None)
    }

    /// The same, the leaf valid from the first of January of one year to
    /// the first of January of another when `years` names them.
    fn mint_ca_and_leaf_dated(years: Option<(i32, i32)>) -> (String, rustls::pki_types::CertificateDer<'static>, Vec<u8>) {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca_params
            .distinguished_name
            .push(DnType::CommonName, DnValue::Utf8String("test root".to_string()));
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        if let Some((from, to)) = years {
            leaf_params.not_before = rcgen::date_time_ymd(from, 1, 1);
            leaf_params.not_after = rcgen::date_time_ymd(to, 1, 1);
        }
        let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
        (ca.pem(), leaf.der().clone(), leaf_key.serialize_der())
    }

    fn fresh_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("brain-ca-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A drop-in directory with a real CA, a file that is not PEM, PEM
    /// framing around bytes that are not a certificate, and a file of
    /// another extension: the CA alone is a root. A directory that does not
    /// exist is no root at all.
    #[test]
    fn operator_roots_skip_what_is_not_a_certificate_and_a_missing_dir() {
        let (ca_pem, _, _) = mint_ca_and_leaf();
        let dir = fresh_dir("skip");
        std::fs::write(dir.join("gateway-ca.pem"), &ca_pem).unwrap();
        std::fs::write(dir.join("garbage.pem"), "not a certificate").unwrap();
        // base64 of "not a certificate": the PEM parses, the DER does not.
        std::fs::write(
            dir.join("framed.crt"),
            "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        std::fs::write(dir.join("ignored.txt"), &ca_pem).unwrap();
        let roots = operator_roots_in(&dir);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(roots.len(), 1, "the one real certificate, nothing else");
        assert!(operator_roots_in(&dir).is_empty(), "a missing directory is no drop-in");
        assert!(builder_with(&roots).timeout(CONNECT_TIMEOUT).build().is_ok());
    }

    /// The point of the drop-ins: a TLS server under a CA the operator
    /// dropped in is reached by a client built here, and a client without
    /// that root refuses the same server with a certificate error.
    #[tokio::test]
    async fn a_client_built_here_trusts_an_operator_root_and_refuses_an_unknown_issuer() {
        let (ca_pem, leaf_der, leaf_key) = mint_ca_and_leaf();
        let dir = fresh_dir("trust");
        std::fs::write(dir.join("gateway-ca.pem"), &ca_pem).unwrap();
        let roots = operator_roots_in(&dir);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(roots.len(), 1);

        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf_der], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key)))
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut served = 0usize;
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                // The untrusting client ends the handshake with an alert;
                // that connection serves nothing.
                let Ok(mut tls) = acceptor.accept(tcp).await else { continue };
                let mut head = vec![0u8; 4096];
                let _ = tls.read(&mut head).await;
                tls.write_all(
                    b"HTTP/1.1 200 OK\r\nx-local-ai-gateway: 0.1.0\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                )
                .await
                .unwrap();
                tls.shutdown().await.ok();
                served += 1;
            }
            served
        });

        let trusting = builder_with(&roots).timeout(READ_IDLE_TIMEOUT).build().unwrap();
        let r = trusting.get(format!("https://{addr}/v1/models")).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["x-local-ai-gateway"], "0.1.0");

        let untrusting = builder_with(&[]).timeout(READ_IDLE_TIMEOUT).build().unwrap();
        let err = untrusting.get(format!("https://{addr}/v1/models")).send().await.unwrap_err();
        let cause = error_chain(&err);
        assert!(cause.to_ascii_lowercase().contains("certificate"), "{cause}");
        assert!(!cause.contains("https://"), "the causes, not reqwest's URL line: {cause}");

        assert_eq!(server.await.unwrap(), 1, "one connection served, one handshake refused");
    }

    /// A TLS client that is not reqwest's trusts what the reading holds
    /// beside the public roots, and nothing else: a listener behind an
    /// operator root completes the handshake with the configuration of a
    /// reading that has the root, and is refused for its issuer with one
    /// that does not.
    #[tokio::test]
    async fn a_rustls_client_on_the_roots_reaches_a_listener_behind_an_operator_root_and_refuses_without() {
        let (ca_pem, leaf_der, leaf_key) = mint_ca_and_leaf();
        let dir = fresh_dir("rustls");
        let store = RootStore::new();
        let without = store.current(|| vec![dir.clone()]);
        std::fs::write(dir.join("gateway-ca.pem"), &ca_pem).unwrap();
        let with = store.reload(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!((without.der.len(), with.der.len()), (0, 1));
        assert_eq!(Fingerprint::of(&with.der[0]), with.fingerprints[0]);

        let addr = tls_listener(leaf_der, leaf_key, 2).await;
        let handshake = |roots: Arc<Roots>| async move {
            let config = roots.rustls_client_config().expect("a configuration");
            assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
            let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
            connector.connect(name, tcp).await.map(|_| ())
        };
        let refused = handshake(without).await.unwrap_err();
        assert!(refused.to_string().contains("UnknownIssuer"), "{refused}");
        handshake(with).await.expect("the handshake completes behind the operator's root");
    }

    /// A TLS listener on the loopback presenting `leaf`, for `connections`
    /// connections: a handshake the client ends serves nothing, and any
    /// other is answered 200 with the provider gateway's header.
    async fn tls_listener(leaf: rustls::pki_types::CertificateDer<'static>, key: Vec<u8>, connections: usize) -> std::net::SocketAddr {
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..connections {
                let Ok((tcp, _)) = listener.accept().await else { return };
                let Ok(mut tls) = acceptor.accept(tcp).await else { continue };
                let mut head = vec![0u8; 4096];
                let _ = tls.read(&mut head).await;
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nx-local-ai-gateway: 0.1.0\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
                tls.shutdown().await.ok();
            }
        });
        addr
    }

    /// A TLS listener on the loopback presenting `leaf`, for `connections`
    /// handshakes, each of which the client ends.
    async fn refused_tls_listener(leaf: rustls::pki_types::CertificateDer<'static>, key: Vec<u8>, connections: usize) -> std::net::SocketAddr {
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..connections {
                let Ok((tcp, _)) = listener.accept().await else { return };
                let _ = acceptor.accept(tcp).await;
            }
        });
        addr
    }

    /// The words are rustls's own: the errors are built here and printed by
    /// it, so a release that rewords them fails this test and not an
    /// operator's hint. The first is the line of the bare-metal run of
    /// 2026-11-11 (a board that woke in 2018, a certificate from 2026-11-04).
    #[test]
    fn a_date_refusal_is_read_from_rustls_own_words() {
        use rustls::pki_types::UnixTime;
        use rustls::{CertificateError, Error};
        let at = |secs: u64| UnixTime::since_unix_epoch(std::time::Duration::from_secs(secs));
        let chain = |e: CertificateError| format!("client error (Connect): {}", Error::InvalidCertificate(e));

        let not_yet = chain(CertificateError::NotValidYetContext { time: at(1_514_765_221), not_before: at(1_793_750_400) });
        assert_eq!(
            not_yet,
            "client error (Connect): invalid peer certificate: certificate not valid yet: verification time 1514765221 (UNIX), but certificate is not valid before 1793750400 (278985179 seconds in future)"
        );
        assert_eq!(date_refusal(&not_yet), Some(DateRefusal::NotYet { at: Some(1_514_765_221), bound: Some(1_793_750_400) }));
        let expired = chain(CertificateError::ExpiredContext { time: at(1_793_750_400), not_after: at(1_514_765_221) });
        assert_eq!(date_refusal(&expired), Some(DateRefusal::Expired { at: Some(1_793_750_400), bound: Some(1_514_765_221) }));
        // Without the times rustls prints the variant's name.
        assert_eq!(date_refusal(&chain(CertificateError::NotValidYet)), Some(DateRefusal::NotYet { at: None, bound: None }));
        assert_eq!(date_refusal(&chain(CertificateError::Expired)), Some(DateRefusal::Expired { at: None, bound: None }));
        // Everything else is some other refusal: the issuer, the name, a revocation list's own date.
        for other in [
            CertificateError::UnknownIssuer,
            CertificateError::BadSignature,
            CertificateError::NotValidForName,
            CertificateError::ExpiredRevocationList,
            CertificateError::ExpiredRevocationListContext { time: at(1_793_750_400), next_update: at(1_514_765_221) },
        ] {
            let cause = chain(other);
            assert_eq!(date_refusal(&cause), None, "{cause}");
            assert_eq!(certificate_date_hint(&cause), None, "{cause}");
        }
        assert_eq!(date_refusal("error sending request: connection refused"), None);
    }

    #[test]
    fn a_clock_a_later_check_set_is_named_with_that_check() {
        // The boot had no network; an hour on a server answered. A refusal
        // after that is the certificate's fault, and the hint says what set
        // the clock and when.
        let mut c = clock(Some(1_514_764_803), embra_boot::clock::Sync::Failed { server: "time.cloudflare.com".into(), reason: "no network card has an address yet".into() });
        c.checked = Some(embra_boot::clock::Check { at: 1_794_456_000, server: "192.168.1.1".into(), source: "dhcp".into(), offset: Some(3600.0), outcome: "stepped".into() });
        let hint = date_hint(DateRefusal::Expired { at: Some(1_794_456_100), bound: Some(1_794_400_000) }, Some(&c), 1_794_456_100);
        assert!(hint.contains("that clock was set from 192.168.1.1 at 2026-11-12 04:00:00 UTC: the certificate has expired"), "{hint}");
        assert!(!hint.contains("At boot"), "a clock that was confirmed since is not called unconfirmed: {hint}");
    }

    fn clock(floored_from: Option<i64>, sync: embra_boot::clock::Sync) -> embra_boot::ClockStatus {
        embra_boot::ClockStatus { floored_from, built: Some(1_794_452_322), resumed_from: None, sync, rtc: embra_boot::clock::Rtc::Unchanged, checked: None, missed: None }
    }

    /// Which clock is wrong depends on what is known of this machine's.
    #[test]
    fn the_date_hint_names_the_clock_or_the_certificate_by_what_the_boot_made_of_the_clock() {
        use embra_boot::clock::Sync;
        const FIX: &str = " Set the date in the firmware setup (in UTC), or boot on a network where a time server answers (embra.ntp=<host> names one).";
        let not_yet = DateRefusal::NotYet { at: Some(1_794_452_922), bound: Some(1_794_500_000) };
        let expired = DateRefusal::Expired { at: Some(1_794_452_922), bound: Some(1_514_765_221) };
        let synced = clock(None, Sync::Synchronized { server: "time.cloudflare.com".into(), address: "162.159.200.1:123".into(), offset: 0.01, stratum: 3 });
        let no_answer = Sync::Failed { server: "time.cloudflare.com".into(), reason: "no answer within 5 s".into() };
        let guess = clock(Some(1_514_764_803), no_answer.clone());
        let unconfirmed = clock(None, no_answer);
        let off = clock(None, Sync::Off);

        // The bare-metal case: the board woke in 2018, the clock is the build time, the certificate is newer than the build.
        assert_eq!(
            date_hint(not_yet, Some(&guess), 0),
            format!(" This machine's clock reads 2026-11-12 03:08:42 UTC and the certificate begins 2026-11-12 16:13:20 UTC: the clock is known to be behind, so the refusal says nothing against the certificate. The hardware clock read 2018-01-01 00:00:03 UTC at boot, earlier than this image was built, and no time came from time.cloudflare.com (no answer within 5 s).{FIX}")
        );
        // The same board after a boot with the network and a power-off: the clock resumed from the saved time, and the hint says where it stands.
        let resumed = embra_boot::ClockStatus { resumed_from: Some(1_794_452_900), ..guess.clone() };
        assert_eq!(
            date_hint(not_yet, Some(&resumed), 0),
            format!(" This machine's clock reads 2026-11-12 03:08:42 UTC and the certificate begins 2026-11-12 16:13:20 UTC: the clock is known to be behind, so the refusal says nothing against the certificate. The hardware clock read 2018-01-01 00:00:03 UTC at boot, earlier than this image was built, the clock resumed from the last time this machine saved (2026-11-12 03:08:20 UTC), and no time came from time.cloudflare.com (no answer within 5 s).{FIX}")
        );
        // A time server set the clock: the certificate's own dates are the fault, and no clock advice follows.
        assert_eq!(
            date_hint(not_yet, Some(&synced), 0),
            " The certificate begins 2026-11-12 16:13:20 UTC, after this machine's clock (2026-11-12 03:08:42 UTC), and that clock was set from time.cloudflare.com at boot: the certificate is dated in the future. Check the clock of the machine that issued it."
        );
        assert_eq!(
            date_hint(expired, Some(&synced), 0),
            " The certificate ended 2018-01-01 00:07:01 UTC, before this machine's clock (2026-11-12 03:08:42 UTC), and that clock was set from time.cloudflare.com at boot: the certificate has expired, and the listener needs a new one."
        );
        // A clock that can only be behind does not excuse a certificate that has ended.
        let h = date_hint(expired, Some(&guess), 0);
        assert!(h.starts_with(" The certificate ended 2018-01-01 00:07:01 UTC, and this machine's clock (2026-11-12 03:08:42 UTC) is behind if anything: the certificate has expired"), "{h}");
        assert!(!h.contains("firmware setup"), "{h}");
        // Nothing confirmed the clock and nothing called it into question: either.
        let h = date_hint(not_yet, Some(&unconfirmed), 0);
        assert!(h.contains(": either the clock is behind or the certificate is dated in the future, and nothing confirmed the clock. At boot no time came from time.cloudflare.com (no answer within 5 s)."), "{h}");
        assert!(h.ends_with(FIX), "{h}");
        let h = date_hint(expired, Some(&off), 0);
        assert!(h.contains(": either the certificate has expired or the clock is ahead, and nothing confirmed the clock. At boot no time server is asked (embra.ntp=off, or /network time off)."), "{h}");
        // No record (a development host): the same verdict without a reason, and the clock read now when rustls gave no time.
        assert_eq!(
            date_hint(DateRefusal::NotYet { at: None, bound: None }, None, 1_794_452_922),
            format!(" This machine's clock reads 2026-11-12 03:08:42 UTC: either the clock is behind or the certificate is dated in the future, and nothing confirmed the clock.{FIX}")
        );
        for hint in [date_hint(not_yet, Some(&guess), 0), date_hint(expired, Some(&unconfirmed), 0), date_hint(not_yet, None, 0)] {
            assert!(!hint.contains("ca-certificates") && !hint.contains("Imported_CAs") && !hint.contains("/ca "), "a date refusal says nothing about the CA: {hint}");
        }
    }

    /// End to end: a listener whose certificate begins in 2090 is refused on
    /// its date, by a client that does not trust its CA either — the date
    /// check comes first — and the gateway's identification names the clock,
    /// never the CA directory. An expired one likewise.
    #[tokio::test]
    async fn a_listener_refused_on_its_certificates_dates_is_told_about_the_clock_and_not_the_ca() {
        let (_, leaf, key) = mint_ca_and_leaf_dated(Some((2090, 2091)));
        let addr = refused_tls_listener(leaf, key, 1).await;
        let err = crate::provider::gateway::identify(&format!("https://{addr}")).await.unwrap_err();
        assert!(err.contains("certificate not valid yet: verification time "), "{err}");
        assert!(err.contains(" and the certificate begins 2090-01-01 00:00:00 UTC") || err.contains("The certificate begins 2090-01-01 00:00:00 UTC"), "{err}");
        assert!(!err.contains("ca-certificates") && !err.contains("/ca import") && !err.contains("not trusted"), "{err}");

        let (_, leaf, key) = mint_ca_and_leaf_dated(Some((2001, 2002)));
        let addr = refused_tls_listener(leaf, key, 1).await;
        let err = crate::provider::gateway::identify(&format!("https://{addr}")).await.unwrap_err();
        assert!(err.contains("certificate expired: verification time "), "{err}");
        assert!(err.contains("ended 2002-01-01 00:00:00 UTC"), "{err}");
        assert!(!err.contains("ca-certificates") && !err.contains("/ca import") && !err.contains("not trusted"), "{err}");

        // A certificate in date under a CA nobody imported: the /ca command, and the CA directory as before.
        let (_, leaf, key) = mint_ca_and_leaf();
        let addr = refused_tls_listener(leaf, key, 1).await;
        let err = crate::provider::gateway::identify(&format!("https://{addr}")).await.unwrap_err();
        assert!(err.contains("/ca import") && err.contains("/embra/state/ca-certificates/") && err.contains("is not trusted"), "{err}");
        assert!(!err.contains("firmware setup"), "{err}");
    }

    /// The image's directory and then STATE's, and the development override
    /// alone when it names one. A build's certificate and the operator's are
    /// both roots: an installed machine with nothing on STATE trusts the
    /// image's, and an image built with none trusts the operator's.
    #[test]
    fn the_image_s_directory_is_read_before_state_s_and_the_override_replaces_both() {
        let both = vec![PathBuf::from(IMAGE_CA_DIR), PathBuf::from(OPERATOR_CA_DIR)];
        assert_eq!(ca_dirs(None), both);
        assert_eq!(ca_dirs(Some(String::new())), both, "an empty override is no override");
        assert_eq!(ca_dirs(Some("/tmp/dev-ca".into())), vec![PathBuf::from("/tmp/dev-ca")]);

        let (image_ca, _, _) = mint_ca_and_leaf();
        let (state_ca, _, _) = mint_ca_and_leaf();
        let image = fresh_dir("image");
        let state = fresh_dir("state");
        std::fs::write(image.join("build.pem"), &image_ca).unwrap();
        std::fs::write(state.join("operator.crt"), &state_ca).unwrap();
        let absent = image.join("absent");
        let count = |dirs: &[&Path]| dirs.iter().map(|d| operator_roots_in(d).len()).sum::<usize>();
        assert_eq!(count(&[&image, &state]), 2, "the image's and the operator's");
        assert_eq!(count(&[&image, &absent]), 1, "nothing on STATE: the image's alone");
        assert_eq!(count(&[&absent, &state]), 1, "an image built with none: the operator's alone");
        std::fs::remove_dir_all(&image).ok();
        std::fs::remove_dir_all(&state).ok();
    }

    /// One directory in three places: the build bakes it
    /// (`scripts/lib/imported-cas.sh`), embrad merges it into the bundle git
    /// and the updater read (`crates/embrad/src/ca_bundle.rs`), and the
    /// clients built here trust it. A drift would leave a baked certificate
    /// that one of them never reads; the same holds for STATE's directory
    /// and for the size above which neither reads a file, which the build
    /// refuses to bake.
    #[test]
    fn the_image_s_ca_directory_is_the_one_the_build_bakes_and_embrad_merges() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lib = std::fs::read_to_string(root.join("scripts/lib/imported-cas.sh")).unwrap();
        let shell_value = |name: &str| -> String {
            lib.lines()
                .find_map(|l| l.strip_prefix(&format!("{name}=")))
                .unwrap_or_else(|| panic!("{name} is not assigned in imported-cas.sh"))
                .trim_matches('"')
                .to_string()
        };
        assert_eq!(format!("/{}", shell_value("IMPORTED_CAS_ROOTFS_DIR")), IMAGE_CA_DIR);

        let embrad = std::fs::read_to_string(root.join("crates/embrad/src/ca_bundle.rs")).unwrap();
        assert!(
            embrad.contains(&format!("const CA_IMAGE_DIR: &str = \"{IMAGE_CA_DIR}\";")),
            "embrad merges another image directory than {IMAGE_CA_DIR}"
        );
        assert!(
            embrad.contains(&format!("const CA_DROPIN_DIR: &str = \"{OPERATOR_CA_DIR}\";")),
            "embrad merges another STATE directory than {OPERATOR_CA_DIR}"
        );
        let largest = embra_common::certificates::LARGEST_FILE;
        assert_eq!(shell_value("IMPORTED_CAS_MAX_BYTES"), largest.to_string(), "what is baked is what is read");
        assert!(crate::ca::cert::MAX_SOURCE_BYTES as u64 <= largest, "the /ca command writes what is read");
        assert!(
            embrad.contains(&format!("const CA_MERGED_BUNDLE: &str = \"{}\";", crate::ca::BOOT_BUNDLE)),
            "embrad writes its bundle elsewhere than {}: /ca list reads it there",
            crate::ca::BOOT_BUNDLE
        );
        // embrad takes the two extensions the loader here takes, and a file
        // the /ca command writes is named `.pem`.
        assert!(embrad.contains("Some(\"pem\") | Some(\"crt\")"), "embrad's extensions moved");

        let hook = std::fs::read_to_string(root.join("buildroot/board/embraos/post_build.sh")).unwrap();
        assert!(
            hook.contains("imported_cas_install \"${REPO_ROOT}\" \"${TARGET_DIR}\""),
            "post_build.sh no longer bakes Imported_CAs/ into the target"
        );
    }

    #[tokio::test]
    async fn a_cross_origin_redirect_is_returned_and_a_same_origin_one_is_followed() {
        let home = MockServer::start().await;
        let away = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/leave"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", format!("{}/landed", away.uri())))
            .mount(&home)
            .await;
        Mock::given(method("GET"))
            .and(path("/stay"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/landed"))
            .mount(&home)
            .await;
        Mock::given(method("GET"))
            .and(path("/landed"))
            .respond_with(ResponseTemplate::new(200).set_body_string("home"))
            .mount(&home)
            .await;
        Mock::given(method("GET"))
            .and(path("/landed"))
            .respond_with(ResponseTemplate::new(200).set_body_string("away"))
            .mount(&away)
            .await;

        let c = client();
        let r = c
            .get(format!("{}/leave", home.uri()))
            .header("x-api-key", "k-0123456789")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 302, "the cross-origin redirect is handed back");
        assert!(away.received_requests().await.unwrap().is_empty(), "the other origin saw nothing");

        let r = c.get(format!("{}/stay", home.uri())).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.text().await.unwrap(), "home");
    }

    /// A body over the cap is refused by its declared length and, without
    /// one, chunk by chunk; one within it is read whole.
    #[tokio::test]
    async fn a_body_past_the_cap_is_refused_with_or_without_a_declared_length() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/picture"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7u8; 1000]))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let get = || client.get(format!("{}/picture", server.uri())).send();
        assert_eq!(read_capped(get().await.unwrap(), 1000).await.unwrap(), vec![7u8; 1000]);
        let err = read_capped(get().await.unwrap(), 999).await.unwrap_err();
        assert_eq!(err, "the answer is 1000 bytes, more than the 999 taken");
        // A chunked body declares no length: the chunks are counted.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await.unwrap();
                let chunk = format!("{:x}\r\n{}\r\n", 400, "x".repeat(400));
                let reply = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunk}{chunk}{chunk}0\r\n\r\n");
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let chunked = || client.get(format!("http://{addr}/picture")).send();
        let response = chunked().await.unwrap();
        assert_eq!(response.content_length(), None, "the stand-in declares no length");
        assert_eq!(read_capped(response, 1200).await.unwrap().len(), 1200);
        let err = read_capped(chunked().await.unwrap(), 1000).await.unwrap_err();
        assert_eq!(err, "the answer is more than the 1000 bytes taken");
    }

    /// An error's body is read up to its bound, and what had arrived of one
    /// that broke off is kept.
    #[tokio::test]
    async fn an_errors_body_is_read_up_to_its_bound() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/long"))
            .respond_with(ResponseTemplate::new(500).set_body_string("e".repeat(3 * ERROR_BODY_MAX)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/short"))
            .respond_with(ResponseTemplate::new(400).set_body_string("the prompt is too long \u{2014} 9 tokens"))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let long = client.get(format!("{}/long", server.uri())).send().await.unwrap();
        assert_eq!(error_body(long).await, "e".repeat(ERROR_BODY_MAX));
        let short = client.get(format!("{}/short", server.uri())).send().await.unwrap();
        assert_eq!(error_body(short).await, "the prompt is too long \u{2014} 9 tokens");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            socket.write_all(b"HTTP/1.1 500 no\r\nContent-Length: 4000\r\n\r\nout of memory").await.unwrap();
        });
        let broken = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(error_body(broken).await, "out of memory");
    }

    /// Nothing a provider answers is read whole without a bound: a list of
    /// models, a probe's answer and an error's body come from a server the
    /// operator pointed at. The sources are read, tests left out.
    #[test]
    fn no_answer_of_a_provider_is_read_whole_without_a_bound() {
        let mut files = Vec::new();
        rust_sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/provider"), &mut files);
        assert!(files.len() > 10, "{files:?}");
        for file in files {
            let source = std::fs::read_to_string(&file).unwrap();
            let code: String = source.split("#[cfg(test)]\nmod ").next().unwrap().split_whitespace().collect();
            for whole in [".text().await", ".text_with_charset(", ".json().await", ".json::<", ".bytes().await", ".chunk().await"] {
                assert!(!code.contains(whole), "{}: {whole} reads a body without a bound; net::read_capped and net::error_body have one", file.display());
            }
        }
    }

    /// What a URL handed back must be before it is reached, each refused
    /// without a connection: https, no user, and no address that is not
    /// public, a name's included.
    #[tokio::test]
    async fn a_url_handed_back_is_refused_unless_https_and_public() {
        let limit = std::time::Duration::from_secs(5);
        let refused = |url: &'static str| async move { public_url_client(url, None, limit).await.err().unwrap_or_default() };
        assert_eq!(refused("http://cdn.example.com/a.png?sig=1").await, "http://cdn.example.com/a.png is not https");
        assert_eq!(refused("https://u:p@cdn.example.com/a.png").await, "https://u:p@cdn.example.com/a.png carries a user or a password");
        assert_eq!(refused("https://127.0.0.1/a.png").await, "127.0.0.1 is at 127.0.0.1, which is not a public address");
        assert_eq!(refused("https://10.1.2.3/a.png").await, "10.1.2.3 is at 10.1.2.3, which is not a public address");
        assert_eq!(refused("https://169.254.169.254/latest").await, "169.254.169.254 is at 169.254.169.254, which is not a public address");
        assert_eq!(refused("https://[::1]/a.png").await, "[::1] is at ::1, which is not a public address");
        assert_eq!(refused("https://[::ffff:192.168.1.1]/a.png").await, "[::ffff:c0a8:101] is at ::ffff:192.168.1.1, which is not a public address");
        // A name is looked up and every address it has is checked.
        let local = refused("https://localhost/a.png").await;
        assert!(local.starts_with("localhost is at ") && local.ends_with(", which is not a public address"), "{local}");
        assert!(refused("not a url").await.starts_with("the address handed back is not a URL"));
        // A public address passes, and nothing is sent to it here.
        assert!(public_url_client("https://93.184.215.14/a.png", None, limit).await.is_ok());
    }

    /// The client goes where the check looked: a name pinned to the
    /// addresses checked reaches them without a second lookup (a name of
    /// `.invalid` is never in DNS), follows no redirect, and sends nothing
    /// it was not asked to. The one origin passed as `also` is taken as it
    /// is, here a stand-in on loopback.
    #[tokio::test]
    async fn the_client_is_pinned_follows_no_redirect_and_carries_no_credential() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/picture"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bytes".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", format!("{}/picture", server.uri())))
            .mount(&server)
            .await;
        let addr = *server.address();
        let pinned = direct_client(Some(("picture.invalid", &[addr])), std::time::Duration::from_secs(5)).unwrap();
        let answer = pinned.get(format!("http://picture.invalid:{}/picture", addr.port())).send().await.unwrap();
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.bytes().await.unwrap().as_ref(), b"bytes");
        let base = reqwest::Url::parse(&server.uri()).unwrap();
        let reached = public_url_client(&format!("{}/moved", server.uri()), Some(&base), std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let answer = reached.client.get(reached.url.clone()).send().await.unwrap();
        assert_eq!(answer.status(), 302, "a redirect comes back as it is");
        for request in server.received_requests().await.unwrap() {
            for header in ["authorization", "x-goog-api-key", "proxy-authorization", "cookie"] {
                assert!(request.headers.get(header).is_none(), "{header} was sent");
            }
        }
        // Another origin than `also` is checked as any other.
        let other = reqwest::Url::parse("http://127.0.0.1:1").unwrap();
        let err = public_url_client(&format!("{}/picture", server.uri()), Some(&other), std::time::Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        assert!(err.ends_with("is not https"), "{err}");
    }

    #[tokio::test]
    async fn the_database_client_follows_no_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/memory.entries/docs/e1"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/memory.entries/docs/e2"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/memory.entries/docs/e2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": {"_id": "e2"}, "meta": {}})))
            .mount(&server)
            .await;
        let db = crate::db::WardsonDbClient::from_url(&server.uri());
        let err = db.read("memory.entries", "e1").await.unwrap_err().to_string();
        assert!(err.contains("302"), "the redirect is an error, not a document: {err}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "one request, no hop");
    }

    fn rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// The trust loader reads a file by the reader embrad has too, and
    /// `reqwest` has one of its own for a bundle. Where every block is a
    /// whole certificate the two take the same ones; where one is not,
    /// `reqwest` refuses the file or takes the damaged block, and the loader
    /// takes what is whole.
    #[test]
    fn the_loader_takes_the_whole_certificates_of_a_file_as_reqwest_does() {
        let (ca_pem, _, _) = mint_ca_and_leaf();
        let (other_pem, _, _) = mint_ca_and_leaf();
        let files: Vec<(&str, String, usize)> = vec![
            ("one certificate", ca_pem.clone(), 1),
            ("two certificates", format!("{ca_pem}{other_pem}"), 2),
            ("text around the blocks", format!("# ours\n{ca_pem}\nand theirs\n{other_pem}trailing"), 2),
            ("CRLF line ends", ca_pem.replace('\n', "\r\n"), 1),
            ("no final line end", ca_pem.trim_end().to_string(), 1),
            ("not PEM", "not a certificate".to_string(), 0),
            ("empty", String::new(), 0),
            ("a block of another kind", format!("-----BEGIN X509 CRL-----\nAAAA\n-----END X509 CRL-----\n{ca_pem}"), 1),
            ("a key beside the certificate", format!("{ca_pem}-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n"), 1),
        ];
        for (what, file, whole) in &files {
            let reqwest_says = reqwest::Certificate::from_pem_bundle(file.as_bytes()).map(|certs| certs.len()).ok();
            let ours = crate::ca::cert::of_file(file.as_bytes());
            assert_eq!((ours.whole.len(), ours.passed_over, reqwest_says), (*whole, 0, Some(*whole)), "{what}");
        }
        for (what, block) in [
            ("a block without its end", "-----BEGIN CERTIFICATE-----\nAAAA\n"),
            ("a block that is not base64", "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n"),
            ("framing around what is no certificate", "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n"),
        ] {
            let ours = crate::ca::cert::of_file(format!("{ca_pem}{block}").as_bytes());
            assert_eq!((ours.whole.len(), ours.passed_over), (1, 1), "{what}, behind a whole one");
        }
    }

    /// Every client the brain builds names the OS to the host it asks: the
    /// builder every provider, probe and image call starts from, the
    /// long-lived client the chat takes, the client pinned to one host's
    /// addresses, and the one that fetches a certificate. A request that
    /// names an agent of its own is sent with that one alone. The two
    /// long-lived clients with bounds of their own (Anthropic's, the local
    /// presets') are read in `a_turn_of_every_chat_provider_names_the_os`.
    #[tokio::test]
    async fn every_client_the_brain_builds_names_the_os() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any()).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        let bound = std::time::Duration::from_secs(10);
        let at = |name: &str| format!("{}/{name}", server.uri());
        builder().timeout(bound).build().unwrap().get(at("builder")).send().await.unwrap();
        shared().get(at("shared")).send().await.unwrap();
        direct_client(None, bound).unwrap().get(at("direct")).send().await.unwrap();
        unverified(bound).get(at("unverified")).send().await.unwrap();
        // A request's own agent takes the place of the client's.
        let its_own = format!("{}+a-request-of-its-own", embra_tools_core::USER_AGENT);
        shared().get(at("its-own")).header("User-Agent", &its_own).send().await.unwrap();
        let named: Vec<(String, Vec<String>)> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| (r.url.path().to_string(), r.headers.get_all("user-agent").iter().map(|v| v.to_str().unwrap().to_string()).collect()))
            .collect();
        let os = || vec![embra_tools_core::USER_AGENT.to_string()];
        assert_eq!(
            named,
            vec![
                ("/builder".to_string(), os()),
                ("/shared".to_string(), os()),
                ("/direct".to_string(), os()),
                ("/unverified".to_string(), os()),
                ("/its-own".to_string(), vec![its_own]),
            ]
        );
    }

    /// Certificate verification is switched off in one function, and one
    /// file calls it: the fetch of a certificate authority's certificate,
    /// whose answer is trusted by the confirmed fingerprint alone. Host
    /// name verification is never switched off by itself.
    #[test]
    fn certificate_verification_is_switched_off_in_one_place_for_one_caller() {
        let mut files = Vec::new();
        rust_sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        // Spelled in pieces so this test does not read itself.
        let off = ["danger_accept_", "invalid_certs"].concat();
        let hostnames = ["danger_accept_", "invalid_hostnames"].concat();
        let call = ["net::", "unverified("].concat();
        let (mut switches, mut callers) = (Vec::new(), Vec::new());
        for file in files {
            let source = std::fs::read_to_string(&file).unwrap();
            let name = file.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap().display().to_string();
            assert!(!source.contains(&hostnames), "{name} switches host name verification off");
            for _ in source.match_indices(&off) {
                switches.push(name.clone());
            }
            if source.contains(&call) {
                callers.push(name);
            }
        }
        assert_eq!(switches, vec!["src/net.rs".to_string()], "where verification is switched off");
        assert_eq!(callers, vec!["src/ca/fetch.rs".to_string()], "who asks for the unverified client");
    }

    /// A provider keeps no client of its own, but for the one that asks the
    /// native models' server over its socket, without TLS and so without a
    /// root: each request takes the long-lived client of the roots in force. A client kept in the struct
    /// was built on the roots of the day the instance was made, and Learning
    /// Mode makes one instance for its whole loop: a certificate authority
    /// imported meanwhile would not have reached it.
    #[test]
    fn no_provider_keeps_a_client_of_its_own() {
        let mut files = Vec::new();
        let providers = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("provider");
        // The four chat wires. The image provider is made for one
        // `image_generate` call and builds a client of its own bounds then.
        for dir in ["anthropic", "gemini", "openai", "openai_compat"] {
            rust_sources(&providers.join(dir), &mut files);
        }
        assert!(files.len() >= 8, "the scan found {} provider files; the tree moved", files.len());
        let mut asked = 0;
        for file in files {
            let source = std::fs::read_to_string(&file).unwrap();
            for line in source.lines().map(str::trim) {
                // A field or a by-value parameter of the client's type; a
                // function that sends takes `&Client`.
                let kept = line.ends_with(": Client,") || line.ends_with("reqwest::Client,") || (line.contains("Client>") && line.ends_with(','));
                let kept = kept && line != "native_client: std::sync::OnceLock<reqwest::Client>,";
                assert!(!kept, "{}: a client kept by value: {line}", file.display());
                if line.contains("net::shared()") || line.contains("shared_client()") {
                    asked += 1;
                }
            }
        }
        assert!(asked >= 5, "the providers ask for the long-lived client at {asked} sites; the pattern moved");
    }

    /// #26: a client built from the bare `builder()` sets a timeout itself —
    /// the validate and probe clients a total one, the streaming and API
    /// clients the two bounds — so no reqwest client of the brain can hang
    /// on a connection that has gone dead. This reads every use of
    /// `builder()` outside this file and the three long-lived clients' own
    /// builders (`shared_through`). The local presets' client sets the
    /// connect bound alone: its reads are bounded by the model wait, on the
    /// brain's own clock, which this scan does not see
    /// (`a_server_that_never_answers_fails_the_call_when_the_wait_runs_out`
    /// and the parser's tests hold that).
    #[test]
    fn every_net_builder_sets_a_timeout() {
        let mut files = Vec::new();
        rust_sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        // Spelled in pieces so this test does not read itself. The second
        // pattern is a call of `shared_through`, whose cell is passed by
        // reference: the three long-lived clients finish their own builder.
        let calls = [["crate::net::", "builder()"].concat(), ["shared_", "through(&"].concat()];
        let mut seen = [0usize; 2];
        for file in files {
            let source = std::fs::read_to_string(&file).unwrap();
            for (which, call) in calls.iter().enumerate() {
                for (at, _) in source.match_indices(call.as_str()) {
                    seen[which] += 1;
                    let rest = &source[at..];
                    let statement = &rest[..rest.find(".build()").unwrap_or(rest.len().min(600))];
                    assert!(
                        statement.contains("timeout"),
                        "{}: a client built from {call} sets no timeout:\n{statement}",
                        file.display()
                    );
                }
            }
        }
        assert!(seen[0] >= 5, "the scan found {} builder sites; the pattern or the tree moved", seen[0]);
        assert_eq!(
            seen[1], 3,
            "the three long-lived clients: net::shared, the Anthropic stream's and the local presets'"
        );
    }
}
