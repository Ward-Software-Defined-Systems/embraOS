//! The epoch's ledger, as the swarm service keeps it (experimental).
//!
//! The ledger is a collection of the ledger's database: the second instance
//! of the database, which embrad runs beside this service
//! (`embra_boot::swarm::LEDGER_*`). The databases of an epoch's members
//! carry its records to each other on a port of their own. This service
//! does what only it can do:
//!
//! - it makes the epoch's collection (`epoch_<id>`, append-only) and names
//!   the members' databases as its peers, each by its machine's CA
//!   certificate from the charter and the places the member was reached at;
//! - it says which stream is this machine's (a binding its member signs);
//! - it carries out what the protocol says of the ledger: open it, freeze
//!   it under a pause, seal it where the leader's `declare` says
//!   (`embra_swarm::ledger`);
//! - it tells the protocol what the databases say: its own, and what each
//!   member's told it;
//! - it writes the records the intelligence asks for, and answers what it
//!   asks.
//!
//! One task does all of it, away from the service's loop: a call of the
//! database is a wait. The task looks at the database every
//! [`LOOK_EVERY`], and makes it be what it is to be at each look: a call
//! that failed is made again at the next.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use embra_swarm::chain::X509;
use embra_swarm::frame;
use embra_swarm::ledger::{self as rules, Head, NAME_LEN, Own, Seen, Stand, Told};
use embra_swarm::proto::{Endpoint, LedgerBinding, LedgerStatement};
use prost::Message as _;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

/// How often the task looks at the database.
pub const LOOK_EVERY: Duration = Duration::from_millis(500);
/// A call of the database answers within this, or did not answer.
const CALL_WITHIN: Duration = Duration::from_secs(5);

/// A record's bounds: its title and its body in bytes, how many records it
/// names and how long each name is.
pub const TITLE_MAX_BYTES: usize = 200;
pub const BODY_MAX_BYTES: usize = 64 << 10;
pub const REFS_MAX: usize = 16;
pub const REF_MAX_BYTES: usize = 128;
/// The largest document of an epoch's ledger, as the database stores it. The
/// bounds above are this service's own before it writes: what another
/// member's service writes, its database is held to this by every other one,
/// and a larger one is journaled there and shown nowhere. JSON writes a
/// control character of a body in six bytes.
const DOCUMENT_MAX: usize = 512 << 10;
const _: () = assert!(6 * BODY_MAX_BYTES + 6 * TITLE_MAX_BYTES + REFS_MAX * (REF_MAX_BYTES + 3) + (16 << 10) <= DOCUMENT_MAX);
/// The largest answer that is read of the database.
const ANSWER_MAX: usize = 64 << 20;
/// How much of a ledger's records one answer to the brain holds, as the
/// database stores them: its client reads no message past 16 MiB.
const PAGE_BYTES: usize = 8 << 20;
/// The most streams of one member a close counts. A member has one, and
/// another after its database was lost.
const STREAMS_OF_A_MEMBER: usize = 16;
/// How many records one answer carries at most.
pub const PAGE_MAX: u64 = 100;

/// The database's list of the ledgers this machine fetched from a holder: a
/// collection of its own, read by nobody else. An epoch's ledger this
/// machine keeps as a member is not in it.
pub const FETCHED: &str = "fetched_ledgers";

/// What a record is refused with in an epoch's first moment: its stream
/// has no binding yet.
pub const NOT_BOUND: &str = "this instance's stream of the epoch's ledger is not bound to it yet: try again in a moment";

/// The kinds of the records this service writes of its own: no record of
/// the intelligence has a kind that begins so (a kind's name has no dot).
pub const KIND_BINDING: &str = "swarm.binding";
pub const KIND_CHARTER: &str = "swarm.charter";
pub const KIND_LOG: &str = "swarm.log";

/// Where the ledger's database is, and the key it is asked with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct At {
    /// Its API on loopback.
    pub address: SocketAddr,
    pub key_file: PathBuf,
    /// The port every member's ledger database is read at by the others.
    pub replication_port: u16,
}

/// Why a call of the database came to nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// It did not answer.
    Unreached(String),
    /// It answered and refused: the status, its code and its words.
    Refused { status: u16, code: String, message: String },
    /// Its answer did not read.
    Unread(String),
}

impl Fault {
    fn is(&self, code: &str) -> bool {
        matches!(self, Fault::Refused { code: said, .. } if said == code)
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Unreached(why) => write!(f, "the ledger's database does not answer ({why})"),
            Fault::Refused { code, .. } if code == "INSUFFICIENT_STORAGE" => f.write_str(&nearly_full()),
            Fault::Refused { status, code, message } => write!(f, "the ledger's database refused ({status} {code}: {message})"),
            Fault::Unread(why) => write!(f, "the ledger's database's answer does not read ({why})"),
        }
    }
}

/// What is said of a database of this machine's that takes nothing new: its
/// own words name a flag of its program.
fn nearly_full() -> String {
    format!("DATA is nearly full on this machine: the ledger's database takes nothing new while less than {} MiB are free there", embra_boot::layout::DATABASE_FLOOR_MIB)
}

/// How this machine's database begins that refusal. It stands as the error
/// on the link of the peer whose changes were not taken, and that peer
/// answered.
const NO_ROOM: &str = "No room: ";

/// A collection's seal as the database says it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seal {
    pub heads: Vec<Head>,
    pub statement: Value,
    /// One hash over the collection's name, the heads and the statement,
    /// in hex: two databases that show the same one sealed the same.
    pub digest: String,
}

/// A collection's replication as the database says it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Replica {
    /// This database's own stream of the collection.
    pub origin: [u8; NAME_LEN],
    /// Each stream's head that is on its disk.
    pub streams: Vec<Head>,
    /// The label it is frozen under, and what it tells while it is.
    pub frozen: Option<(String, Vec<Head>)>,
    pub sealing: Option<Seal>,
    pub sealed: Option<Seal>,
    /// How many changes the seal set aside.
    pub discarded: u64,
    /// How many streams it has places for, where it says so.
    pub streams_max: Option<usize>,
}

impl Replica {
    /// What it tells another database as held.
    pub fn tells(&self) -> &[Head] {
        match (&self.sealed, &self.frozen) {
            (Some(seal), _) => &seal.heads,
            (None, Some((_, heads))) => heads,
            (None, None) => &self.streams,
        }
    }
}

/// What a peer's database said of one collection when it last answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Link {
    /// It answered, and no try since then failed.
    pub answers: bool,
    /// Why the last try failed, when it did.
    pub error: Option<String>,
    /// It answered, and this machine's own database had no room for its
    /// changes.
    pub no_room_here: bool,
    pub frozen: Option<String>,
    pub streams: Vec<Head>,
    pub sealed: Option<Seal>,
}

/// A peer as the database says it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Peer {
    pub name: String,
    /// The SHA-256 of its anchor certificate, in hex.
    pub anchor: String,
    pub addresses: Vec<String>,
    /// By collection: whether it is served, whether it is read, and what
    /// the reading met.
    pub shares: BTreeMap<String, (bool, bool, Option<Link>)>,
}

/// A peer as this service wants it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerWanted {
    /// The certificate it is known by, as PEM.
    pub anchor: String,
    pub addresses: Vec<String>,
    /// By collection: whether it is served, and whether it is read.
    pub shares: BTreeMap<String, (bool, bool)>,
}

/// The ledger's database, as far as this service asks it.
pub trait Db: Send + Sync + 'static {
    /// A collection's replication. `COLLECTION_NOT_FOUND` and
    /// `NOT_REPLICATED` are refusals like any other.
    fn replica(&self, collection: &str) -> impl Future<Output = Result<Replica, Fault>> + Send;
    /// Makes a collection that is replicated and append-only. One that is
    /// there is left as it is.
    fn make(&self, collection: &str) -> impl Future<Output = Result<(), Fault>> + Send;
    fn collections(&self) -> impl Future<Output = Result<Vec<String>, Fault>> + Send;
    fn peers(&self) -> impl Future<Output = Result<Vec<Peer>, Fault>> + Send;
    fn put_peer(&self, name: &str, wanted: &PeerWanted) -> impl Future<Output = Result<(), Fault>> + Send;
    fn thaw(&self, collection: &str) -> impl Future<Output = Result<(), Fault>> + Send;
    fn freeze(&self, collection: &str, label: &str) -> impl Future<Output = Result<(), Fault>> + Send;
    fn seal(&self, collection: &str, heads: &[Head], statement: &Value) -> impl Future<Output = Result<(), Fault>> + Send;
    /// A document by its id, as it is stored; `None` where there is none.
    fn document(&self, collection: &str, id: &str) -> impl Future<Output = Result<Option<Value>, Fault>> + Send;
    /// Writes a document, and answers it as it is stored.
    fn insert(&self, collection: &str, document: Value) -> impl Future<Output = Result<Value, Fault>> + Send;
    /// The documents a query finds, and the answer's `meta`.
    fn query(&self, collection: &str, query: Value) -> impl Future<Output = Result<(Vec<Value>, Value), Fault>> + Send;
}

// ----- the database over HTTPS

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(Deserialize)]
struct HeadJson {
    origin: String,
    oseq: u64,
    hash: String,
}

#[derive(Deserialize)]
struct SealedHeadJson {
    oseq: u64,
    hash: String,
}

#[derive(Deserialize)]
struct SealJson {
    heads: BTreeMap<String, SealedHeadJson>,
    #[serde(default)]
    statement: Value,
    digest: String,
}

#[derive(Deserialize)]
struct FrozenJson {
    label: String,
    #[serde(default)]
    streams: Vec<HeadJson>,
}

#[derive(Deserialize)]
struct ReplicaJson {
    origin: String,
    #[serde(default)]
    streams: Vec<HeadJson>,
    frozen: Option<FrozenJson>,
    sealing: Option<SealJson>,
    sealed: Option<SealJson>,
    #[serde(default)]
    discarded: u64,
    streams_max: Option<usize>,
}

#[derive(Deserialize)]
struct LinkJson {
    reached_at: Option<String>,
    error: Option<String>,
    #[serde(default)]
    streams: Vec<HeadJson>,
    frozen: Option<String>,
    sealed: Option<SealJson>,
}

#[derive(Deserialize)]
struct ShareJson {
    #[serde(default)]
    serve: bool,
    #[serde(default)]
    pull: bool,
    link: Option<LinkJson>,
}

#[derive(Deserialize)]
struct PeerJson {
    name: String,
    #[serde(default)]
    anchor: String,
    #[serde(default)]
    addresses: Vec<String>,
    #[serde(default)]
    collections: BTreeMap<String, ShareJson>,
}

fn head_of(origin: &str, oseq: u64, hash: &str) -> Result<Head, Fault> {
    match (unhex(origin), unhex(hash)) {
        (Some(origin), Some(hash)) => Ok(Head { origin, oseq, hash }),
        _ => Err(Fault::Unread("a stream's name or a change's hash is no 32 bytes in hex".to_string())),
    }
}

fn heads_of(heads: Vec<HeadJson>) -> Result<Vec<Head>, Fault> {
    let mut heads = heads.iter().map(|head| head_of(&head.origin, head.oseq, &head.hash)).collect::<Result<Vec<_>, _>>()?;
    heads.sort();
    Ok(heads)
}

fn seal_of(seal: SealJson) -> Result<Seal, Fault> {
    let mut heads = seal.heads.iter().map(|(origin, head)| head_of(origin, head.oseq, &head.hash)).collect::<Result<Vec<_>, _>>()?;
    heads.sort();
    Ok(Seal { heads, statement: seal.statement, digest: seal.digest })
}

fn replica_of(data: Value) -> Result<Replica, Fault> {
    let said: ReplicaJson = serde_json::from_value(data).map_err(|e| Fault::Unread(e.to_string()))?;
    Ok(Replica {
        origin: unhex(&said.origin).ok_or_else(|| Fault::Unread("the collection's own stream is no 32 bytes in hex".to_string()))?,
        streams: heads_of(said.streams)?,
        frozen: said.frozen.map(|frozen| heads_of(frozen.streams).map(|heads| (frozen.label, heads))).transpose()?,
        sealing: said.sealing.map(seal_of).transpose()?,
        sealed: said.sealed.map(seal_of).transpose()?,
        discarded: said.discarded,
        streams_max: said.streams_max,
    })
}

fn peer_of(said: PeerJson) -> Result<Peer, Fault> {
    let mut shares = BTreeMap::new();
    for (collection, share) in said.collections {
        let link = share
            .link
            .map(|link| {
                let no_room_here = link.error.as_deref().is_some_and(|why| why.starts_with(NO_ROOM));
                Ok::<_, Fault>(Link {
                    answers: link.reached_at.is_some() && (link.error.is_none() || no_room_here),
                    error: link.error.filter(|_| !no_room_here),
                    no_room_here,
                    frozen: link.frozen,
                    streams: heads_of(link.streams)?,
                    sealed: link.sealed.map(seal_of).transpose()?,
                })
            })
            .transpose()?;
        shares.insert(collection, (share.serve, share.pull, link));
    }
    Ok(Peer { name: said.name, anchor: said.anchor, addresses: said.addresses, shares })
}

/// A seal's heads as the database is told them.
fn heads_json(heads: &[Head]) -> Value {
    Value::Object(heads.iter().map(|head| (hex(&head.origin), json!({"oseq": head.oseq, "hash": hex(&head.hash)}))).collect())
}

/// The ledger's database over HTTPS on loopback: under its own name
/// beneath `localhost`, its certificate verified under the machine's CA,
/// asked with the key embrad wrote for it.
pub struct HttpDb {
    ca: PathBuf,
    at: At,
    /// Made at the first call that finds the CA's certificate, which may
    /// come after this service started. The database's key is not in it:
    /// embrad makes another before each start of the database, and starts
    /// one that ended again without a word to this service.
    client: tokio::sync::OnceCell<reqwest::Client>,
}

impl HttpDb {
    pub fn new(ca: PathBuf, at: At) -> Self {
        Self { ca, at, client: tokio::sync::OnceCell::new() }
    }

    fn client(&self) -> Result<reqwest::Client, String> {
        let authority = embra_common::tls::Authority::from_file(&self.ca).map_err(|e| e.to_string())?;
        embra_common::tls::ledger_client(&authority, self.at.address.ip())
            .map_err(|e| e.to_string())?
            .timeout(CALL_WITHIN)
            .connect_timeout(CALL_WITHIN)
            .build()
            .map_err(|e| format!("the ledger database's client could not be made ({e})"))
    }

    /// The key of the database that runs now, as a request carries it.
    fn bearer(&self) -> Result<reqwest::header::HeaderValue, String> {
        let key = std::fs::read_to_string(&self.at.key_file).map_err(|e| format!("the ledger database's key could not be read at {} ({e})", self.at.key_file.display()))?;
        embra_common::tls::database_bearer(key.trim()).map_err(|e| e.to_string())
    }

    /// One call: the answer's `data` and `meta`.
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<(Value, Value), Fault> {
        let client = self.client.get_or_try_init(|| async { self.client() }).await.map_err(Fault::Unreached)?;
        let bearer = self.bearer().map_err(Fault::Unreached)?;
        let base = format!("https://{}.localhost:{}", embra_common::tls::LEDGER_SERVICE, self.at.address.port());
        let mut request = client.request(method, format!("{base}{path}")).header(reqwest::header::AUTHORIZATION, bearer);
        if let Some(body) = body {
            request = request.json(body);
        }
        let mut answered = request.send().await.map_err(|e| Fault::Unreached(with_causes(&e)))?;
        let status = answered.status().as_u16();
        let mut body = Vec::new();
        while let Some(more) = answered.chunk().await.map_err(|e| Fault::Unread(with_causes(&e)))? {
            if body.len() + more.len() > ANSWER_MAX {
                return Err(Fault::Unread(format!("its answer is over {} MiB", ANSWER_MAX >> 20)));
            }
            body.extend_from_slice(&more);
        }
        let mut said: Value = serde_json::from_slice(&body).map_err(|e| Fault::Unread(with_causes(&e)))?;
        if !(200..300).contains(&status) || said.get("ok").and_then(Value::as_bool) != Some(true) {
            let error = said.get("error");
            let text = |name: &str| error.and_then(|error| error.get(name)).and_then(Value::as_str).unwrap_or_default().to_string();
            return Err(Fault::Refused { status, code: text("code"), message: text("message") });
        }
        Ok((said.get_mut("data").map(Value::take).unwrap_or(Value::Null), said.get_mut("meta").map(Value::take).unwrap_or(Value::Null)))
    }
}

/// An error with what caused it: reqwest's own words name the URL alone.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut said = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        said.push_str(": ");
        said.push_str(&inner.to_string());
        cause = inner.source();
    }
    said
}

impl Db for HttpDb {
    async fn replica(&self, collection: &str) -> Result<Replica, Fault> {
        let (data, _) = self.call(reqwest::Method::GET, &format!("/{collection}/replication"), None).await?;
        replica_of(data)
    }

    async fn make(&self, collection: &str) -> Result<(), Fault> {
        let replication = format!("/{collection}/replication");
        match self.call(reqwest::Method::POST, "/_collections", Some(&json!({"name": collection}))).await {
            Ok(_) => {}
            // What a collection takes is fixed as it is enabled, and one an
            // earlier release enabled was given no largest document.
            Err(fault) if fault.is("COLLECTION_EXISTS") => match self.call(reqwest::Method::GET, &replication, None).await {
                Ok(_) => return Ok(()),
                Err(fault) if fault.is("NOT_REPLICATED") => {}
                Err(fault) => return Err(fault),
            },
            Err(fault) => return Err(fault),
        }
        self.call(reqwest::Method::PUT, &replication, Some(&json!({"admit": "all", "append_only": true, "document_max": DOCUMENT_MAX}))).await.map(|_| ())
    }

    async fn document(&self, collection: &str, id: &str) -> Result<Option<Value>, Fault> {
        match self.call(reqwest::Method::GET, &format!("/{collection}/docs/{id}"), None).await {
            Ok((data, _)) => Ok(Some(data)),
            Err(fault) if fault.is("DOCUMENT_NOT_FOUND") => Ok(None),
            Err(fault) => Err(fault),
        }
    }

    async fn collections(&self) -> Result<Vec<String>, Fault> {
        let (data, _) = self.call(reqwest::Method::GET, "/_collections", None).await?;
        let listed = data.as_array().ok_or_else(|| Fault::Unread("the collections are no list".to_string()))?;
        Ok(listed.iter().filter_map(|collection| collection.get("name").and_then(Value::as_str).map(str::to_string)).collect())
    }

    async fn peers(&self) -> Result<Vec<Peer>, Fault> {
        let (mut data, _) = self.call(reqwest::Method::GET, "/_replication/peers", None).await?;
        let listed = data.get_mut("peers").map(Value::take).ok_or_else(|| Fault::Unread("the answer names no peers".to_string()))?;
        let said: Vec<PeerJson> = serde_json::from_value(listed).map_err(|e| Fault::Unread(e.to_string()))?;
        said.into_iter().map(peer_of).collect()
    }

    async fn put_peer(&self, name: &str, wanted: &PeerWanted) -> Result<(), Fault> {
        let collections: serde_json::Map<String, Value> =
            wanted.shares.iter().map(|(collection, (serve, pull))| (collection.clone(), json!({"serve": serve, "pull": pull}))).collect();
        let body = json!({"anchor": wanted.anchor, "addresses": wanted.addresses, "collections": collections});
        self.call(reqwest::Method::PUT, &format!("/_replication/peers/{name}"), Some(&body)).await.map(|_| ())
    }

    async fn thaw(&self, collection: &str) -> Result<(), Fault> {
        self.call(reqwest::Method::POST, &format!("/{collection}/replication/thaw"), None).await.map(|_| ())
    }

    async fn freeze(&self, collection: &str, label: &str) -> Result<(), Fault> {
        self.call(reqwest::Method::POST, &format!("/{collection}/replication/freeze"), Some(&json!({"label": label}))).await.map(|_| ())
    }

    async fn seal(&self, collection: &str, heads: &[Head], statement: &Value) -> Result<(), Fault> {
        let body = json!({"heads": heads_json(heads), "statement": statement});
        self.call(reqwest::Method::POST, &format!("/{collection}/replication/seal"), Some(&body)).await.map(|_| ())
    }

    async fn insert(&self, collection: &str, document: Value) -> Result<Value, Fault> {
        self.call(reqwest::Method::POST, &format!("/{collection}/docs"), Some(&document)).await.map(|(data, _)| data)
    }

    async fn query(&self, collection: &str, query: Value) -> Result<(Vec<Value>, Value), Fault> {
        let (data, meta) = self.call(reqwest::Method::POST, &format!("/{collection}/query"), Some(&query)).await?;
        match data {
            Value::Array(found) => Ok((found, meta)),
            _ => Err(Fault::Unread("a query's answer is no list".to_string())),
        }
    }
}

// ----- what the service says to the database, and reads from it

/// The collection an epoch's ledger is.
pub fn collection_of(epoch: &[u8]) -> String {
    format!("epoch_{}", hex(epoch))
}

/// The epoch a collection is the ledger of.
pub fn epoch_of(collection: &str) -> Option<[u8; 16]> {
    unhex(collection.strip_prefix("epoch_")?)
}

/// The name a machine's database is a peer under: the same for every
/// epoch the machine is in.
pub fn peer_name(ca_certificate: &[u8]) -> String {
    format!("embra-{}", &hex(ring::digest::digest(&ring::digest::SHA256, ca_certificate).as_ref())[..32])
}

/// A certificate as PEM: what the database knows a peer by.
pub fn pem_of(der: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(der.len() / 3 * 4 + 4);
    for chunk in der.chunks(3) {
        let bits = chunk.iter().fold(0u32, |bits, byte| bits << 8 | u32::from(*byte)) << (8 * (3 - chunk.len()));
        for place in 0..4 {
            text.push(if place <= chunk.len() { LETTERS[(bits >> (18 - 6 * place) & 63) as usize] as char } else { '=' });
        }
    }
    let dashes = "-".repeat(5);
    let mut pem = format!("{dashes}BEGIN CERTIFICATE{dashes}\n");
    for line in text.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str(&format!("{dashes}END CERTIFICATE{dashes}\n"));
    pem
}

/// Where a member's ledger database is read: each place the member was
/// reached at, with the ledger's port in its own port's place. A place on
/// a link carries the card it was reached through.
pub fn addresses_of(reach: &[Endpoint], port: u16) -> Vec<String> {
    let mut addresses = Vec::new();
    for place in reach {
        let address = match place.ip.len() {
            4 => {
                let octets: [u8; 4] = place.ip.as_slice().try_into().unwrap_or_default();
                format!("{}:{port}", std::net::Ipv4Addr::from(octets))
            }
            16 => {
                let octets: [u8; 16] = place.ip.as_slice().try_into().unwrap_or_default();
                let address = std::net::Ipv6Addr::from(octets);
                if place.scope != 0 { format!("[{address}%{}]:{port}", place.scope) } else { format!("[{address}]:{port}") }
            }
            _ => continue,
        };
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    addresses.truncate(16);
    addresses
}

/// What a seal carries as its statement: the protocol's own, encoded.
/// Every member writes the same bytes, so every database shows the same
/// digest.
pub fn statement_json(statement: &LedgerStatement) -> Value {
    json!({"embra_swarm_ledger_statement": hex(&statement.encode_to_vec())})
}

/// The protocol's statement a seal carries, when it carries one.
pub fn statement_of(statement: &Value) -> Option<LedgerStatement> {
    let bytes = bytes_of(statement.get("embra_swarm_ledger_statement")?.as_str()?)?;
    LedgerStatement::decode(bytes.as_slice()).ok()
}

/// The epoch this machine holds, and a machine of its charter, as the
/// protocol's node says them (`Node::ledger_epoch`): a machine's CA
/// certificate is what its database is known by, and the machine that
/// formed the epoch writes the charter's record.
pub use embra_swarm::node::{LedgerEpoch as Epoch, LedgerMachine as Machine};

fn is_member(epoch: &Epoch, machine: usize) -> bool {
    machine < 32 && epoch.members & (1 << machine) != 0
}

fn majority(epoch: &Epoch) -> usize {
    epoch.members.count_ones() as usize / 2 + 1
}

/// The peer a machine of the epoch is to be in the database: known by its
/// CA certificate, read at the places it was reached at, and served and
/// read while it is a member. What a machine wrote before it was removed is
/// still its record: the members that read it hand it to each other.
/// Nothing says of a later one that it is later, so its database is read no
/// more. The collections of other epochs it shares with this machine stay
/// as they are.
pub fn peer_wanted(machine: &Machine, member: bool, collection: &str, port: u16, held: Option<&Peer>) -> PeerWanted {
    let mut shares: BTreeMap<String, (bool, bool)> = held.map(|peer| peer.shares.iter().map(|(name, (serve, pull, _))| (name.clone(), (*serve, *pull))).collect()).unwrap_or_default();
    shares.insert(collection.to_string(), (member, member));
    let mut addresses = addresses_of(&machine.reach, port);
    // A place it was read at before and is not reached at now is kept
    // behind the others: the member may be back there.
    for address in held.map(|peer| peer.addresses.as_slice()).unwrap_or_default() {
        if !addresses.contains(address) && addresses.len() < 16 {
            addresses.push(address.clone());
        }
    }
    PeerWanted { anchor: pem_of(&machine.ca_certificate), addresses, shares }
}

/// The peers this machine's database is to have for the epoch, each by its
/// name: every other member that was reached somewhere, and a machine that
/// is one no more and is held as a peer, where it is not held so already.
/// This machine's own is none of them.
pub fn peers_wanted(me: usize, members: u32, machines: &[Machine], collection: &str, port: u16, held: &[Peer]) -> Vec<(String, PeerWanted)> {
    let mut wanted = Vec::new();
    for (machine, of) in machines.iter().enumerate().filter(|(machine, _)| *machine != me) {
        let name = peer_name(&of.ca_certificate);
        let has = held.iter().find(|peer| peer.name == name);
        let member = machine < 32 && members & (1 << machine) != 0;
        if !member && has.is_none() {
            continue;
        }
        let peer = peer_wanted(of, member, collection, port, has);
        if !peer.addresses.is_empty() && !has.is_some_and(|has| peer_is(has, &peer, &of.ca_certificate)) {
            wanted.push((name, peer));
        }
    }
    wanted
}

/// The record that binds a stream to its member: written under the
/// stream's own name, and only for the stream the binding names.
pub fn binding_document(origin: &[u8; NAME_LEN], binding: &LedgerBinding, at_ms: u64) -> Option<Value> {
    (binding.origin == origin).then(|| json!({"_id": format!("{}.binding", hex(origin)), "kind": KIND_BINDING, "binding": hex(&binding.encode_to_vec()), "at_ms": at_ms}))
}

/// Whether a peer the database holds is the one wanted.
fn peer_is(held: &Peer, wanted: &PeerWanted, ca_certificate: &[u8]) -> bool {
    let shares: BTreeMap<String, (bool, bool)> = held.shares.iter().map(|(name, (serve, pull, _))| (name.clone(), (*serve, *pull))).collect();
    held.anchor == hex(ring::digest::digest(&ring::digest::SHA256, ca_certificate).as_ref()) && held.addresses == wanted.addresses && shares == wanted.shares
}

/// What a machine's database said of the collection when it last answered:
/// its peer's link, while no try since then failed.
fn link_of<'a>(machine: &Machine, collection: &str, peers: &'a [Peer]) -> Option<&'a Link> {
    let name = peer_name(&machine.ca_certificate);
    let (_, _, link) = peers.iter().find(|peer| peer.name == name)?.shares.get(collection)?;
    link.as_ref()
}

/// What the protocol is told of the ledgers: this machine's own database,
/// and each machine's as it told this one when it last answered. A
/// machine whose database did not answer at the last try says nothing.
/// `nobodys` are the streams that are no member's: anyone who writes to a
/// member's database makes as many as it likes, and the epoch's end names
/// the head of every stream it is told of, in one entry. They are told to
/// nobody, and the seal sets them aside. Once this machine's database has no
/// place for a further stream, one that a member tells and it does not hold
/// is left out too: it would be waited for in vain.
pub fn seen_of(me: usize, machines: &[Machine], collection: &str, own: Option<&Replica>, peers: &[Peer], nobodys: &BTreeSet<[u8; NAME_LEN]>) -> Seen {
    let theirs = |heads: &[Head]| heads.iter().filter(|head| !nobodys.contains(&head.origin)).copied().collect::<Vec<_>>();
    let is_full = |replica: &&Replica| replica.streams_max.is_some_and(|max| replica.streams.len() >= max);
    let held: Option<BTreeSet<[u8; NAME_LEN]>> = own.filter(is_full).map(|replica| replica.streams.iter().map(|head| head.origin).collect());
    let own = own.map(|replica| Own {
        frozen: replica.frozen.as_ref().map(|(label, _)| label.clone()),
        heads: theirs(&replica.streams),
        unsure: false,
        seal: replica.sealed.as_ref().or(replica.sealing.as_ref()).map(|seal| seal.heads.clone()),
    });
    let members = machines
        .iter()
        .enumerate()
        .map(|(machine, of)| {
            let link = link_of(of, collection, peers).filter(|link| machine != me && link.answers)?;
            let mut heads = theirs(&link.streams);
            heads.retain(|head| held.as_ref().is_none_or(|held| held.contains(&head.origin)));
            Some(Told { frozen: link.frozen.clone(), heads })
        })
        .collect();
    Seen { own, members }
}

/// Whether this machine's database holds its own streams of the epoch's ledger
/// as far as the other members' databases tell of them. `of` is whose a stream
/// is: one whose binding is not here yet can be this machine's, and one that
/// this database has no place for is never here. Where there are `others` and
/// none of their databases answers, nobody has told; where there are none,
/// nobody will. One that answers is enough: a record that stands at a member
/// alone whose database does not answer now is written a second time.
fn holds_its_own_streams(others: &[&Machine], collection: &str, replica: &Replica, peers: &[Peer], of: impl Fn(&[u8; NAME_LEN]) -> Owner) -> bool {
    let links: Vec<&Link> = others.iter().filter_map(|machine| link_of(machine, collection, peers)).filter(|link| link.answers).collect();
    let is_full = replica.streams_max.is_some_and(|max| replica.streams.len() >= max);
    let here = |told: &Head| match of(&told.origin) {
        Owner::Another | Owner::Nobody => true,
        Owner::This | Owner::Unknown => replica.streams.iter().find(|held| held.origin == told.origin).map_or(is_full, |held| held.oseq >= told.oseq),
    };
    others.is_empty() || !links.is_empty() && links.iter().all(|link| link.streams.iter().all(here))
}

/// Whose a stream is, as far as its binding was read here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    This,
    Another,
    Nobody,
    Unknown,
}

/// What each member in effect tells of the collection as held: this
/// machine's own database by what it tells others, each other member's by
/// what it told this one last (a member that does not answer now told it
/// then).
pub fn told_by(me: usize, members: u32, machines: &[Machine], collection: &str, own: Option<&Replica>, peers: &[Peer]) -> Vec<Vec<Head>> {
    machines
        .iter()
        .enumerate()
        .filter(|(machine, _)| *machine < 32 && members & (1 << machine) != 0)
        .map(|(machine, of)| {
            if machine == me {
                own.map(|replica| replica.tells().to_vec()).unwrap_or_default()
            } else {
                link_of(of, collection, peers).map(|link| link.streams.clone()).unwrap_or_default()
            }
        })
        .collect()
}

/// How many of those members hold change `oseq` of the stream `origin`.
pub fn held_by(told: &[Vec<Head>], origin: &[u8; NAME_LEN], oseq: u64) -> usize {
    told.iter().filter(|heads| heads.iter().any(|head| head.origin == *origin && head.oseq >= oseq)).count()
}

/// How far a majority of those members holds the stream `origin`: the
/// highest change that as many of them reach.
pub fn settled_upto(told: &[Vec<Head>], origin: &[u8; NAME_LEN], majority: usize) -> u64 {
    let mut reached: Vec<u64> = told.iter().map(|heads| heads.iter().find(|head| head.origin == *origin).map_or(0, |head| head.oseq)).collect();
    reached.sort_unstable_by(|a, b| b.cmp(a));
    majority.checked_sub(1).and_then(|place| reached.get(place)).copied().unwrap_or(0)
}

/// A record the intelligence asks to be written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub kind: String,
    pub title: String,
    pub body: String,
    /// The records it speaks of, by their ids.
    pub refs: Vec<String>,
}

/// Why a record is not written as it is, when it is not.
pub fn record_fault(record: &Record) -> Option<String> {
    if !frame::kind_name_ok(&record.kind) {
        return Some(format!(
            "a record's kind is a lowercase letter, then lowercase letters, digits, _ or -, {} bytes at most",
            frame::KIND_NAME_MAX_BYTES
        ));
    }
    if record.title.trim().is_empty() || record.title.len() > TITLE_MAX_BYTES || record.title.chars().any(char::is_control) {
        return Some(format!("a record's title is one line of {TITLE_MAX_BYTES} bytes at most, and not empty"));
    }
    if record.body.len() > BODY_MAX_BYTES {
        return Some(format!("a record's body is {} KiB at most; this one is {} bytes", BODY_MAX_BYTES >> 10, record.body.len()));
    }
    if record.refs.len() > REFS_MAX || record.refs.iter().any(|named| named.is_empty() || named.len() > REF_MAX_BYTES || named.chars().any(|c| c.is_control() || c.is_whitespace())) {
        return Some(format!("a record names {REFS_MAX} records at most, each by its id"));
    }
    None
}

/// A record of the ledger, as it is answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub refs: Vec<String>,
    /// The member whose stream it is in, when the stream is bound to one.
    pub member: Option<usize>,
    /// The member the record says it is of: read where no binding is.
    pub said_member: Option<usize>,
    pub at_ms: u64,
    pub origin: [u8; NAME_LEN],
    pub oseq: u64,
    /// How many members in effect tell it as held, and whether they are a
    /// majority.
    pub held_by: usize,
    pub settled: bool,
}

/// What is asked of the ledger's records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// The epoch whose ledger is asked; empty: the one this machine is in.
    pub epoch: Vec<u8>,
    /// Records of this kind alone, when one is named.
    pub kind: String,
    /// One record, by its id.
    pub id: String,
    /// The service's own records too (bindings, the charter, the log).
    pub with_the_services_own: bool,
    pub limit: u64,
    /// The answer before named this as where it ended.
    pub after: String,
}

/// A page of records, oldest first as each stream wrote them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub records: Vec<Found>,
    /// Where the next page begins, when there is more.
    pub next: String,
    /// Where the ledger stands, as its database says it, for a ledger of
    /// an epoch this machine is not in (`query_held`); none for the epoch
    /// this instance is in, whose stand is the protocol's.
    pub held: Option<Status>,
}

/// A stream as the ledger's status says it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamSaid {
    pub origin: [u8; NAME_LEN],
    pub member: Option<usize>,
    /// How far this machine holds it, and how far a majority tells it.
    pub held: u64,
    pub settled: u64,
}

/// A member's database as the ledger's status says it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeerSaid {
    pub member: usize,
    pub answers: bool,
    pub error: String,
    pub frozen: Option<String>,
    /// How many changes this machine holds that the member does not tell.
    pub behind: u64,
}

/// The ledger as this machine's service sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// Why the ledger's database does not answer, when it does not.
    pub database: String,
    /// Why it takes nothing new, when it answers and takes nothing.
    pub no_room: String,
    pub epoch: Vec<u8>,
    pub collection: String,
    pub frozen: Option<String>,
    /// The seal's digest and whether it is taken.
    pub seal: Option<(String, bool)>,
    pub set_aside: u64,
    pub streams: Vec<StreamSaid>,
    pub peers: Vec<PeerSaid>,
    /// The ledgers this machine's database holds, by epoch.
    pub held: Vec<Vec<u8>>,
    /// Where each of them stands but the epoch this instance is in's, as
    /// the database says it now.
    pub held_stands: Vec<HeldSaid>,
}

/// Where a ledger this machine holds of another epoch stands, as its
/// database says it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeldSaid {
    pub epoch: Vec<u8>,
    /// Why its database did not say it, when it did not.
    pub database: String,
    pub frozen: Option<String>,
    /// The seal's digest, and whether it is taken.
    pub seal: Option<(String, bool)>,
}

/// The label a collection is frozen under, as its replica says it.
fn frozen_said(replica: &Replica) -> Option<String> {
    replica.frozen.as_ref().map(|(label, _)| label.clone())
}

/// A collection's seal as its replica says it: the digest, and whether it
/// is taken (a seal that waits for its changes is not).
fn seal_said(replica: &Replica) -> Option<(String, bool)> {
    replica.sealed.as_ref().map(|seal| (seal.digest.clone(), true)).or(replica.sealing.as_ref().map(|seal| (seal.digest.clone(), false)))
}

/// What the gRPC service asks of the task.
pub enum Ask {
    Append { record: Record, reply: oneshot::Sender<Result<Found, String>> },
    Query { query: Query, reply: oneshot::Sender<Result<Page, String>> },
    Status { reply: oneshot::Sender<Status> },
    /// This machine holds the sealed ledger of `epoch`: `machine`, which
    /// it was paired with, may read it here.
    Grant { epoch: Vec<u8>, machine: Machine, reply: oneshot::Sender<Result<String, String>> },
    /// `machine` holds the sealed ledger of `epoch` and granted it: read
    /// it there.
    Fetch { epoch: Vec<u8>, machine: Machine, reply: oneshot::Sender<Result<String, String>> },
}

/// What the service's loop tells the task.
pub enum Cmd {
    /// The epoch this machine is in, as it is now; or none.
    Epoch(Option<Box<Epoch>>),
    /// What the protocol says the database is to be.
    Make(Stand),
    /// The member's word that this machine's stream is its own.
    Bound(LedgerBinding),
    /// Entries of this machine's own log of an epoch that took effect. A
    /// service that starts hands all of them over again, and before it names
    /// the epoch.
    Mirror { epoch: Vec<u8>, entries: Vec<Mirrored> },
    Ask(Ask),
}

/// An entry of this machine's own log, as the ledger records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mirrored {
    pub seq: u64,
    /// It was read back from the log as the service started, and can be a
    /// record since before.
    pub read_back: bool,
    pub kind: String,
    pub term: u64,
    pub at_ms: u64,
    /// What the entry says, in a line.
    pub said: String,
}

/// What the task tells the service's loop.
#[derive(Clone, Debug, PartialEq)]
pub enum Said {
    /// What the databases say: for the protocol.
    Seen(Seen),
    /// This machine's stream of the epoch's ledger has no binding yet.
    Unbound([u8; NAME_LEN]),
    /// The epoch's seal is in this machine's own database, or in a
    /// member's: what it says of the epoch's end.
    Sealed(LedgerStatement),
    /// How much this machine's database holds of the epoch's ledger: said
    /// when it moved, for the epoch's line.
    Counted(Counts),
}

/// How much this machine's database holds of the epoch's ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Its records, the service's own among them: every stream's last.
    pub records: u64,
    /// How many of them a majority of the members in effect holds.
    pub settled: u64,
    /// The seal's digest, once the database took the seal.
    pub digest: String,
}

/// What `replica` holds of a ledger whose members tell `told`.
pub fn counted(replica: &Replica, told: &[Vec<Head>], majority: usize) -> Counts {
    Counts {
        records: replica.streams.iter().map(|head| head.oseq).sum(),
        settled: replica.streams.iter().map(|head| settled_upto(told, &head.origin, majority).min(head.oseq)).sum(),
        digest: replica.sealed.as_ref().map(|seal| seal.digest.clone()).unwrap_or_default(),
    }
}

/// The task's state.
pub struct Worker<D: Db> {
    db: D,
    port: u16,
    out: mpsc::Sender<Said>,
    epoch: Option<Box<Epoch>>,
    /// What the protocol last said the database is to be, until it is.
    make: Option<Stand>,
    /// The streams this task wrote the binding of, or found bound.
    bound: Vec<[u8; NAME_LEN]>,
    binding: Option<LedgerBinding>,
    /// The entries that are to be records, each with the epoch it is of.
    mirror: VecDeque<(Vec<u8>, Mirrored)>,
    /// Those of them that are records already, by their place in the log, and
    /// whether that was looked up behind everything a member's database tells:
    /// then it is looked up no more in this service's life.
    logged: Option<(BTreeSet<u64>, bool)>,
    /// The log line that says why an entry waits was written.
    said_it_waits: bool,
    charter_written: bool,
    /// What the database said at the last look.
    replica: Option<Replica>,
    peers: Vec<Peer>,
    fault: Option<Fault>,
    /// The members the streams are bound to, as their bindings read, and
    /// the streams that were found to be nobody's: a binding is a stream's
    /// first record, so one that has records and no binding that reads has
    /// none for good.
    streams: BTreeMap<[u8; NAME_LEN], usize>,
    nobodys: BTreeSet<[u8; NAME_LEN]>,
    /// The ledgers that were fetched from a holder, as the database's own
    /// list names them ([`FETCHED`]), once it was read; and those of them
    /// that are sealed here as the holder sealed them.
    fetched: Option<Vec<String>>,
    fetched_sealed: Vec<String>,
    /// What the loop was last told this machine holds of the epoch's
    /// ledger.
    counted: Option<Counts>,
}

impl<D: Db> Worker<D> {
    pub fn new(db: D, port: u16, out: mpsc::Sender<Said>) -> Self {
        Self {
            db,
            port,
            out,
            epoch: None,
            make: None,
            bound: Vec::new(),
            binding: None,
            mirror: VecDeque::new(),
            logged: None,
            said_it_waits: false,
            charter_written: false,
            replica: None,
            peers: Vec::new(),
            fault: None,
            streams: BTreeMap::new(),
            nobodys: BTreeSet::new(),
            fetched: None,
            fetched_sealed: Vec::new(),
            counted: None,
        }
    }

    /// Runs until the service's loop is gone.
    pub async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
        let mut look = tokio::time::interval(LOOK_EVERY);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(cmd) => self.take(cmd).await,
                    None => return,
                },
                _ = look.tick() => self.look().await,
            }
        }
    }

    async fn take(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Epoch(epoch) => {
                let another = self.epoch.as_ref().map(|held| &held.id) != epoch.as_ref().map(|next| &next.id);
                if another {
                    self.make = None;
                    self.bound.clear();
                    self.binding = None;
                    // What was handed over of this epoch before it was named
                    // waits; what is another one's goes with it.
                    self.mirror.retain(|(of, _)| epoch.as_ref().is_some_and(|next| next.id == *of));
                    self.logged = None;
                    self.said_it_waits = false;
                    self.charter_written = false;
                    self.replica = None;
                    self.streams.clear();
                    self.nobodys.clear();
                    self.counted = None;
                }
                self.epoch = epoch;
            }
            Cmd::Make(stand) => {
                self.make = Some(stand);
                self.look().await;
            }
            Cmd::Bound(binding) => {
                // Written at once: no record is written before it.
                self.binding = Some(binding);
                self.look().await;
            }
            Cmd::Mirror { epoch, entries } => self.mirror.extend(entries.into_iter().map(|entry| (epoch.clone(), entry))),
            Cmd::Ask(Ask::Append { record, reply }) => {
                let _ = reply.send(self.append(record).await);
            }
            Cmd::Ask(Ask::Query { query, reply }) => {
                let _ = reply.send(self.query(query).await);
            }
            Cmd::Ask(Ask::Status { reply }) => {
                let _ = reply.send(self.status().await);
            }
            Cmd::Ask(Ask::Grant { epoch, machine, reply }) => {
                let _ = reply.send(self.grant(&epoch, &machine).await);
            }
            Cmd::Ask(Ask::Fetch { epoch, machine, reply }) => {
                let _ = reply.send(self.fetch(&epoch, &machine).await);
            }
        }
    }

    /// A machine this one was paired with may read a sealed ledger this
    /// one holds: it becomes a peer of the database that is served that
    /// collection, and is read for nothing. An epoch that is not over has
    /// no ledger to grant: its members read it, and nobody else.
    async fn grant(&mut self, epoch: &[u8], machine: &Machine) -> Result<String, String> {
        let collection = collection_of(epoch);
        if !self.is_there(&collection).await? {
            return Err("this machine holds no ledger of that epoch".to_string());
        }
        let replica = self.db.replica(&collection).await.map_err(|fault| fault.to_string())?;
        if replica.sealed.is_none() {
            return Err("that epoch's ledger is not sealed here: a ledger is granted once it is".to_string());
        }
        self.share(&collection, machine, true, false).await?;
        Ok(format!("{} may read that epoch's ledger from this machine.", machine.name))
    }

    /// A sealed ledger another machine holds and granted is read from it:
    /// the collection is made here, and the holder becomes a peer that is
    /// read for it and served nothing. The seal comes with the records
    /// ([`Self::seal_what_was_fetched`]).
    async fn fetch(&mut self, epoch: &[u8], machine: &Machine) -> Result<String, String> {
        let collection = collection_of(epoch);
        // A ledger this machine keeps as a member of its epoch is read
        // from the members, and sealed by the epoch's own end: it is never
        // taken for one that was fetched. The database says which it is:
        // a collection that is there and is not in the list of the
        // fetched ones is an epoch's of this machine.
        let fetched = self.fetched().await.map_err(|fault| fault.to_string())?;
        let is_there = self.is_there(&collection).await?;
        if !fetched.contains(&collection) {
            if is_there {
                return Err("this machine keeps that epoch's ledger as a member of it: it is read from the members".to_string());
            }
            if !self.is_there(FETCHED).await? {
                self.db.make(FETCHED).await.map_err(|fault| fault.to_string())?;
            }
            self.db.insert(FETCHED, json!({"collection": collection})).await.map_err(|fault| fault.to_string())?;
            if let Some(listed) = &mut self.fetched {
                listed.push(collection.clone());
            }
        }
        // One that is there and not replicated is what a fetch left that was
        // cut between the two: it is made to its end.
        if !is_there || matches!(self.db.replica(&collection).await, Err(fault) if fault.is("NOT_REPLICATED")) {
            self.db.make(&collection).await.map_err(|fault| fault.to_string())?;
        }
        self.share(&collection, machine, false, true).await?;
        Ok(format!("That epoch's ledger is read from {}: it is here once that machine serves it.", machine.name))
    }

    /// Whether the database has the collection, by its own list: what is not
    /// there is not read, and what is there is not made, since it refuses
    /// both and counts a refusal among its clients' errors.
    async fn is_there(&self, collection: &str) -> Result<bool, String> {
        Ok(self.db.collections().await.map_err(|fault| fault.to_string())?.iter().any(|held| held == collection))
    }

    /// Puts `machine` as a peer for one collection, beside what it shares
    /// with this machine already.
    async fn share(&mut self, collection: &str, machine: &Machine, serve: bool, pull: bool) -> Result<(), String> {
        let name = peer_name(&machine.ca_certificate);
        let peers = self.db.peers().await.map_err(|fault| fault.to_string())?;
        let held = peers.iter().find(|peer| peer.name == name);
        let mut wanted = peer_wanted(machine, false, collection, self.port, held);
        let before = held.and_then(|peer| peer.shares.get(collection)).map_or((false, false), |(serve, pull, _)| (*serve, *pull));
        wanted.shares.insert(collection.to_string(), (serve || before.0, pull || before.1));
        self.db.put_peer(&name, &wanted).await.map_err(|fault| fault.to_string())
    }

    /// The ledgers this machine fetched from a holder, as the database's
    /// own list names them: read once, and kept beside it from then on.
    async fn fetched(&mut self) -> Result<Vec<String>, Fault> {
        if let Some(listed) = &self.fetched {
            return Ok(listed.clone());
        }
        // A machine that fetched none has no such list, and is not asked for
        // one: a read of a collection that is not there is answered 404,
        // which the database counts among its clients' errors.
        let found = if self.db.collections().await?.iter().any(|held| held == FETCHED) {
            match self.db.query(FETCHED, json!({"filter": {}, "limit": 1000})).await {
                Ok((found, _)) => found,
                Err(fault) if fault.is("COLLECTION_NOT_FOUND") => Vec::new(),
                Err(fault) => return Err(fault),
            }
        } else {
            Vec::new()
        };
        let listed: Vec<String> = found.iter().filter_map(|document| document.get("collection").and_then(Value::as_str).map(str::to_string)).collect();
        self.fetched = Some(listed.clone());
        Ok(listed)
    }

    /// A ledger that was fetched from a holder is sealed here as the
    /// holder sealed it, once the holder's seal is read. The database
    /// then takes the changes the seal names and no other, and shows the
    /// holder's digest when it has them all. Only a ledger the database's
    /// list names as fetched is sealed so: an epoch's own is sealed by the
    /// epoch's end, which is the protocol's to take. That one stays out
    /// though the list names it: an epoch's id is its former's to choose, and
    /// it can be the id of one whose ledger was fetched here before.
    async fn seal_what_was_fetched(&mut self, peers: &[Peer]) {
        let seals: Vec<(&String, &Seal)> = peers.iter().flat_map(|peer| peer.shares.iter()).filter_map(|(collection, (_, _, link))| Some((collection, link.as_ref()?.sealed.as_ref()?))).collect();
        if seals.iter().all(|(collection, _)| self.fetched_sealed.contains(collection)) {
            return;
        }
        let Ok(fetched) = self.fetched().await else { return };
        let epochs_own = self.epoch.as_ref().map(|epoch| collection_of(&epoch.id));
        for (collection, seal) in seals {
            if !fetched.contains(collection) || self.fetched_sealed.contains(collection) || epochs_own.as_ref() == Some(collection) {
                continue;
            }
            match self.db.replica(collection).await {
                Ok(replica) if replica.sealed.is_some() || replica.sealing.as_ref().is_some_and(|waits| waits.digest == seal.digest) => {
                    self.fetched_sealed.push(collection.clone());
                }
                Ok(_) => match self.db.seal(collection, &seal.heads, &seal.statement).await {
                    Ok(()) => self.fetched_sealed.push(collection.clone()),
                    Err(fault) => tracing::warn!(%fault, %collection, "a ledger that was fetched is not sealed as its holder sealed it"),
                },
                Err(_) => {}
            }
        }
    }

    /// One look: the database is made what it is to be, and the protocol
    /// is told what the databases say.
    async fn look(&mut self) {
        let Some(epoch) = self.epoch.clone() else {
            // In no epoch: a ledger that is fetched from a holder is still
            // sealed as the holder sealed it.
            if let Ok(peers) = self.db.peers().await {
                self.seal_what_was_fetched(&peers).await;
            }
            return;
        };
        let collection = collection_of(&epoch.id);
        let looked = self.reconcile(&epoch, &collection).await;
        let fault = looked.err();
        match (&self.fault, &fault) {
            (was, Some(fault)) if was.as_ref() != Some(fault) => tracing::warn!("the epoch's ledger: {fault}"),
            (Some(_), None) => tracing::info!("the epoch's ledger: its database answers again"),
            _ => {}
        }
        self.fault = fault;
        if self.fault.is_some() {
            self.replica = None;
        } else {
            let peers = self.peers.clone();
            self.seal_what_was_fetched(&peers).await;
        }
        let told: BTreeSet<[u8; NAME_LEN]> = self.replica.iter().flat_map(|replica| replica.streams.iter().map(|head| head.origin)).collect();
        let unread = self.bind_streams(&epoch, &collection, told.into_iter()).await;
        let mut seen = seen_of(epoch.me, &epoch.machines, &collection, self.replica.as_ref(), &self.peers, &self.left_out());
        if let Some(own) = &mut seen.own {
            own.unsure = !matches!(&unread, Ok(unread) if unread.is_empty());
        }
        let _ = self.out.send(Said::Seen(seen)).await;
        // How much is held and settled, for the epoch's line: said when it moved.
        if let Some(replica) = &self.replica {
            let counts = counted(replica, &self.told(&epoch, &collection), majority(&epoch));
            if self.counted.as_ref() != Some(&counts) {
                self.counted = Some(counts.clone());
                let _ = self.out.send(Said::Counted(counts)).await;
            }
        }
    }

    async fn reconcile(&mut self, epoch: &Epoch, collection: &str) -> Result<(), Fault> {
        // An epoch's collection is made before it is first read: a read of
        // one that is not there is answered 404, and the database counts it
        // among its clients' errors.
        if self.replica.is_none() && !self.db.collections().await?.iter().any(|held| held == collection) {
            self.db.make(collection).await?;
        }
        let mut replica = match self.db.replica(collection).await {
            Ok(replica) => replica,
            Err(fault) if fault.is("COLLECTION_NOT_FOUND") || fault.is("NOT_REPLICATED") => {
                self.db.make(collection).await?;
                self.db.replica(collection).await?
            }
            Err(fault) => return Err(fault),
        };
        // The members' databases, as peers.
        let mut peers = self.db.peers().await?;
        let wanted = peers_wanted(epoch.me, epoch.members, &epoch.machines, collection, self.port, &peers);
        for (name, peer) in &wanted {
            self.db.put_peer(name, peer).await?;
        }
        if !wanted.is_empty() {
            peers = self.db.peers().await?;
        }
        // What took effect before a freeze is a record of the ledger, and a
        // frozen one takes none: these go first. One that is refused keeps
        // no ledger from its freeze. An end begins with a pause like any
        // other, so this freeze can be the last: what waits is written now,
        // a record twice rather than none.
        if matches!(self.make, Some(Stand::Frozen(_)))
            && let Err(fault) = self.write_own(epoch, collection, &replica, &peers, true).await
        {
            if matches!(fault, Fault::Unreached(_)) {
                return Err(fault);
            }
            tracing::warn!(%fault, "a record of this machine's own could not be written before the ledger is frozen");
        }
        // What the protocol says the database is to be.
        if let Some(stand) = self.make.take() {
            let made = match &stand {
                Stand::Open => self.db.thaw(collection).await,
                Stand::Frozen(label) => self.db.freeze(collection, label).await,
                Stand::Sealed { heads, statement } => self.db.seal(collection, heads, &statement_json(statement)).await,
            };
            match made {
                Ok(()) => replica = self.db.replica(collection).await?,
                Err(fault) => {
                    // The protocol says it again while the database is
                    // otherwise; a refusal is said once.
                    tracing::warn!(%fault, ?stand, "the ledger's database was not made what the epoch says");
                    if matches!(fault, Fault::Unreached(_)) {
                        self.make = Some(stand);
                    }
                    return Err(fault);
                }
            }
        }
        self.write_own(epoch, collection, &replica, &peers, false).await?;
        // The epoch's seal, in this machine's own database and in each
        // member's: the protocol is shown what they say of the end, each
        // statement once, so that one it refuses hides no other. A machine
        // whose logs say the end needs no such word; one that was away
        // while the epoch ended and was put away has no other.
        let own = replica.sealed.as_ref().or(replica.sealing.as_ref());
        let members = epoch.machines.iter().enumerate().filter(|(machine, _)| *machine != epoch.me && is_member(epoch, *machine));
        let theirs = members.filter_map(|(_, machine)| link_of(machine, collection, &peers)?.sealed.as_ref());
        let mut shown: Vec<LedgerStatement> = Vec::new();
        for statement in own.into_iter().chain(theirs).filter_map(|seal| statement_of(&seal.statement)) {
            if !shown.contains(&statement) {
                shown.push(statement);
            }
        }
        for statement in shown {
            let _ = self.out.send(Said::Sealed(statement)).await;
        }
        self.replica = Some(replica);
        self.peers = peers;
        Ok(())
    }

    /// Writes what is this machine's own to write into an open ledger: whose
    /// its stream is, the charter by the machine that formed the epoch, and
    /// the entries of its own log that are settled. `last`: the ledger may
    /// take nothing after this.
    async fn write_own(&mut self, epoch: &Epoch, collection: &str, replica: &Replica, peers: &[Peer], last: bool) -> Result<(), Fault> {
        let open = replica.frozen.is_none() && replica.sealing.is_none() && replica.sealed.is_none();
        // How much of this machine's stream there was before this look: a
        // stream that holds records was written by this service's life
        // before (a start again in an open epoch), and the binding and the
        // charter's record it holds are not written twice, and neither are
        // the records of its log's entries, which a node that starts again
        // hands over again (`logged`). A second write is refused, and the
        // database counts the refusal among its clients' errors.
        let held_before = replica.streams.iter().find(|head| head.origin == replica.origin).map_or(0, |head| head.oseq);
        // This machine's stream is said to be its member's.
        if open && !self.bound.contains(&replica.origin) {
            // The binding is its stream's first record (below): a stream
            // that holds a record holds it, and it is not written again.
            if held_before > 0 {
                self.bound.push(replica.origin);
            } else {
                match self.binding.take().and_then(|binding| binding_document(&replica.origin, &binding, wall_ms())) {
                    Some(document) => match self.db.insert(collection, document).await {
                        Ok(_) => self.bound.push(replica.origin),
                        Err(fault) if fault.is("DOCUMENT_CONFLICT") => self.bound.push(replica.origin),
                        Err(fault) => return Err(fault),
                    },
                    None => {
                        let _ = self.out.send(Said::Unbound(replica.origin)).await;
                    }
                }
            }
        }
        // The binding is its stream's first record: whatever of the stream
        // a seal keeps, it keeps the word of whose it is. So nothing else
        // is written into a stream before it.
        let open = open && self.bound.contains(&replica.origin);
        // The charter's record, by the machine that formed the epoch, and
        // this machine's own entries that took effect.
        if open && epoch.formed_here && !self.charter_written && held_before > 0 {
            let id = format!("{}.charter", hex(&replica.origin));
            self.charter_written = self.db.document(collection, &id).await?.is_some();
        }
        if open && epoch.formed_here && !self.charter_written {
            let charter = &epoch.sealed.view.charter;
            let document = json!({
                "_id": format!("{}.charter", hex(&replica.origin)),
                "kind": KIND_CHARTER,
                "title": charter.name,
                "body": charter.goal,
                "charter_sha256": hex(&epoch.sealed.view.sha256),
                "members": epoch.machines.iter().map(|machine| machine.name.clone()).collect::<Vec<_>>(),
                "at_ms": charter.formed_wall_ms,
            });
            match self.db.insert(collection, document).await {
                Ok(_) => self.charter_written = true,
                Err(fault) if fault.is("DOCUMENT_CONFLICT") => self.charter_written = true,
                Err(fault) => return Err(fault),
            }
        }
        while open && let Some((of, entry)) = self.mirror.front().cloned() {
            // Handed over ahead of its epoch's name, which comes.
            if of != epoch.id {
                break;
            }
            if self.logged.as_ref().is_none_or(|(_, whole)| !whole) {
                // Whose a stream is is asked first. One whose word this
                // database refuses can be this machine's: its records say
                // whose they are.
                let unread = self.bind_streams(epoch, collection, replica.streams.iter().map(|head| head.origin)).await?;
                let others: Vec<&Machine> = epoch.machines.iter().enumerate().filter(|(machine, _)| *machine != epoch.me && is_member(epoch, *machine)).map(|(_, machine)| machine).collect();
                let whole = last || holds_its_own_streams(&others, collection, replica, peers, |origin| self.owner_of(epoch, origin));
                if whole || self.logged.is_none() {
                    self.logged = Some((self.entries_on_record(epoch, collection, &replica.origin, &unread).await?, whole));
                }
            }
            let (is_a_record, whole) = self.logged.as_ref().map_or((false, true), |(logged, whole)| (logged.contains(&entry.seq), *whole));
            if is_a_record {
                self.mirror.pop_front();
                continue;
            }
            // An entry that was read back from the log and is no record here
            // can be one all the same: the ledger's directory can have been
            // lost, and the stream that had it comes back from the members. It
            // was written a second time into the new one.
            if entry.read_back && !whole {
                if !self.said_it_waits {
                    self.said_it_waits = true;
                    tracing::info!(seq = entry.seq, "an entry of this machine's own log is no record of the ledger here: it waits until a member's database has told what it holds of this machine");
                }
                break;
            }
            let document = json!({
                "_id": format!("{}.log-{}-{}", hex(&replica.origin), epoch.me, entry.seq),
                "kind": KIND_LOG,
                "title": entry.kind,
                "body": entry.said,
                "member": epoch.me,
                "seq": entry.seq,
                "term": entry.term,
                "at_ms": entry.at_ms,
            });
            match self.db.insert(collection, document).await {
                Ok(_) => {}
                Err(fault) if fault.is("DOCUMENT_CONFLICT") => {}
                Err(fault) => return Err(fault),
            }
            self.mirror.pop_front();
        }
        Ok(())
    }

    /// Whose a stream is, as far as this machine read its binding.
    fn owner_of(&self, epoch: &Epoch, origin: &[u8; NAME_LEN]) -> Owner {
        match self.streams.get(origin) {
            Some(member) if *member == epoch.me => Owner::This,
            Some(_) => Owner::Another,
            None if self.nobodys.contains(origin) => Owner::Nobody,
            None => Owner::Unknown,
        }
    }

    /// The entries of this machine's own log that a stream of its own holds
    /// the record of, by their place in the log: `origin`, every other one
    /// that is bound to it, and of those in `unread`, whose binding the
    /// database refuses, the records that name this machine. The ledger was
    /// frozen where an entry settled in a pause, and a service that ended then
    /// wrote it nowhere.
    ///
    /// The collection is read for it. Where one of its documents does not
    /// read, that is refused, and each entry that waits is asked for by its id.
    async fn entries_on_record(&self, epoch: &Epoch, collection: &str, origin: &[u8; NAME_LEN], unread: &BTreeSet<[u8; NAME_LEN]>) -> Result<BTreeSet<u64>, Fault> {
        let bound = self.streams.iter().filter(|(_, member)| **member == epoch.me).map(|(origin, _)| origin);
        let own: BTreeSet<String> = bound.chain([origin]).chain(unread).map(|origin| format!("{}.log-{}-", hex(origin), epoch.me)).collect();
        match self.entries_by_a_read(collection, &own).await {
            Err(Fault::Unreached(why)) => Err(Fault::Unreached(why)),
            Ok(found) => Ok(found),
            Err(fault) => {
                tracing::warn!(%fault, "the epoch's ledger does not read as a whole: this machine's entries are asked for one by one");
                let mut found = BTreeSet::new();
                for seq in self.mirror.iter().filter(|(of, entry)| *of == epoch.id && entry.read_back).map(|(_, entry)| entry.seq) {
                    for stream in &own {
                        match self.db.document(collection, &format!("{stream}{seq}")).await {
                            Ok(None) => {}
                            Err(Fault::Unreached(why)) => return Err(Fault::Unreached(why)),
                            // There, or there and damaged: a record either way.
                            Ok(Some(_)) | Err(_) => drop(found.insert(seq)),
                        }
                    }
                }
                Ok(found)
            }
        }
    }

    /// The places in the log that the records have whose ids begin as `own`
    /// says.
    async fn entries_by_a_read(&self, collection: &str, own: &BTreeSet<String>) -> Result<BTreeSet<u64>, Fault> {
        let mut found = BTreeSet::new();
        let mut query = json!({"filter": {"kind": KIND_LOG}, "limit": 1000});
        loop {
            let (page, meta) = self.db.query(collection, query.clone()).await?;
            let of_this_log = page.iter().filter(|document| document["_id"].as_str().is_some_and(|id| own.iter().any(|own| id.starts_with(own))));
            found.extend(of_this_log.filter_map(|document| document["seq"].as_u64()));
            match meta.get("next_cursor").and_then(Value::as_str) {
                Some(next) => query["cursor"] = json!(next),
                None => return Ok(found),
            }
        }
    }

    /// What each member in effect tells of the epoch's ledger, this
    /// machine's own database among them.
    fn told(&self, epoch: &Epoch, collection: &str) -> Vec<Vec<Head>> {
        told_by(epoch.me, epoch.members, &epoch.machines, collection, self.replica.as_ref(), &self.peers)
    }

    /// The member each of these streams is of, as the stream's own binding
    /// says it: its record of that id, which nobody else can write. What a
    /// stream was once found to be it stays. A database holds so many streams
    /// and no more, and all of them are looked up in one look. Given back are
    /// those whose binding the database refuses; it is an error where the
    /// database does not answer.
    async fn bind_streams(&mut self, epoch: &Epoch, collection: &str, origins: impl Iterator<Item = [u8; NAME_LEN]>) -> Result<BTreeSet<[u8; NAME_LEN]>, Fault> {
        let unknown: BTreeSet<[u8; NAME_LEN]> = origins.filter(|origin| !self.streams.contains_key(origin) && !self.nobodys.contains(origin)).collect();
        let mut unread = BTreeSet::new();
        for origin in unknown {
            // A database that does not answer says nothing of the stream,
            // and is asked about no further one in this look.
            let found = match self.db.document(collection, &format!("{}.binding", hex(&origin))).await {
                Ok(found) => found,
                Err(Fault::Unreached(why)) => return Err(Fault::Unreached(why)),
                Err(_) => {
                    unread.insert(origin);
                    continue;
                }
            };
            let member = found.and_then(|document| {
                let within = document.get("_origin").and_then(Value::as_str).and_then(unhex).filter(|within| *within == origin)?;
                let binding = document.get("binding").and_then(Value::as_str).and_then(bytes_of).and_then(|bytes| LedgerBinding::decode(bytes.as_slice()).ok())?;
                rules::read_binding(&epoch.sealed, &X509, &binding, &within).ok()
            });
            match member {
                Some(member) => drop(self.streams.insert(origin, member)),
                None => drop(self.nobodys.insert(origin)),
            }
        }
        Ok(unread)
    }

    /// The streams a close leaves out ([`left_out_of`]).
    fn left_out(&self) -> BTreeSet<[u8; NAME_LEN]> {
        left_out_of(&self.streams, &self.nobodys)
    }

    /// One page of a ledger's records and the answer's `meta`: as many as
    /// were asked for, and fewer where they come to more than [`PAGE_BYTES`].
    async fn page(&self, collection: &str, query: &Query, limit: u64) -> Result<(Vec<Value>, Value), Fault> {
        let (found, meta) = self.db.query(collection, asked_of(query, limit)).await?;
        let fit = fitting(&found);
        if fit == found.len() {
            return Ok((found, meta));
        }
        // Asked for anew: where the next page begins is the database's to say.
        self.db.query(collection, asked_of(query, fit as u64)).await
    }

    fn found(&self, epoch: &Epoch, told: &[Vec<Head>], document: &Value) -> Option<Found> {
        let text = |name: &str| document.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
        let origin: [u8; NAME_LEN] = unhex(document.get("_origin")?.as_str()?)?;
        let oseq = document.get("_oseq")?.as_u64()?;
        let held_by = held_by(told, &origin, oseq);
        Some(Found {
            id: text("_id"),
            kind: text("kind"),
            title: text("title"),
            body: text("body"),
            refs: document.get("refs").and_then(Value::as_array).map(|refs| refs.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
            member: self.streams.get(&origin).copied(),
            said_member: document.get("member").and_then(Value::as_u64).map(|member| member as usize),
            at_ms: document.get("at_ms").and_then(Value::as_u64).unwrap_or_default(),
            origin,
            oseq,
            held_by,
            settled: held_by >= majority(epoch),
        })
    }

    async fn append(&mut self, record: Record) -> Result<Found, String> {
        let Some(epoch) = self.epoch.clone() else { return Err("this instance is in no epoch".to_string()) };
        if !is_member(&epoch, epoch.me) {
            return Err("this instance is no member of the epoch any more".to_string());
        }
        if let Some(why) = record_fault(&record) {
            return Err(why);
        }
        let collection = collection_of(&epoch.id);
        // A record follows its stream's binding, which is written within a
        // moment of the epoch's start, once this start's key is written.
        if let Some(fault) = &self.fault {
            return Err(fault.to_string());
        }
        if !self.replica.as_ref().is_some_and(|replica| self.bound.contains(&replica.origin)) {
            return Err(NOT_BOUND.to_string());
        }
        let document = json!({"kind": record.kind, "title": record.title, "body": record.body, "refs": record.refs, "member": epoch.me, "at_ms": wall_ms()});
        let stored = self.db.insert(&collection, document).await.map_err(|fault| match &fault {
            Fault::Refused { code, .. } if code == "COLLECTION_FROZEN" => "the epoch is paused: its ledger takes no record until it is resumed".to_string(),
            Fault::Refused { code, .. } if code == "COLLECTION_SEALED" => "the epoch's ledger is sealed: it takes no record".to_string(),
            _ => fault.to_string(),
        })?;
        self.streams.entry(self.replica.as_ref().map(|replica| replica.origin).unwrap_or_default()).or_insert(epoch.me);
        // This machine holds the record from now on: its database is read
        // again, so that the answer counts it (the last look did not have it).
        if let Ok(replica) = self.db.replica(&collection).await {
            self.replica = Some(replica);
        }
        let told = self.told(&epoch, &collection);
        self.found(&epoch, &told, &stored).ok_or_else(|| "the ledger's database stored the record and its answer does not read".to_string())
    }

    async fn query(&mut self, query: Query) -> Result<Page, String> {
        let limit = query.limit.clamp(1, PAGE_MAX);
        let Some(epoch) = self.epoch.clone().filter(|epoch| query.epoch.is_empty() || query.epoch == epoch.id) else {
            if query.epoch.is_empty() {
                return Err("this instance is in no epoch: name the epoch whose ledger is asked".to_string());
            }
            return self.query_held(&query, limit).await;
        };
        let collection = collection_of(&epoch.id);
        let (found, meta) = self.page(&collection, &query, limit).await.map_err(|fault| fault.to_string())?;
        let origins: Vec<[u8; NAME_LEN]> = found.iter().filter_map(|document| unhex(document.get("_origin")?.as_str()?)).collect();
        let _ = self.bind_streams(&epoch, &collection, origins.into_iter()).await;
        let told = self.told(&epoch, &collection);
        Ok(Page {
            records: found.iter().filter_map(|document| self.found(&epoch, &told, document)).collect(),
            next: meta.get("next_cursor").and_then(Value::as_str).unwrap_or_default().to_string(),
            held: None,
        })
    }

    /// The ledger of an epoch this machine is not in, as its database
    /// holds it: an epoch it put away, or one it fetched. A record says
    /// the member it says it is of, and is bound to none here: the charter
    /// its stream's binding is read by is not this service's to hold. A
    /// sealed ledger's records are every member's.
    async fn query_held(&mut self, query: &Query, limit: u64) -> Result<Page, String> {
        let collection = collection_of(&query.epoch);
        let replica = self.db.replica(&collection).await.map_err(|fault| if fault.is("COLLECTION_NOT_FOUND") { "this machine holds no ledger of that epoch".to_string() } else { fault.to_string() })?;
        let (found, meta) = self.page(&collection, query, limit).await.map_err(|fault| fault.to_string())?;
        let sealed = replica.sealed.is_some();
        let records = found
            .iter()
            .filter_map(|document| {
                let text = |name: &str| document.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
                Some(Found {
                    id: text("_id"),
                    kind: text("kind"),
                    title: text("title"),
                    body: text("body"),
                    refs: document.get("refs").and_then(Value::as_array).map(|refs| refs.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
                    member: None,
                    said_member: document.get("member").and_then(Value::as_u64).map(|member| member as usize),
                    at_ms: document.get("at_ms").and_then(Value::as_u64).unwrap_or_default(),
                    origin: unhex(document.get("_origin")?.as_str()?)?,
                    oseq: document.get("_oseq")?.as_u64()?,
                    held_by: 0,
                    settled: sealed,
                })
            })
            .collect();
        // Where it stands goes with its records: sealed, frozen, or neither
        // (the swarm tracker's #64: the seal was read here and said nowhere).
        let held = Status { epoch: query.epoch.clone(), collection, frozen: frozen_said(&replica), seal: seal_said(&replica), ..Status::default() };
        Ok(Page { records, next: meta.get("next_cursor").and_then(Value::as_str).unwrap_or_default().to_string(), held: Some(held) })
    }

    /// Where each ledger this machine holds of an epoch other than
    /// `current` stands, as its database says it now.
    async fn held_stands(&self, held: &[Vec<u8>], current: Option<&[u8]>) -> Vec<HeldSaid> {
        let mut stands = Vec::new();
        for epoch in held.iter().filter(|epoch| Some(epoch.as_slice()) != current) {
            stands.push(match self.db.replica(&collection_of(epoch)).await {
                Ok(replica) => HeldSaid { epoch: epoch.clone(), database: String::new(), frozen: frozen_said(&replica), seal: seal_said(&replica) },
                Err(fault) => HeldSaid { epoch: epoch.clone(), database: fault.to_string(), ..HeldSaid::default() },
            });
        }
        stands
    }

    async fn status(&mut self) -> Status {
        let held: Vec<Vec<u8>> = match self.db.collections().await {
            Ok(collections) => collections.iter().filter_map(|collection| epoch_of(collection)).map(|epoch| epoch.to_vec()).collect(),
            Err(fault) => return Status { database: fault.to_string(), epoch: self.epoch.as_ref().map(|epoch| epoch.id.clone()).unwrap_or_default(), ..Status::default() },
        };
        let held_stands = self.held_stands(&held, self.epoch.as_ref().map(|epoch| epoch.id.as_slice())).await;
        let Some(epoch) = self.epoch.clone() else { return Status { held, held_stands, ..Status::default() } };
        let collection = collection_of(&epoch.id);
        // As the database is now, not as the last look found it.
        let replica = match self.db.replica(&collection).await {
            Ok(replica) => replica,
            Err(fault) => return Status { database: fault.to_string(), epoch: epoch.id.clone(), collection, held, held_stands, ..Status::default() },
        };
        let _ = self.bind_streams(&epoch, &collection, replica.streams.iter().map(|head| head.origin)).await;
        let told = told_by(epoch.me, epoch.members, &epoch.machines, &collection, Some(&replica), &self.peers);
        let streams = replica
            .streams
            .iter()
            .map(|head| StreamSaid {
                origin: head.origin,
                member: self.streams.get(&head.origin).copied(),
                held: head.oseq,
                settled: settled_upto(&told, &head.origin, majority(&epoch)).min(head.oseq),
            })
            .collect();
        let no_room = epoch.machines.iter().any(|of| link_of(of, &collection, &self.peers).is_some_and(|link| link.no_room_here));
        let peers = epoch
            .machines
            .iter()
            .enumerate()
            .filter(|(machine, _)| *machine != epoch.me && is_member(&epoch, *machine))
            .map(|(machine, of)| {
                let link = link_of(of, &collection, &self.peers).cloned().unwrap_or_default();
                let behind = replica.streams.iter().map(|head| head.oseq.saturating_sub(link.streams.iter().find(|other| other.origin == head.origin).map_or(0, |other| other.oseq))).sum();
                PeerSaid { member: machine, answers: link.answers, error: link.error.unwrap_or_default(), frozen: link.frozen, behind }
            })
            .collect();
        Status {
            database: String::new(),
            no_room: if no_room { nearly_full() } else { String::new() },
            epoch: epoch.id.clone(),
            collection,
            frozen: frozen_said(&replica),
            seal: seal_said(&replica),
            set_aside: replica.discarded,
            streams,
            peers,
            held,
            held_stands,
        }
    }
}

/// Starts the ledger's keeper over `db`: what the service's loop tells it
/// goes into the sender, and what it says of the databases comes back to
/// the loop as `said` makes it.
pub fn spawn<D: Db, I: Send + 'static>(db: D, port: u16, inputs: mpsc::Sender<I>, said: impl Fn(Said) -> I + Send + 'static) -> mpsc::UnboundedSender<Cmd> {
    let (cmds, taking) = mpsc::unbounded_channel();
    let (out, mut saying) = mpsc::channel(64);
    tokio::spawn(Worker::new(db, port, out).run(taking));
    tokio::spawn(async move {
        while let Some(word) = saying.recv().await {
            if inputs.send(said(word)).await.is_err() {
                return;
            }
        }
    });
    cmds
}

/// The streams a close leaves out: the ones that are nobody's, and the ones
/// of a member past [`STREAMS_OF_A_MEMBER`].
fn left_out_of(streams: &BTreeMap<[u8; NAME_LEN], usize>, nobodys: &BTreeSet<[u8; NAME_LEN]>) -> BTreeSet<[u8; NAME_LEN]> {
    let mut of: BTreeMap<usize, usize> = BTreeMap::new();
    let past = streams.iter().filter(|(_, member)| {
        let count = of.entry(**member).or_default();
        *count += 1;
        *count > STREAMS_OF_A_MEMBER
    });
    past.map(|(origin, _)| *origin).chain(nobodys.iter().copied()).collect()
}

/// How many of `found`, from the first, come to no more than [`PAGE_BYTES`]:
/// one at the least.
fn fitting(found: &[Value]) -> usize {
    let mut bytes = 0;
    let fit = found.iter().take_while(|document| {
        bytes += document.to_string().len();
        bytes <= PAGE_BYTES
    });
    fit.count().max(1).min(found.len())
}

/// What the database is asked for a page of records: one record by its id,
/// the records of one kind, or the intelligence's own (and the service's
/// with them when asked so), oldest first, from where the page before
/// ended.
pub fn asked_of(query: &Query, limit: u64) -> Value {
    let mut filter = serde_json::Map::new();
    if !query.id.is_empty() {
        filter.insert("_id".to_string(), json!(query.id));
    } else if !query.kind.is_empty() {
        filter.insert("kind".to_string(), json!(query.kind));
    } else if !query.with_the_services_own {
        filter.insert("kind".to_string(), json!({"$nin": [KIND_BINDING, KIND_CHARTER, KIND_LOG]}));
    }
    let mut asked = json!({"filter": Value::Object(filter), "sort": [{"at_ms": "asc"}, {"_id": "asc"}], "limit": limit});
    if !query.after.is_empty() {
        asked["cursor"] = json!(query.after);
    }
    asked
}

fn bytes_of(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len() / 2).map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()).collect()
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

/// The ledger databases of a test's machines: each a database of its own,
/// which the others read as their peers say. It does what the vendored
/// database's replication does as far as this service asks it
/// (`crates/wardsondb/src/replication`): an append-only collection, a
/// stream a database, a frozen collection that tells what it froze with, a
/// seal that waits for its changes and sets aside what lies past them.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};

    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject as _;

    use super::*;

    fn sha256(parts: &[&[u8]]) -> [u8; 32] {
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        for part in parts {
            hash.update(part);
        }
        hash.finish().as_ref().try_into().unwrap()
    }

    fn refused(status: u16, code: &str, message: &str) -> Fault {
        Fault::Refused { status, code: code.to_string(), message: message.to_string() }
    }

    #[derive(Clone, Default)]
    pub(crate) struct Collection {
        pub(crate) origin: [u8; NAME_LEN],
        /// Each stream's documents here, in their order: a document's
        /// place is its number.
        pub(crate) streams: BTreeMap<[u8; NAME_LEN], Vec<Value>>,
        pub(crate) frozen: Option<(String, Vec<Head>)>,
        pub(crate) sealing: Option<Seal>,
        pub(crate) sealed: Option<Seal>,
        pub(crate) discarded: Vec<Value>,
    }

    impl Collection {
        fn head(origin: &[u8; NAME_LEN], documents: &[Value]) -> Option<Head> {
            let last = documents.last()?;
            Some(Head { origin: *origin, oseq: documents.len() as u64, hash: sha256(&[origin, &(documents.len() as u64).to_be_bytes(), last.to_string().as_bytes()]) })
        }

        fn heads(&self) -> Vec<Head> {
            self.streams.iter().filter_map(|(origin, documents)| Self::head(origin, documents)).collect()
        }

        fn tells(&self) -> Vec<Head> {
            match (&self.sealed, &self.frozen) {
                (Some(seal), _) => seal.heads.clone(),
                (None, Some((_, heads))) => heads.clone(),
                (None, None) => self.heads(),
            }
        }

        pub(crate) fn documents(&self) -> Vec<Value> {
            let mut all: Vec<Value> = self.streams.values().flatten().cloned().collect();
            all.sort_by_key(|document| document["_id"].as_str().unwrap_or_default().to_string());
            all
        }

        /// A seal that waits is taken once every change it names is here.
        fn complete(&mut self) {
            let Some(seal) = self.sealing.clone() else { return };
            let named = |origin: &[u8; NAME_LEN]| seal.heads.iter().find(|head| head.origin == *origin).map_or(0, |head| head.oseq as usize);
            if !seal.heads.iter().all(|head| self.streams.get(&head.origin).is_some_and(|documents| documents.len() as u64 >= head.oseq)) {
                return;
            }
            for (origin, documents) in &mut self.streams {
                let past = documents.split_off(named(origin).min(documents.len()));
                self.discarded.extend(past);
            }
            self.streams.retain(|_, documents| !documents.is_empty());
            self.sealing = None;
            self.sealed = Some(seal);
        }
    }

    #[derive(Default)]
    pub(crate) struct State {
        /// Why it does not answer, while it does not.
        pub(crate) down: Option<String>,
        /// It stops answering at its next call of this name, with this for
        /// why: a database that goes away in the middle of what its
        /// service was doing, and not between two of its looks.
        pub(crate) stops_at: Option<(&'static str, String)>,
        pub(crate) collections: BTreeMap<String, Collection>,
        /// Its peers: what each was put as, and the machine its anchor is.
        pub(crate) peers: BTreeMap<String, (PeerWanted, [u8; 32])>,
        links: BTreeMap<(String, String), Link>,
        /// Every thaw, freeze and seal that was asked of it, in order.
        pub(crate) made: Vec<String>,
        /// What was asked of it while it did not answer.
        pub(crate) asked_while_down: Vec<&'static str>,
        /// Every call, by its name.
        pub asked: Vec<&'static str>,
        /// Its disk is nearly full: what its peers send is not taken.
        pub(crate) no_room: bool,
        /// Every call it refused, with the code: the real database counts
        /// each among its clients' errors in its `[stats]` line.
        pub(crate) refused: Vec<(&'static str, String)>,
        /// A document that is asked for by its id does not read.
        pub(crate) keeps_documents_back: bool,
        /// The same for the one with this id.
        pub(crate) keeps_back: Option<String>,
        /// The collections that are there and were not enabled for
        /// replication yet: a making that was cut between the two.
        pub(crate) half_made: BTreeSet<String>,
        /// How often its directory was lost: each collection that is made
        /// after that has a stream of another name.
        lost: u8,
        next_id: u64,
    }

    #[derive(Default)]
    struct Shared {
        dbs: BTreeMap<[u8; 32], State>,
        /// Pairs of machines whose databases do not reach each other.
        cut: Vec<([u8; 32], [u8; 32])>,
    }

    /// The databases of a test's machines.
    #[derive(Clone, Default)]
    pub(crate) struct Net(Arc<Mutex<Shared>>);

    /// One machine's database.
    pub(crate) struct FakeDb {
        net: Net,
        me: [u8; 32],
    }

    impl Net {
        /// The database of the machine whose CA certificate this is.
        pub(crate) fn db(&self, ca_certificate: &[u8]) -> FakeDb {
            let me = sha256(&[ca_certificate]);
            self.0.lock().unwrap().dbs.entry(me).or_default();
            FakeDb { net: self.clone(), me }
        }

        /// Looks at a machine's database.
        pub(crate) fn of<R>(&self, ca_certificate: &[u8], look: impl FnOnce(&mut State) -> R) -> R {
            look(self.0.lock().unwrap().dbs.entry(sha256(&[ca_certificate])).or_default())
        }

        /// The databases of two machines do not reach each other, or do
        /// again.
        pub(crate) fn cut(&self, a: &[u8], b: &[u8], cut: bool) {
            let (a, b) = (sha256(&[a]), sha256(&[b]));
            let mut shared = self.0.lock().unwrap();
            shared.cut.retain(|pair| *pair != (a, b) && *pair != (b, a));
            if cut {
                shared.cut.push((a, b));
            }
        }
    }

    impl State {
        /// The database started again: what it last read of its peers was
        /// in its memory, and is gone until a peer answers again.
        pub(crate) fn started_again(&mut self) {
            self.links.clear();
        }

        /// Its directory is gone, and it starts with nothing.
        pub(crate) fn lose_everything(&mut self) {
            *self = State { lost: self.lost + 1, ..State::default() };
        }
    }

    impl Shared {
        /// A database reads the peers it is to read: every change it lacks,
        /// but what a seal that waits here does not name. A sealed
        /// collection takes nothing.
        fn pull(&mut self, me: [u8; 32]) {
            let wanted: Vec<(String, [u8; 32], Vec<String>)> = self.dbs[&me]
                .peers
                .iter()
                .map(|(name, (wanted, anchor))| (name.clone(), *anchor, wanted.shares.iter().filter(|(_, (_, pull))| *pull).map(|(collection, _)| collection.clone()).collect()))
                .collect();
            for (name, source, collections) in wanted {
                for collection in collections {
                    let reaches = !self.cut.contains(&(me, source)) && !self.cut.contains(&(source, me));
                    let served = self.dbs.get(&source).filter(|theirs| reaches && theirs.down.is_none()).and_then(|theirs| {
                        let serves = theirs.peers.values().any(|(wanted, anchor)| *anchor == me && wanted.shares.get(&collection).is_some_and(|(serve, _)| *serve));
                        theirs.collections.get(&collection).filter(|_| serves).cloned()
                    });
                    let mine = self.dbs.get_mut(&me).unwrap();
                    let link = mine.links.entry((name.clone(), collection.clone())).or_default();
                    let Some(theirs) = served else {
                        link.answers = false;
                        link.error = Some("no answer".to_string());
                        continue;
                    };
                    *link = Link { answers: true, error: None, no_room_here: mine.no_room, frozen: theirs.frozen.as_ref().map(|(label, _)| label.clone()), streams: theirs.tells(), sealed: theirs.sealed.clone() };
                    if mine.no_room {
                        continue;
                    }
                    let Some(here) = mine.collections.get_mut(&collection).filter(|here| here.sealed.is_none()) else { continue };
                    for (origin, documents) in &theirs.streams {
                        let upto = match &here.sealing {
                            Some(seal) => seal.heads.iter().find(|head| head.origin == *origin).map_or(0, |head| head.oseq as usize).min(documents.len()),
                            None => documents.len(),
                        };
                        let held = here.streams.entry(*origin).or_default();
                        if held.len() < upto {
                            held.extend(documents[held.len()..upto].iter().cloned());
                        }
                    }
                    here.streams.retain(|_, documents| !documents.is_empty());
                    here.complete();
                }
            }
        }
    }

    impl FakeDb {
        /// One call: the database's state, once it read its peers.
        fn call<R>(&self, what: &'static str, call: impl FnOnce(&mut State) -> Result<R, Fault>) -> Result<R, Fault> {
            let mut shared = self.net.0.lock().unwrap();
            let mine = shared.dbs.get_mut(&self.me).unwrap();
            if mine.stops_at.as_ref().is_some_and(|(at, _)| *at == what) {
                mine.down = mine.stops_at.take().map(|(_, why)| why);
            }
            if let Some(why) = mine.down.clone() {
                mine.asked_while_down.push(what);
                return Err(Fault::Unreached(why));
            }
            mine.asked.push(what);
            shared.pull(self.me);
            let state = shared.dbs.get_mut(&self.me).unwrap();
            let answer = call(state);
            if let Err(Fault::Refused { code, .. }) = &answer {
                state.refused.push((what, code.clone()));
            }
            answer
        }

        fn collection<'a>(state: &'a mut State, name: &str) -> Result<&'a mut Collection, Fault> {
            state.collections.get_mut(name).ok_or_else(|| refused(404, "COLLECTION_NOT_FOUND", name))
        }
    }

    fn matches(document: &Value, filter: &Value) -> bool {
        filter.as_object().is_none_or(|fields| {
            fields.iter().all(|(field, wanted)| match wanted.get("$nin").and_then(Value::as_array) {
                Some(not) => !not.contains(&document[field]),
                None => document[field] == *wanted,
            })
        })
    }

    impl Db for FakeDb {
        async fn replica(&self, collection: &str) -> Result<Replica, Fault> {
            self.call("replica", |state| {
                if state.half_made.contains(collection) {
                    return Err(refused(404, "NOT_REPLICATED", collection));
                }
                let held = Self::collection(state, collection)?;
                Ok(Replica { origin: held.origin, streams: held.heads(), frozen: held.frozen.clone(), sealing: held.sealing.clone(), sealed: held.sealed.clone(), discarded: held.discarded.len() as u64, streams_max: None })
            })
        }

        async fn make(&self, collection: &str) -> Result<(), Fault> {
            let me = self.me;
            self.call("make", |state| {
                state.half_made.remove(collection);
                let lost = [state.lost];
                state.collections.entry(collection.to_string()).or_insert_with(|| Collection { origin: sha256(&[&me, collection.as_bytes(), &lost]), ..Collection::default() });
                Ok(())
            })
        }

        async fn document(&self, collection: &str, id: &str) -> Result<Option<Value>, Fault> {
            self.call("document", |state| {
                if state.keeps_documents_back || state.keeps_back.as_deref() == Some(id) {
                    return Err(Fault::Unread("the document does not read".to_string()));
                }
                Ok(Self::collection(state, collection)?.streams.values().flatten().find(|document| document["_id"] == id).cloned())
            })
        }

        async fn collections(&self) -> Result<Vec<String>, Fault> {
            self.call("collections", |state| Ok(state.collections.keys().cloned().collect()))
        }

        async fn peers(&self) -> Result<Vec<Peer>, Fault> {
            self.call("peers", |state| {
                Ok(state
                    .peers
                    .iter()
                    .map(|(name, (wanted, anchor))| Peer {
                        name: name.clone(),
                        anchor: hex(anchor),
                        addresses: wanted.addresses.clone(),
                        shares: wanted.shares.iter().map(|(collection, (serve, pull))| (collection.clone(), (*serve, *pull, state.links.get(&(name.clone(), collection.clone())).cloned()))).collect(),
                    })
                    .collect())
            })
        }

        async fn put_peer(&self, name: &str, wanted: &PeerWanted) -> Result<(), Fault> {
            self.call("put_peer", |state| {
                // The anchor is read as the database reads it: one certificate, as PEM.
                let anchor = CertificateDer::from_pem_slice(wanted.anchor.as_bytes()).map_err(|_| refused(400, "INVALID_REPLICATION", "the anchor is no certificate"))?;
                if wanted.addresses.is_empty() || wanted.addresses.len() > 16 || wanted.addresses.iter().any(|address| address.parse::<SocketAddr>().is_err() && !address.contains('%')) {
                    return Err(refused(400, "INVALID_REPLICATION", "an address does not read"));
                }
                state.peers.insert(name.to_string(), (wanted.clone(), sha256(&[anchor.as_ref()])));
                Ok(())
            })
        }

        async fn thaw(&self, collection: &str) -> Result<(), Fault> {
            self.call("thaw", |state| {
                state.made.push("thaw".to_string());
                let held = Self::collection(state, collection)?;
                if held.sealed.is_some() {
                    return Err(refused(409, "COLLECTION_SEALED", collection));
                }
                held.frozen = None;
                held.sealing = None;
                Ok(())
            })
        }

        async fn freeze(&self, collection: &str, label: &str) -> Result<(), Fault> {
            self.call("freeze", |state| {
                state.made.push(format!("freeze {label}"));
                let held = Self::collection(state, collection)?;
                let so_already = held.frozen.as_ref().is_some_and(|(under, _)| under == label);
                if held.sealed.is_none() && held.sealing.is_none() && !so_already {
                    held.frozen = Some((label.to_string(), held.heads()));
                }
                Ok(())
            })
        }

        async fn seal(&self, collection: &str, heads: &[Head], statement: &Value) -> Result<(), Fault> {
            self.call("seal", |state| {
                state.made.push("seal".to_string());
                let held = Self::collection(state, collection)?;
                let mut heads = heads.to_vec();
                heads.sort();
                let mut said = collection.as_bytes().to_vec();
                for head in &heads {
                    said.extend([head.origin.as_slice(), &head.oseq.to_be_bytes(), head.hash.as_slice()].concat());
                }
                let seal = Seal { heads, statement: statement.clone(), digest: hex(&sha256(&[&said, statement.to_string().as_bytes()])) };
                if let Some(sealed) = &held.sealed {
                    return if sealed.digest == seal.digest { Ok(()) } else { Err(refused(409, "COLLECTION_SEALED", "with another seal")) };
                }
                for head in &seal.heads {
                    let here = held.streams.get(&head.origin).filter(|documents| documents.len() as u64 >= head.oseq);
                    if head.oseq == 0 || here.is_some_and(|documents| Collection::head(&head.origin, &documents[..head.oseq as usize]) != Some(*head)) {
                        return Err(refused(400, "INVALID_REPLICATION", "the seal names another change than this replica holds"));
                    }
                }
                if held.frozen.is_none() {
                    held.frozen = Some((String::new(), held.heads()));
                }
                held.sealing = Some(seal);
                held.complete();
                Ok(())
            })
        }

        async fn insert(&self, collection: &str, mut document: Value) -> Result<Value, Fault> {
            self.call("insert", |state| {
                state.next_id += 1;
                let next = state.next_id;
                let held = Self::collection(state, collection)?;
                if held.sealed.is_some() {
                    return Err(refused(409, "COLLECTION_SEALED", collection));
                }
                if held.frozen.is_some() || held.sealing.is_some() {
                    return Err(refused(409, "COLLECTION_FROZEN", collection));
                }
                let scope = format!("{}.", hex(&held.origin));
                let id = match document.get("_id").and_then(Value::as_str) {
                    Some(id) if id.starts_with(&scope) => id.to_string(),
                    Some(_) => return Err(refused(400, "INVALID_DOCUMENT", "an id of an append-only collection begins with its stream's name")),
                    None => format!("{scope}r{next:06}"),
                };
                if held.streams.values().flatten().any(|other| other["_id"] == id.as_str()) {
                    return Err(refused(409, "DOCUMENT_CONFLICT", &id));
                }
                let own = held.streams.entry(held.origin).or_default();
                document["_id"] = json!(id);
                document["_origin"] = json!(hex(&held.origin));
                document["_oseq"] = json!(own.len() as u64 + 1);
                own.push(document.clone());
                Ok(document)
            })
        }

        async fn query(&self, collection: &str, query: Value) -> Result<(Vec<Value>, Value), Fault> {
            self.call("query", |state| {
                let back = state.keeps_back.clone();
                let held = Self::collection(state, collection)?;
                // A read of a collection errs at a document that does not read.
                if back.is_some_and(|back| held.streams.values().flatten().any(|document| document["_id"] == back.as_str())) {
                    return Err(refused(500, "INTERNAL_ERROR", "a document does not read"));
                }
                let mut found: Vec<Value> = held.streams.values().flatten().filter(|document| matches(document, &query["filter"])).cloned().collect();
                found.sort_by_key(|document| (document["at_ms"].as_u64().unwrap_or(0), document["_id"].as_str().unwrap_or_default().to_string()));
                let from = query["cursor"].as_str().and_then(|cursor| cursor.parse::<usize>().ok()).unwrap_or(0);
                let limit = query["limit"].as_u64().unwrap_or(100) as usize;
                let page: Vec<Value> = found.iter().skip(from).take(limit).cloned().collect();
                let meta = if from + page.len() < found.len() { json!({"has_more": true, "next_cursor": (from + page.len()).to_string()}) } else { json!({}) };
                Ok((page, meta))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject as _;

    use super::*;

    fn place(ip: &[u8], scope: u32, port: u32) -> Endpoint {
        Endpoint { ip: ip.to_vec(), scope, port }
    }

    fn head(origin: u8, oseq: u64) -> Head {
        Head { origin: [origin; NAME_LEN], oseq, hash: [origin ^ 0x55; NAME_LEN] }
    }

    /// A certificate is written as the PEM a reader of PEM takes back:
    /// whatever its length, in lines of 64, between its two lines.
    #[test]
    fn a_certificate_is_written_as_pem_that_reads_back() {
        for length in [0usize, 1, 2, 3, 4, 47, 48, 49, 95, 96, 97, 1_000] {
            let der: Vec<u8> = (0..length).map(|i| (i * 31 + 7) as u8).collect();
            let pem = pem_of(&der);
            let lines: Vec<&str> = pem.lines().collect();
            assert!(lines.first().is_some_and(|line| line.ends_with("BEGIN CERTIFICATE-----")) && lines.last().is_some_and(|line| line.ends_with("END CERTIFICATE-----")), "{pem}");
            assert!(lines[1..lines.len() - 1].iter().all(|line| line.len() <= 64 && !line.is_empty()), "{length}");
            if length > 0 {
                assert_eq!(CertificateDer::from_pem_slice(pem.as_bytes()).expect("it reads").as_ref(), der.as_slice(), "{length} bytes");
            }
        }
        // RFC 4648's own examples.
        let text = |bytes: &[u8]| pem_of(bytes).lines().nth(1).unwrap_or_default().to_string();
        assert_eq!([text(b"f"), text(b"fo"), text(b"foo"), text(b"foob"), text(b"fooba"), text(b"foobar")], ["Zg==", "Zm8=", "Zm9v", "Zm9vYg==", "Zm9vYmE=", "Zm9vYmFy"]);
    }

    /// A member's ledger is read where the member was reached, on the
    /// ledger's port: each address once, a link's own with its card.
    #[test]
    fn a_members_ledger_is_read_where_the_member_was_reached_on_the_ledgers_port() {
        let reach = [
            place(&[192, 0, 2, 7], 0, 3347),
            place(&[0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], 3, 3347),
            place(&[192, 0, 2, 7], 0, 9999),
            place(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9], 0, 3347),
            place(&[1, 2, 3], 0, 3347),
        ];
        assert_eq!(addresses_of(&reach, 3348), ["192.0.2.7:3348", "[fe80::1%3]:3348", "[2001:db8::9]:3348"]);
        assert_eq!(addresses_of(&[], 3348), Vec::<String>::new());
        let many: Vec<Endpoint> = (0..40).map(|last| place(&[192, 0, 2, last], 0, 3347)).collect();
        assert_eq!(addresses_of(&many, 3348).len(), 16, "as many as the database takes");
    }

    /// A machine's database is one peer whatever epochs it shares with this
    /// one: named by its CA certificate, served while it is a member, read
    /// either way, and what it shares of other epochs stays.
    #[test]
    fn a_member_is_a_peer_by_its_ca_certificate_served_while_it_is_a_member() {
        let machine = Machine { name: "Aspen".to_string(), ca_certificate: vec![7; 300], reach: vec![place(&[192, 0, 2, 7], 0, 3347)] };
        let name = peer_name(&machine.ca_certificate);
        assert!(name.starts_with("embra-") && name.len() == 38 && name[6..].bytes().all(|b| b.is_ascii_hexdigit()), "{name}");
        assert_ne!(name, peer_name(&[8; 300]));
        let wanted = peer_wanted(&machine, true, "epoch_aa", 3348, None);
        assert_eq!(CertificateDer::from_pem_slice(wanted.anchor.as_bytes()).unwrap().as_ref(), machine.ca_certificate.as_slice());
        assert_eq!(wanted.addresses, ["192.0.2.7:3348"]);
        assert_eq!(wanted.shares, BTreeMap::from([("epoch_aa".to_string(), (true, true))]));
        // It holds another epoch's ledger with this machine, and was read
        // at another place before.
        let held = Peer {
            name: name.clone(),
            anchor: hex(ring::digest::digest(&ring::digest::SHA256, &machine.ca_certificate).as_ref()),
            addresses: vec!["192.0.2.9:3348".to_string(), "192.0.2.7:3348".to_string()],
            shares: BTreeMap::from([("epoch_bb".to_string(), (true, false, None)), ("epoch_aa".to_string(), (true, true, Some(Link::default())))]),
        };
        let removed = peer_wanted(&machine, false, "epoch_aa", 3348, Some(&held));
        assert_eq!(removed.shares, BTreeMap::from([("epoch_aa".to_string(), (false, false)), ("epoch_bb".to_string(), (true, false))]), "neither served nor read; the other epoch's as it was");
        assert_eq!(removed.addresses, ["192.0.2.7:3348", "192.0.2.9:3348"], "where it is reached now first, where it was read before behind");
        assert!(!peer_is(&held, &removed, &machine.ca_certificate), "the peer is put again");
        let same = Peer { addresses: removed.addresses.clone(), shares: BTreeMap::from([("epoch_bb".to_string(), (true, false, None)), ("epoch_aa".to_string(), (false, false, None))]), ..held.clone() };
        assert!(peer_is(&same, &removed, &machine.ca_certificate), "what the database holds is what is wanted: nothing is put");
        assert!(!peer_is(&Peer { anchor: "00".repeat(32), ..same.clone() }, &removed, &machine.ca_certificate), "another certificate under the name");
        assert!(!peer_is(&Peer { addresses: vec!["192.0.2.7:3348".to_string()], ..same.clone() }, &removed, &machine.ca_certificate), "other places alone");
        assert!(!peer_is(&Peer { shares: BTreeMap::from([("epoch_bb".to_string(), (true, false, None)), ("epoch_aa".to_string(), (true, true, None))]), ..same.clone() }, &removed, &machine.ca_certificate), "another share alone");

        // The peers of an epoch: every other machine that was reached, and
        // none that is held as wanted already. This machine is none of its own.
        let machines: Vec<Machine> = (0..4u8).map(|of| Machine { name: format!("m{of}"), ca_certificate: vec![of + 1; 40], reach: if of == 3 { Vec::new() } else { vec![place(&[192, 0, 2, of + 1], 0, 3347)] } }).collect();
        let all = peers_wanted(1, 0b0101, &machines, "epoch_aa", 3348, &[]);
        assert_eq!(all.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(), [peer_name(&machines[0].ca_certificate), peer_name(&machines[2].ca_certificate)], "not itself, and not a machine that was reached nowhere");
        assert_eq!(all[0].1, peer_wanted(&machines[0], true, "epoch_aa", 3348, None));
        assert_eq!(all[1].1.shares["epoch_aa"], (true, true));
        assert_eq!(peers_wanted(1, 0b0001, &machines, "epoch_aa", 3348, &[]).len(), 1, "a machine that is no member is made no peer");
        let as_held = |(name, wanted): &(String, PeerWanted), machine: &Machine| Peer {
            name: name.clone(),
            anchor: hex(ring::digest::digest(&ring::digest::SHA256, &machine.ca_certificate).as_ref()),
            addresses: wanted.addresses.clone(),
            shares: wanted.shares.iter().map(|(collection, (serve, pull))| (collection.clone(), (*serve, *pull, None))).collect(),
        };
        let held = [as_held(&all[0], &machines[0])];
        assert_eq!(peers_wanted(1, 0b0101, &machines, "epoch_aa", 3348, &held).iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(), [peer_name(&machines[2].ca_certificate)], "the one that is held so is not put again");

        // The binding's record is written for the stream it names, under that stream's name.
        let binding = LedgerBinding { epoch_id: vec![1; 16], member: 2, origin: vec![9; NAME_LEN], key: None, signature: vec![3; 64] };
        let document = binding_document(&[9; NAME_LEN], &binding, 1_784_505_600_000).expect("the stream it names");
        assert_eq!((document["_id"].as_str(), document["kind"].as_str()), (Some(format!("{}.binding", "09".repeat(32)).as_str()), Some(KIND_BINDING)));
        assert_eq!(document["binding"].as_str().and_then(bytes_of).and_then(|bytes| LedgerBinding::decode(bytes.as_slice()).ok()), Some(binding.clone()));
        // It says when it was written, as every record the service writes does.
        assert_eq!(document["at_ms"].as_u64(), Some(1_784_505_600_000));
        assert_eq!(binding_document(&[8; NAME_LEN], &binding, 1), None, "another stream's binding binds none here");
    }

    /// The protocol is told this machine's own database and each other
    /// machine's whose database answers; a record is held by the members
    /// in effect that tell its change, this machine by what it tells
    /// others; and a stream is settled as far as a majority of them reach.
    #[test]
    fn what_the_databases_say_is_told_to_the_protocol_and_counted_by_member() {
        let machines: Vec<Machine> = (0..4u8).map(|machine| Machine { name: format!("m{machine}"), ca_certificate: vec![machine + 1; 40], reach: Vec::new() }).collect();
        let collection = "epoch_aa";
        let link = |answers: bool, frozen: Option<&str>, streams: &[Head]| Link { answers, error: (!answers).then(|| "refused".to_string()), frozen: frozen.map(str::to_string), streams: streams.to_vec(), ..Link::default() };
        let peer = |machine: usize, link: Option<Link>| Peer { name: peer_name(&machines[machine].ca_certificate), shares: BTreeMap::from([(collection.to_string(), (true, true, link)), ("epoch_bb".to_string(), (true, true, Some(Link { answers: true, streams: vec![head(9, 9)], ..Link::default() })))]), ..Peer::default() };
        let peers = [peer(0, Some(link(true, Some("pause 1.4"), &[head(1, 3)]))), peer(2, Some(link(false, Some("pause 1.4"), &[head(1, 2), head(2, 7)]))), peer(3, None)];
        let own = Replica { origin: [2; NAME_LEN], streams: vec![head(1, 3), head(2, 8)], frozen: Some(("pause 1.4".to_string(), vec![head(1, 3), head(2, 6)])), sealing: Some(Seal { heads: vec![head(2, 8)], ..Seal::default() }), ..Replica::default() };

        let seen = seen_of(1, &machines, collection, Some(&own), &peers, &BTreeSet::new());
        assert_eq!(seen.own, Some(Own { frozen: Some("pause 1.4".to_string()), heads: vec![head(1, 3), head(2, 8)], seal: Some(vec![head(2, 8)]), unsure: false }), "its own: what is on its disk, and the seal asked of it");
        assert_eq!(
            seen.members,
            [Some(Told { frozen: Some("pause 1.4".to_string()), heads: vec![head(1, 3)] }), None, None, None],
            "the first answers; this machine's own place, a database that did not answer at the last try, and one that was never read say nothing"
        );
        assert_eq!(seen_of(1, &machines, collection, None, &peers, &BTreeSet::new()).own, None);
        assert_eq!(seen_of(1, &machines, "epoch_cc", Some(&own), &peers, &BTreeSet::new()).members, [None, None, None, None], "another collection's links say nothing of this one");
        // A machine is not told of by a link of its own name at its own place.
        assert_eq!(seen_of(0, &machines, collection, Some(&own), &peers, &BTreeSet::new()).members[0], None);
        // A database with no place left holds no further stream: the ones
        // of a member it does not hold are left out of what that member tells.
        let few = |max: Option<usize>| Replica { streams: vec![head(2, 8)], streams_max: max, ..own.clone() };
        let of_the_first = |own: &Replica| seen_of(1, &machines, collection, Some(own), &peers, &BTreeSet::new()).members[0].clone().unwrap().heads;
        assert_eq!((of_the_first(&few(None)), of_the_first(&few(Some(2)))), (vec![head(1, 3)], vec![head(1, 3)]));
        assert_eq!(of_the_first(&few(Some(1))), Vec::new());
        // A stream that is nobody's is told of by none of them.
        let nobodys = BTreeSet::from([[1; NAME_LEN]]);
        let seen = seen_of(1, &machines, collection, Some(&own), &peers, &nobodys);
        assert_eq!((seen.own.unwrap().heads, seen.members[0].clone().unwrap().heads), (vec![head(2, 8)], Vec::new()));

        // Who holds what: the members in effect (the fourth is removed here).
        let told = told_by(1, 0b0111, &machines, collection, Some(&own), &peers);
        assert_eq!(told, [vec![head(1, 3)], vec![head(1, 3), head(2, 6)], vec![head(1, 2), head(2, 7)]], "frozen, this machine tells what it froze with; a member that does not answer now told this then");
        assert_eq!(told_by(1, 0b1111, &machines, collection, Some(&own), &peers).len(), 4);
        assert_eq!(told_by(1, 0b1111, &machines, collection, Some(&own), &peers)[3], Vec::<Head>::new());
        assert_eq!(told_by(1, 0b0111, &machines, collection, None, &peers)[1], Vec::<Head>::new(), "a database of its own that does not answer tells nothing");
        let (one, two) = ([1; NAME_LEN], [2; NAME_LEN]);
        assert_eq!([held_by(&told, &one, 1), held_by(&told, &one, 2), held_by(&told, &one, 3), held_by(&told, &one, 4)], [3, 3, 2, 0]);
        assert_eq!([held_by(&told, &two, 6), held_by(&told, &two, 7), held_by(&told, &two, 8)], [2, 1, 0]);
        assert_eq!(held_by(&told, &[7; NAME_LEN], 1), 0, "a stream nobody tells");
        // Two of three are a majority: the stream is settled as far as the second of them reaches.
        assert_eq!([settled_upto(&told, &one, 2), settled_upto(&told, &two, 2), settled_upto(&told, &[7; NAME_LEN], 2)], [3, 6, 0]);
        assert_eq!([settled_upto(&told, &one, 3), settled_upto(&told, &two, 3), settled_upto(&told, &one, 1), settled_upto(&told, &one, 4)], [2, 0, 3, 0], "all three, the first alone, and more members than tell");
        assert_eq!(settled_upto(&told, &one, 0), 0);

        // What the epoch's line is told of it: every record this machine's
        // database holds, how many of them a majority holds (never more of
        // a stream than is held here), and the digest of a seal that is
        // taken, not of one that waits.
        assert_eq!(counted(&own, &told, 2), Counts { records: 11, settled: 9, digest: String::new() }, "3 and 8 held; 3 and 6 settled; its seal waits");
        let waits = Replica { sealing: Some(Seal { heads: vec![head(2, 8)], digest: "w1w1".to_string(), ..Seal::default() }), ..own.clone() };
        assert_eq!(counted(&waits, &told, 2).digest, "", "a seal that waits has no digest the line says");
        assert_eq!(counted(&own, &told, 3), Counts { records: 11, settled: 2, digest: String::new() });
        let ahead = [vec![head(1, 9)], vec![head(1, 9)], vec![head(1, 9)]];
        assert_eq!(counted(&own, &ahead, 2).settled, 3, "the others tell more of a stream than is held here: what is held of it is settled");
        let sealed = Replica { sealing: None, sealed: Some(Seal { heads: vec![head(2, 8)], digest: "d1d1".to_string(), ..Seal::default() }), ..own.clone() };
        assert_eq!(counted(&sealed, &told, 2).digest, "d1d1");
        assert_eq!(counted(&Replica { streams: Vec::new(), ..own.clone() }, &told, 2), Counts::default());
    }

    /// An entry that is no record here waits until this machine's streams are
    /// here as far as the members' databases tell of them, and for nothing
    /// else: not for what other members wrote, for a stream there is no place
    /// for, or for the word of a member that is none any more.
    #[test]
    fn this_machines_own_streams_alone_are_waited_for_and_only_where_somebody_can_tell() {
        let machines: Vec<Machine> = (1..3u8).map(|machine| Machine { name: format!("m{machine}"), ca_certificate: vec![machine; 40], reach: Vec::new() }).collect();
        let others: Vec<&Machine> = machines.iter().collect();
        let says = |machine: usize, answers: bool, streams: &[Head]| {
            let link = Link { answers, streams: streams.to_vec(), ..Link::default() };
            Peer { name: peer_name(&machines[machine].ca_certificate), shares: BTreeMap::from([("epoch_aa".to_string(), (true, true, Some(link)))]), ..Peer::default() }
        };
        // The first stream is this machine's, the second another's, the third nobody's, and the fourth is not known.
        let of = |origin: &[u8; NAME_LEN]| [Owner::This, Owner::Another, Owner::Nobody, Owner::Unknown][origin[0] as usize - 1];
        let holds = |streams: &[Head], max: Option<usize>, peers: &[Peer]| holds_its_own_streams(&others, "epoch_aa", &Replica { streams: streams.to_vec(), streams_max: max, ..Replica::default() }, peers, of);
        assert!(!holds(&[], None, &[]) && !holds(&[], None, &[says(0, false, &[])]), "no database answers");
        assert!(holds(&[], None, &[says(0, true, &[]), says(1, false, &[head(1, 9)])]), "one that answers tells of none of this machine's");
        assert!(!holds(&[head(1, 2)], None, &[says(0, true, &[head(1, 3)])]) && holds(&[head(1, 3)], None, &[says(0, true, &[head(1, 3)])]));
        assert!(!holds(&[], None, &[says(0, true, &[]), says(1, true, &[head(1, 1)])]), "each that answers is heard");
        assert!(holds(&[], None, &[says(0, true, &[head(2, 7), head(3, 7)])]), "another's and nobody's");
        assert!(!holds(&[], None, &[says(0, true, &[head(4, 1)])]), "whose it is shows once it is here");
        assert!(holds(&[head(2, 1)], Some(1), &[says(0, true, &[head(4, 1)])]) && !holds(&[head(2, 1)], Some(2), &[says(0, true, &[head(4, 1)])]), "no place for a further one");
        assert!(holds_its_own_streams(&[], "epoch_aa", &Replica::default(), &[], of), "no other member is left to tell");
    }

    #[test]
    fn an_epochs_collection_and_a_seals_statement_read_back() {
        let epoch = [0xab; 16];
        assert_eq!(collection_of(&epoch), format!("epoch_{}", "ab".repeat(16)));
        assert_eq!(epoch_of(&collection_of(&epoch)), Some(epoch));
        for other in ["epoch_", "epoch_zz", "ledger", &format!("epoch_{}", "ab".repeat(15)), &format!("epochs_{}", "ab".repeat(16))] {
            assert_eq!(epoch_of(other), None, "{other}");
        }
        let statement = LedgerStatement { epoch_id: epoch.to_vec(), declare: Some(embra_swarm::proto::Envelope { body: vec![1, 2, 3], signature: vec![4; 64] }), key: None };
        let said = statement_json(&statement);
        assert_eq!(statement_of(&said), Some(statement.clone()));
        assert_eq!(said, statement_json(&statement), "the same bytes whoever writes it");
        for other in [json!({}), json!({"embra_swarm_ledger_statement": 7}), json!({"embra_swarm_ledger_statement": "zz"}), json!({"embra_swarm_ledger_statement": "abc"}), json!("text")] {
            assert_eq!(statement_of(&other), None, "{other}");
        }
    }

    /// A database that takes nothing new says so in this machine's words,
    /// and not by a flag of its own program.
    #[test]
    fn a_full_disk_is_said_in_words_an_operator_has_a_use_for() {
        let full = Fault::Refused { status: 507, code: "INSUFFICIENT_STORAGE".into(), message: "less than --min-free-mb".into() }.to_string();
        assert_eq!(full, "DATA is nearly full on this machine: the ledger's database takes nothing new while less than 128 MiB are free there");
    }

    /// A record has a kind named as a frame's kind is, a title of one line
    /// and a body within its bound, and names records by their ids.
    #[test]
    fn a_record_is_held_to_its_bounds() {
        let record = Record { kind: "decision".to_string(), title: "Where the archives disagree".to_string(), body: "x".repeat(BODY_MAX_BYTES), refs: vec!["aa.r1".to_string(); REFS_MAX] };
        assert_eq!(record_fault(&record), None);
        let not = |change: &dyn Fn(&mut Record)| {
            let mut other = record.clone();
            change(&mut other);
            record_fault(&other).expect("it is refused")
        };
        for kind in ["", "Decision", "swarm.log", "1st", "a b", &"k".repeat(33)] {
            assert!(not(&|record| record.kind = kind.to_string()).starts_with("a record's kind is a lowercase letter"), "{kind}");
        }
        for title in ["", "  ", "two\nlines", &"t".repeat(TITLE_MAX_BYTES + 1)] {
            assert_eq!(not(&|record| record.title = title.to_string()), "a record's title is one line of 200 bytes at most, and not empty");
        }
        assert_eq!(not(&|record| record.body.push('x')), "a record's body is 64 KiB at most; this one is 65537 bytes");
        assert_eq!(not(&|record| record.refs.push("one-more".to_string())), "a record names 16 records at most, each by its id");
        for named in ["", "a b", &"r".repeat(REF_MAX_BYTES + 1)] {
            assert_eq!(not(&|record| record.refs = vec![named.to_string()]), "a record names 16 records at most, each by its id");
        }
        assert_eq!(record_fault(&Record { body: String::new(), refs: Vec::new(), title: "t".repeat(TITLE_MAX_BYTES), ..record.clone() }), None, "at the bounds");
    }

    /// A member counts with sixteen streams at a close, the same ones at
    /// every machine, and nobody's with none.
    #[test]
    fn a_member_counts_with_so_many_streams_at_a_close() {
        let named = |n: u8| [n; NAME_LEN];
        let streams: BTreeMap<_, _> = (0..40u8).map(|n| (named(n), usize::from(n % 2 == 0))).collect();
        let nobodys = BTreeSet::from([named(200)]);
        let out = left_out_of(&streams, &nobodys);
        assert_eq!(out.len(), 2 * (20 - STREAMS_OF_A_MEMBER) + 1);
        assert!(out.contains(&named(200)) && out.contains(&named(39)) && out.contains(&named(38)) && !out.contains(&named(31)));
    }

    /// A collection that is there is left as it is. One an earlier release
    /// enabled was given no largest document, and refuses to be asked for
    /// one: no further ledger was fetched on a machine that had fetched one.
    #[tokio::test]
    async fn a_collection_an_earlier_release_enabled_is_left_as_it_is() {
        use embra_common::tls::test_support::{StandInDatabase, TestCa};
        use embra_common::tls::{LEDGER_SERVICE, name_of};

        let dir = std::env::temp_dir().join(format!("embra-swarmd-ledger-earlier-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ca_file, key_file) = (dir.join("ca.crt"), dir.join("api.key"));
        let ca = TestCa::new();
        std::fs::write(&ca_file, &ca.pem).unwrap();
        std::fs::write(&key_file, "0123456789abcdef0123456789abcdef").unwrap();
        let refused = |code: &str| json!({"ok": false, "error": {"code": code, "message": "as it stands"}}).to_string();
        let done = || json!({"ok": true, "data": {}, "meta": {}}).to_string();
        let database = StandInDatabase::start_asked(&ca, &name_of(LEDGER_SERVICE), move |asked| match (asked.method.as_str(), asked.path.as_str()) {
            ("POST", "/_collections") => (409, refused("COLLECTION_EXISTS")),
            ("GET", "/earlier/replication") | ("PUT", "/bare/replication") => (200, done()),
            ("GET", "/bare/replication") => (404, refused("NOT_REPLICATED")),
            ("PUT", _) => (400, refused("INVALID_REPLICATION")),
            _ => (500, String::new()),
        })
        .await;
        let db = HttpDb::new(ca_file, At { address: database.address, key_file, replication_port: 3348 });
        db.make("earlier").await.expect("it is there");
        db.make("bare").await.expect("one that was made and not enabled is enabled");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One answer to the brain holds as many records as fit it, one at the
    /// least: a hundred of the largest are more than its client reads.
    #[test]
    fn a_page_of_records_is_held_to_what_the_brain_reads() {
        let record = |bytes: usize| json!({"_id": "aa.r1", "body": "b".repeat(bytes)});
        let small: Vec<Value> = (0..PAGE_MAX).map(|_| record(100)).collect();
        assert_eq!(fitting(&small), PAGE_MAX as usize);
        let large: Vec<Value> = (0..PAGE_MAX).map(|_| record(1 << 20)).collect();
        assert_eq!(fitting(&large), (PAGE_BYTES >> 20) - 1, "with what stands around each");
        assert_eq!((fitting(&[record(PAGE_BYTES + 1), record(1)]), fitting(&[])), (1, 0));
    }

    /// What the database says is read as the vendored database writes it:
    /// the names this service reads are fields of its structs, and the
    /// paths it calls are routes of its router.
    #[test]
    fn what_the_database_is_asked_and_answers_is_what_the_vendored_database_has() {
        let source = |file: &str| std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../wardsondb/src").join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        let fields_of = |text: &str, of: &str| -> String {
            let from = text.find(&format!("pub struct {of} {{")).unwrap_or_else(|| panic!("struct {of}"));
            text[from..from + text[from..].find("\n}\n").expect("its end")].to_string()
        };
        let (replication, peers, seal) = (source("replication/mod.rs"), source("replication/peers.rs"), source("replication/seal.rs"));
        for (text, of, fields) in [
            (&replication, "Status", &["origin: Origin", "streams: Vec<StreamStatus>", "frozen: Option<Frozen>", "sealing: Option<seal::Seal>", "sealed: Option<seal::Seal>", "discarded: u64"][..]),
            (&replication, "StreamStatus", &["origin: Origin", "oseq: u64", "hash: Hash"][..]),
            (&replication, "StreamHead", &["origin: Origin", "oseq: u64", "hash: Hash"][..]),
            (&replication, "Frozen", &["label: String", "streams: Vec<StreamHead>"][..]),
            (&seal, "Seal", &["heads: BTreeMap<Origin, SealedHead>", "statement: Value", "digest: Hash"][..]),
            (&seal, "SealedHead", &["oseq: u64", "hash: Hash"][..]),
            (&peers, "PeerStatus", &["name: String", "anchor: String", "addresses: Vec<String>", "collections: BTreeMap<String, ShareStatus>"][..]),
            (&peers, "ShareStatus", &["serve: bool", "pull: bool", "link: Option<Link>"][..]),
            (&peers, "Link", &["reached_at: Option<String>", "error: Option<String>", "streams: Vec<StreamHead>", "frozen: Option<String>", "sealed: Option<Seal>"][..]),
            (&peers, "PeerConfig", &["anchor: String", "addresses: Vec<String>", "collections: BTreeMap<String, Share>"][..]),
        ] {
            let said = fields_of(text, of);
            for field in fields {
                assert!(said.contains(&format!("pub {field},")), "{of} has no field `{field}`");
            }
        }
        let router = source("server/mod.rs");
        let code = include_str!("ledger.rs").split("\n#[cfg(test)]\n").next().unwrap();
        for route in [
            "/_collections",
            "/_replication/peers",
            "/_replication/peers/{name}",
            "/{collection}/replication",
            "/{collection}/replication/freeze",
            "/{collection}/replication/thaw",
            "/{collection}/replication/seal",
            "/{collection}/docs",
            "/{collection}/docs/{id}",
            "/{collection}/query",
        ] {
            assert!(router.contains(&format!("\"{route}\"")), "the router has no {route}");
            assert!(code.contains(&format!("\"{route}\"")) || code.contains(&format!("format!(\"{route}\")")), "this service calls no {route}");
        }
        // A collection is given its largest document as it is enabled.
        assert!(source("server/routes/replication.rs").contains("pub document_max: Option<u64>,") && code.contains("\"document_max\": DOCUMENT_MAX"));
        // The peers are answered under their own name, the collections as a bare list.
        assert!(source("server/routes/replication.rs").contains("serde_json::json!({ \"peers\": peers })") && code.contains("data.get_mut(\"peers\")"));
        let errors = source("error.rs");
        for refusal in ["DOCUMENT_NOT_FOUND", "COLLECTION_NOT_FOUND", "NOT_REPLICATED", "COLLECTION_EXISTS", "COLLECTION_FROZEN", "COLLECTION_SEALED", "DOCUMENT_CONFLICT", "INSUFFICIENT_STORAGE"] {
            assert!(errors.contains(&format!("\"{refusal}\"")), "the database has no refusal {refusal}");
            assert!(code.contains(&format!("\"{refusal}\"")), "this service reads no refusal {refusal}");
        }
        // The one refusal that is known by its words: a link has no code.
        assert!(errors.contains(&format!("\"{NO_ROOM}{{free_mb}} MiB are free")), "the database says its want of room another way");
        for field in ["\"_origin\"", "\"_oseq\""] {
            assert!(source("replication/journal.rs").contains(field) && code.contains(field), "{field}");
        }
    }

    /// The database's answers are read: a collection's replication, with
    /// what it froze with and its seal, and a peer with what its link met.
    #[test]
    fn the_databases_status_and_its_peers_are_read() {
        let (a, b, hash) = ("11".repeat(32), "22".repeat(32), "33".repeat(32));
        let replica = replica_of(json!({
            "collection": "epoch_aa", "origin": a, "journal_id": "71be", "journal": 4, "synced": 4, "admit": "all", "append_only": true,
            "streams": [{"origin": b, "oseq": 2, "hash": hash, "forked": false}, {"origin": a, "oseq": 5, "hash": hash, "forked": false}],
            "conflicts": 0, "pulls": [], "discarded": 3,
            "frozen": {"label": "pause 1.7", "at": "2026-12-18T00:00:00Z", "streams": [{"origin": a, "oseq": 4, "hash": hash}]},
            "sealing": {"heads": {&a: {"oseq": 5, "hash": hash}}, "statement": {"x": 1}, "digest": "d1"},
        }))
        .unwrap();
        let at = |origin: u8, oseq: u64| Head { origin: [origin; NAME_LEN], oseq, hash: [0x33; NAME_LEN] };
        assert_eq!(replica.origin, [0x11; NAME_LEN]);
        assert_eq!(replica.streams, [at(0x11, 5), at(0x22, 2)], "in the streams' order");
        assert_eq!(replica.frozen, Some(("pause 1.7".to_string(), vec![at(0x11, 4)])));
        assert_eq!(replica.sealing, Some(Seal { heads: vec![at(0x11, 5)], statement: json!({"x": 1}), digest: "d1".to_string() }));
        assert_eq!((replica.sealed.clone(), replica.discarded), (None, 3));
        assert_eq!(replica.tells(), [at(0x11, 4)], "frozen, it tells what it froze with");
        assert_eq!(Replica { frozen: None, ..replica.clone() }.tells(), [at(0x11, 5), at(0x22, 2)]);
        assert_eq!(Replica { sealed: replica.sealing.clone(), ..replica.clone() }.tells(), [at(0x11, 5)], "sealed, the seal's heads");
        assert!(matches!(replica_of(json!({"origin": "xyz"})), Err(Fault::Unread(_))));
        assert!(matches!(replica_of(json!({"origin": a, "streams": [{"origin": "short", "oseq": 1, "hash": hash}]})), Err(Fault::Unread(_))));

        let peers: Vec<PeerJson> = serde_json::from_value(json!([{
            "name": "embra-0011", "anchor": "aa55", "addresses": ["192.0.2.7:3348"],
            "collections": {
                "epoch_aa": {"serve": true, "pull": true, "checkpoint": 9, "link": {"reached_at": "2026-12-18T00:00:01Z", "address": "192.0.2.7:3348", "origin": b, "head": 9, "streams": [{"origin": b, "oseq": 2, "hash": hash}], "frozen": "pause 1.7", "restarts": 0}},
                "epoch_bb": {"serve": false, "pull": true, "link": {"reached_at": "2026-12-18T00:00:01Z", "error": "refused", "error_at": "2026-12-18T00:00:02Z", "head": 0, "streams": [], "restarts": 1}},
                "epoch_cc": {"serve": true, "pull": false},
            },
        }]))
        .unwrap();
        let peer = peer_of(peers.into_iter().next().unwrap()).unwrap();
        assert_eq!((peer.name.as_str(), peer.anchor.as_str(), peer.addresses.len()), ("embra-0011", "aa55", 1));
        let (serve, pull, link) = &peer.shares["epoch_aa"];
        assert_eq!((*serve, *pull), (true, true));
        assert_eq!(link.clone().unwrap(), Link { answers: true, frozen: Some("pause 1.7".to_string()), streams: vec![at(0x22, 2)], ..Link::default() });
        let (_, _, failed) = &peer.shares["epoch_bb"];
        assert!(!failed.as_ref().unwrap().answers, "a try that failed since: it does not answer");
        let never: LinkJson = serde_json::from_value(json!({"head": 0, "streams": [], "restarts": 0})).unwrap();
        let never = peer_of(PeerJson { name: "p".to_string(), anchor: String::new(), addresses: Vec::new(), collections: BTreeMap::from([("c".to_string(), ShareJson { serve: true, pull: true, link: Some(never) })]) }).unwrap();
        assert!(!never.shares["c"].2.as_ref().unwrap().answers, "a peer that was never reached does not answer");
        // This machine's own want of room, which stands on the peer's link.
        let full: LinkJson = serde_json::from_value(json!({"reached_at": "2026-12-18T00:00:01Z", "error": "No room: 100 MiB are free on the data directory's filesystem", "head": 9, "streams": [{"origin": b, "oseq": 2, "hash": hash}], "restarts": 0})).unwrap();
        let full = peer_of(PeerJson { name: "p".to_string(), anchor: String::new(), addresses: Vec::new(), collections: BTreeMap::from([("c".to_string(), ShareJson { serve: true, pull: true, link: Some(full) })]) }).unwrap();
        assert_eq!(full.shares["c"].2.clone().unwrap(), Link { answers: true, no_room_here: true, streams: vec![at(0x22, 2)], ..Link::default() });
        assert_eq!(peer.shares["epoch_cc"], (true, false, None));
        // A seal's heads as the database is told them.
        assert_eq!(heads_json(&[at(0x11, 5)]), json!({a: {"oseq": 5, "hash": hash}}));
    }

    /// One database program of the test's own, ended with the test.
    struct Program {
        child: std::process::Child,
        dir: PathBuf,
    }

    impl Drop for Program {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn until<T, F, Fut>(what: &str, mut look: F) -> T
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<T>>,
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(found) = look().await {
                return found;
            }
            assert!(std::time::Instant::now() < deadline, "not within its time: {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// embrad makes the ledger's database another key before each of its
    /// starts, and starts it again by itself while this service goes on: a
    /// call goes with the key that stands in the file then.
    #[tokio::test]
    async fn a_database_that_was_started_again_is_asked_with_its_new_key() {
        use embra_common::tls::test_support::{StandInDatabase, TestCa};
        use embra_common::tls::{LEDGER_SERVICE, name_of};

        let dir = std::env::temp_dir().join(format!("embra-swarmd-ledger-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ca_file, key_file) = (dir.join("ca.crt"), dir.join("api.key"));
        let ca = TestCa::new();
        std::fs::write(&ca_file, &ca.pem).unwrap();
        let in_force = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let key = in_force.clone();
        let database = StandInDatabase::start(&ca, &name_of(LEDGER_SERVICE), move |_, shown| match shown == Some(key.lock().unwrap().as_str()) {
            true => (200, r#"{"ok":true,"data":[],"meta":{}}"#.to_string()),
            false => (401, r#"{"ok":false,"error":{"code":"UNAUTHORIZED","message":"no key"}}"#.to_string()),
        })
        .await;
        let address = database.address;

        let db = HttpDb::new(ca_file, At { address, key_file: key_file.clone(), replication_port: 3348 });
        for start in ["0123456789abcdef0123456789abcdef", "fedcba9876543210fedcba9876543210"] {
            *in_force.lock().unwrap() = start.to_string();
            std::fs::write(&key_file, format!("{start}\n")).unwrap();
            assert_eq!(db.collections().await.expect("the key of this start"), Vec::<String>::new());
        }
        // Between two starts there is a moment without one.
        std::fs::remove_file(&key_file).unwrap();
        assert!(matches!(db.collections().await, Err(Fault::Unreached(why)) if why.contains("key could not be read")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The database's own program, twice, each started as embrad starts the
    /// ledger's database, asked through this service's client and named as
    /// the other's peer the way this service names a member: what is asked
    /// is taken, what is answered is read, and the two read each other. It
    /// runs the program the workspace built, so it is asked for by name:
    /// `cargo build -p wardsondb`, then
    /// `cargo test -p embra-swarmd -- --ignored the_database_itself`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "runs the database's program: build it first (cargo build -p wardsondb)"]
    async fn the_database_itself_is_asked_and_read_as_this_service_does() {
        use embra_common::tls::test_support::{TestCa, Usage};
        use rcgen::ExtendedKeyUsagePurpose;

        use crate::tls::test_support::Ca;

        let program = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("wardsondb");
        assert!(program.exists(), "the database's program is not built at {}: cargo build -p wardsondb", program.display());
        // One port for both databases' journals, each on an address of its own.
        let free = |ip: [u8; 4]| std::net::TcpListener::bind((std::net::Ipv4Addr::from(ip), 0)).unwrap().local_addr().unwrap().port();
        let replication_port = free([127, 0, 0, 2]);
        let loopback = TestCa::new();
        let machines = [("Embra", [127, 0, 0, 2u8]), ("Aspen", [127, 0, 0, 3u8])];
        let cas: Vec<Ca> = machines.iter().map(|(name, _)| Ca::new(name)).collect();
        let mut programs = Vec::new();
        let mut dbs = Vec::new();
        for ((name, ip), ca) in machines.iter().zip(&cas) {
            let dir = std::env::temp_dir().join(format!("embra-swarmd-database-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let write = |file: &str, text: &str| {
                let path = dir.join(file);
                std::fs::write(&path, text).unwrap();
                path
            };
            let (api, api_key) = loopback.issue_pem(&["wardsondb-ledger.localhost"], &[], Usage::Server, 1970, 9999);
            let (port, port_key) = ca.leaf_pems(&[ExtendedKeyUsagePurpose::ServerAuth]);
            let (reader, reader_key) = ca.leaf_pems(&[ExtendedKeyUsagePurpose::ClientAuth]);
            let api_port = free([127, 0, 0, 1]);
            let key_file = write("api.key", "0123456789abcdef0123456789abcdef\n");
            let child = std::process::Command::new(&program)
                .args(["--storage-engine", "fjall", "--bind", "127.0.0.1", "--port", &api_port.to_string(), "--log-file", "/dev/null", "--tls", "--replication"])
                .arg("--data-dir")
                .arg(dir.join("data"))
                .arg("--tls-cert")
                .arg(write("server.crt", &api))
                .arg("--tls-key")
                .arg(write("server.key", &api_key))
                .arg("--api-key-file")
                .arg(&key_file)
                .args(["--replication-bind", &std::net::Ipv4Addr::from(*ip).to_string(), "--replication-port", &replication_port.to_string()])
                .arg("--replication-cert")
                .arg(write("port.crt", &port))
                .arg("--replication-key")
                .arg(write("port.key", &port_key))
                .arg("--replication-client-cert")
                .arg(write("reader.crt", &reader))
                .arg("--replication-client-key")
                .arg(write("reader.key", &reader_key))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("the database's program starts");
            let ca_file = write("ca.crt", &loopback.pem);
            dbs.push(HttpDb::new(ca_file, At { address: SocketAddr::from(([127, 0, 0, 1], api_port)), key_file, replication_port }));
            programs.push(Program { child, dir });
        }
        for db in &dbs {
            until("the database answers", || async { db.collections().await.ok() }).await;
        }

        // The collection: made, replicated, append-only; made again, as it is.
        let collection = collection_of(&[0xab; 16]);
        assert!(dbs[0].replica(&collection).await.unwrap_err().is("COLLECTION_NOT_FOUND"));
        for db in &dbs {
            db.make(&collection).await.unwrap();
            db.make(&collection).await.unwrap();
            assert_eq!(db.collections().await.unwrap(), std::slice::from_ref(&collection));
        }
        let first = dbs[0].replica(&collection).await.unwrap();
        assert!(first.streams.is_empty() && first.frozen.is_none() && first.sealed.is_none() && first.sealing.is_none());
        let origins = [first.origin, dbs[1].replica(&collection).await.unwrap().origin];
        assert_ne!(origins[0], origins[1], "a stream a database");

        // Each is the other's peer, as this service names a member.
        for (me, db) in dbs.iter().enumerate() {
            let other = 1 - me;
            let machine = Machine { name: machines[other].0.to_string(), ca_certificate: cas[other].der(), reach: vec![Endpoint { ip: machines[other].1.to_vec(), scope: 0, port: 3347 }] };
            let name = peer_name(&machine.ca_certificate);
            let wanted = peer_wanted(&machine, true, &collection, replication_port, None);
            db.put_peer(&name, &wanted).await.unwrap();
            let held = db.peers().await.unwrap();
            assert_eq!(held.len(), 1);
            assert!(peer_is(&held[0], &wanted, &machine.ca_certificate), "what was put is what is held: {:?}", held[0]);
            assert_eq!(held[0].name, name);
        }

        // Documents: an id under the stream's name, one the database gives, a second under the same id.
        let binding = dbs[0].insert(&collection, json!({"_id": format!("{}.binding", hex(&origins[0])), "kind": KIND_BINDING, "binding": "00"})).await.unwrap();
        assert_eq!((binding["_origin"].as_str(), binding["_oseq"].as_u64()), (Some(hex(&origins[0]).as_str()), Some(1)));
        let record = dbs[0].insert(&collection, json!({"kind": "decision", "title": "Where the archives disagree", "body": "", "refs": [], "member": 0, "at_ms": 5})).await.unwrap();
        assert!(record["_id"].as_str().is_some_and(|id| id.starts_with(&format!("{}.", hex(&origins[0])))), "{record}");
        assert_eq!(record["_oseq"].as_u64(), Some(2));
        assert!(dbs[0].insert(&collection, json!({"_id": format!("{}.binding", hex(&origins[0])), "kind": KIND_BINDING})).await.unwrap_err().is("DOCUMENT_CONFLICT"));
        assert!(dbs[0].insert(&collection, json!({"_id": "elsewhere.1", "kind": "decision"})).await.is_err(), "an id under no stream of its own");
        dbs[1].insert(&collection, json!({"kind": "finding", "title": "The second archive", "at_ms": 9})).await.unwrap();

        // The two read each other: what one holds the other holds, and each says what the other tells.
        let heads = until("each holds both streams", || async {
            let (a, b) = (dbs[0].replica(&collection).await.ok()?, dbs[1].replica(&collection).await.ok()?);
            (a.streams.len() == 2 && a.streams == b.streams).then_some(a.streams)
        })
        .await;
        assert_eq!(heads.iter().map(|head| (head.origin, head.oseq)).collect::<Vec<_>>(), {
            let mut both = vec![(origins[0], 2), (origins[1], 1)];
            both.sort();
            both
        });
        let link = until("the second database's link to the first answers", || async {
            let (_, _, link) = dbs[1].peers().await.ok()?.into_iter().next()?.shares.remove(&collection)?;
            link.filter(|link| link.answers && link.streams == heads)
        })
        .await;
        assert_eq!((link.frozen.clone(), link.sealed.clone(), link.error.clone()), (None, None, None));

        // The service's own question of the records, a page at a time.
        let asked = |cursor: Option<String>| {
            let mut query = json!({"filter": {"kind": {"$nin": [KIND_BINDING, KIND_CHARTER, KIND_LOG]}}, "sort": [{"at_ms": "asc"}, {"_id": "asc"}], "limit": 1});
            if let Some(cursor) = cursor {
                query["cursor"] = json!(cursor);
            }
            query
        };
        let (page, meta) = dbs[1].query(&collection, asked(None)).await.unwrap();
        assert_eq!(page.iter().map(|document| document["title"].as_str().unwrap_or_default()).collect::<Vec<_>>(), ["Where the archives disagree"]);
        let next = meta["next_cursor"].as_str().expect("there is more").to_string();
        let (page, meta) = dbs[1].query(&collection, asked(Some(next))).await.unwrap();
        assert_eq!(page.iter().map(|document| document["title"].as_str().unwrap_or_default()).collect::<Vec<_>>(), ["The second archive"]);
        assert!(meta.get("next_cursor").is_none_or(Value::is_null), "no more: {meta}");
        let (bindings, _) = dbs[1].query(&collection, json!({"filter": {"kind": KIND_BINDING}, "limit": 1000})).await.unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["_origin"].as_str(), Some(hex(&origins[0]).as_str()), "a document says the stream it is in");

        // Frozen: no record of its own, and the other is told the label.
        dbs[0].freeze(&collection, "pause 1.7").await.unwrap();
        dbs[0].freeze(&collection, "pause 1.7").await.unwrap();
        let frozen = dbs[0].replica(&collection).await.unwrap();
        assert_eq!(frozen.frozen, Some(("pause 1.7".to_string(), heads.clone())));
        assert_eq!(frozen.tells(), heads.as_slice());
        assert!(dbs[0].insert(&collection, json!({"kind": "decision", "title": "Too late"})).await.unwrap_err().is("COLLECTION_FROZEN"));
        until("the second database is told that the first is frozen", || async {
            let (_, _, link) = dbs[1].peers().await.ok()?.into_iter().next()?.shares.remove(&collection)?;
            (link?.frozen.as_deref() == Some("pause 1.7")).then_some(())
        })
        .await;
        dbs[0].thaw(&collection).await.unwrap();
        dbs[0].thaw(&collection).await.unwrap();
        assert_eq!(dbs[0].replica(&collection).await.unwrap().frozen, None);

        // Sealed: at the first database's heads, with the protocol's statement; the second is told, and seals alike.
        for db in &dbs {
            db.freeze(&collection, "pause 1.9").await.unwrap();
        }
        let statement = LedgerStatement { epoch_id: vec![0xab; 16], declare: Some(embra_swarm::proto::Envelope { body: vec![1, 2, 3], signature: vec![4; 64] }), key: None };
        dbs[0].seal(&collection, &heads, &statement_json(&statement)).await.unwrap();
        dbs[0].seal(&collection, &heads, &statement_json(&statement)).await.unwrap();
        let sealed = dbs[0].replica(&collection).await.unwrap();
        let seal = sealed.sealed.clone().expect("it holds every change the seal names: sealed at once");
        assert_eq!((seal.heads.clone(), statement_of(&seal.statement), sealed.sealing.clone()), (heads.clone(), Some(statement.clone()), None));
        assert_eq!(seal.digest.len(), 64);
        assert!(dbs[0].insert(&collection, json!({"kind": "decision", "title": "After the end"})).await.unwrap_err().is("COLLECTION_SEALED"));
        assert!(dbs[0].thaw(&collection).await.unwrap_err().is("COLLECTION_SEALED"));
        assert!(dbs[0].seal(&collection, &heads[..1], &statement_json(&statement)).await.unwrap_err().is("COLLECTION_SEALED"), "another seal");
        let told = until("the second database is told the seal", || async {
            let (_, _, link) = dbs[1].peers().await.ok()?.into_iter().next()?.shares.remove(&collection)?;
            link?.sealed
        })
        .await;
        assert_eq!((told.heads.clone(), statement_of(&told.statement), told.digest.clone()), (heads.clone(), Some(statement.clone()), seal.digest.clone()));
        dbs[1].seal(&collection, &told.heads, &told.statement).await.unwrap();
        assert_eq!(dbs[1].replica(&collection).await.unwrap().sealed.map(|seal| seal.digest), Some(seal.digest), "one digest at both");

        // The list of the ledgers a machine fetched, as the keeper keeps
        // it: a machine that fetched none has no such list, and says so
        // with the code the keeper reads as "none".
        let every = || json!({"filter": {}, "limit": 1000});
        assert!(dbs[1].query(FETCHED, every()).await.unwrap_err().is("COLLECTION_NOT_FOUND"));
        dbs[1].make(FETCHED).await.unwrap();
        dbs[1].insert(FETCHED, json!({"collection": collection})).await.unwrap();
        let (listed, _) = dbs[1].query(FETCHED, every()).await.unwrap();
        assert_eq!(listed.iter().filter_map(|document| document.get("collection").and_then(Value::as_str)).collect::<Vec<_>>(), [collection.as_str()]);
        assert!(dbs[0].query(FETCHED, every()).await.unwrap_err().is("COLLECTION_NOT_FOUND"), "it is this database's own: no peer is served it");
        // One an earlier release enabled, with no largest document, is taken
        // as it is.
        dbs[0].call(reqwest::Method::POST, "/_collections", Some(&json!({"name": "earlier"}))).await.unwrap();
        dbs[0].call(reqwest::Method::PUT, "/earlier/replication", Some(&json!({"append_only": true, "admit": "all"}))).await.unwrap();
        dbs[0].make("earlier").await.unwrap();
        assert!(dbs[0].replica("earlier").await.unwrap().streams.is_empty());
        drop(programs);
    }
}
