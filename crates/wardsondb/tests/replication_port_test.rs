//! Replication between databases: each with its replication port and its
//! pullers, in one process.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;

use wardsondb::config::Config;
use wardsondb::engine::storage::{MemoryConfig, Storage};
use wardsondb::replication::change::JournalId;
use wardsondb::replication::listener::{Asked, page_or_wait};
use wardsondb::replication::peers::Identity;
use wardsondb::replication::{listener, puller};
use wardsondb::server::metrics::Metrics;
use wardsondb::server::{AppState, build_router};

const C: &str = "ledger";

/// A certificate and its key, as PEM.
struct Papers {
    certificate: String,
    key: String,
}

/// A certificate that is its own issuer.
fn self_signed() -> Papers {
    let made = rcgen::generate_simple_self_signed(vec!["replica.invalid".to_string()]).unwrap();
    Papers {
        certificate: made.cert.pem(),
        key: made.key_pair.serialize_pem(),
    }
}

/// An issuer of certificates.
struct Issuer {
    certificate: rcgen::Certificate,
    key: KeyPair,
}

impl Issuer {
    fn new() -> Issuer {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let certificate = params.self_signed(&key).unwrap();
        Issuer { certificate, key }
    }

    fn pem(&self) -> String {
        self.certificate.pem()
    }

    /// A certificate issued under this one, for the uses given.
    fn issue(&self, uses: Vec<ExtendedKeyUsagePurpose>) -> Papers {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["replica.invalid".to_string()]).unwrap();
        params.extended_key_usages = uses;
        let certificate = params
            .signed_by(&key, &self.certificate, &self.key)
            .unwrap();
        Papers {
            certificate: certificate.pem(),
            key: key.serialize_pem(),
        }
    }

    fn issue_for_both(&self) -> Papers {
        self.issue(vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ])
    }
}

/// A database with its API, its replication port and its pullers.
struct Replica {
    state: Arc<AppState>,
    api: String,
    port: SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _tmp: TempDir,
}

impl Drop for Replica {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn replica(engine: &str, papers: &Papers) -> Replica {
    replica_showing(engine, papers, papers).await
}

/// A database whose port shows one certificate and whose pullers show
/// another.
async fn replica_showing(engine: &str, port_papers: &Papers, puller_papers: &Papers) -> Replica {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_string_lossy().to_string();
    let config = Config::try_parse_from([
        "wardsondb",
        "--storage-engine",
        engine,
        "--data-dir",
        data_dir.as_str(),
        "--replication",
    ])
    .unwrap();
    let storage = Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
    storage.replication.set_on(true);
    let state = Arc::new(AppState {
        storage,
        config,
        started_at: Instant::now(),
        metrics: Arc::new(Metrics::new()),
        api_keys: Vec::new(),
    });
    let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", api_listener.local_addr().unwrap());
    let router = build_router(state.clone());
    let api_task = tokio::spawn(async move {
        axum::serve(api_listener, router).await.unwrap();
    });
    let identity_of = |papers: &Papers| {
        Arc::new(Identity::from_pem(papers.certificate.as_bytes(), papers.key.as_bytes()).unwrap())
    };
    let (identity, pullers_identity) = (identity_of(port_papers), identity_of(puller_papers));
    let port_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = port_listener.local_addr().unwrap();
    let port_task = listener::serve(state.clone(), &identity, port_listener).unwrap();
    let pullers = puller::spawn(state.clone(), pullers_identity);
    Replica {
        state,
        api,
        port,
        tasks: vec![api_task, port_task, pullers],
        _tmp: tmp,
    }
}

impl Replica {
    /// The collection, replicated.
    async fn with_collection(self, name: &str, body: Value) -> Replica {
        let client = Client::new();
        let made = client
            .post(format!("{}/_collections", self.api))
            .json(&json!({ "name": name }))
            .send()
            .await
            .unwrap();
        assert_eq!(made.status(), StatusCode::CREATED);
        let enabled = client
            .put(format!("{}/{name}/replication", self.api))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(enabled.status(), StatusCode::OK);
        self
    }

    /// Put a peer: known by `anchor`, reached at `other`'s port, served
    /// and read as `collections` says.
    async fn knows(&self, name: &str, anchor: &str, other: &Replica, collections: Value) -> Value {
        let answer = Client::new()
            .put(format!("{}/_replication/peers/{name}", self.api))
            .json(&json!({
                "anchor": anchor,
                "addresses": [other.port.to_string()],
                "collections": collections,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        answer.json::<Value>().await.unwrap()["data"].clone()
    }

    async fn forgets(&self, name: &str) {
        let answer = Client::new()
            .delete(format!("{}/_replication/peers/{name}", self.api))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
    }

    async fn get(&self, path: &str) -> Value {
        let answer = Client::new()
            .get(format!("{}{path}", self.api))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK, "{path}");
        answer.json::<Value>().await.unwrap()["data"].clone()
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let answer = Client::new()
            .post(format!("{}{path}", self.api))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status();
        (status, answer.json::<Value>().await.unwrap())
    }

    async fn insert(&self, collection: &str, doc: Value) -> Value {
        let (status, answer) = self.post(&format!("/{collection}/docs"), doc).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        answer["data"].clone()
    }

    /// Every document of the collection, by id.
    fn docs(&self, collection: &str) -> Vec<Value> {
        let mut docs = self.state.storage.scan_all_documents(collection).unwrap();
        docs.sort_by(|a, b| a["_id"].as_str().cmp(&b["_id"].as_str()));
        docs
    }

    /// What the reading of `peer`'s journal of `collection` met.
    async fn link(&self, peer: &str, collection: &str) -> Value {
        self.get(&format!("/_replication/peers/{peer}")).await["collections"][collection].clone()
    }
}

/// Look until `look` finds something: only the deadline ends the wait.
async fn until<T, F, Fut>(what: &str, mut look: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(found) = look().await {
            return found;
        }
        assert!(Instant::now() < deadline, "not within its time: {what}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// The error of a link's last try, unless it reads as a closed channel. A
/// handshake the server refused reads as its alert, or, where the server
/// closed the connection before the client read the alert (a loaded
/// machine), as a closed channel: a try that ends so is looked past, and
/// the refusal is read at a try that reads it.
fn past_a_closed_channel(error: &Value) -> Option<String> {
    error
        .as_str()
        .filter(|why| !why.contains("channel closed"))
        .map(str::to_string)
}

async fn until_equal(what: &str, one: &Replica, other: &Replica, collection: &str) {
    until(what, || async {
        let docs = one.docs(collection);
        (!docs.is_empty() && docs == other.docs(collection)).then_some(())
    })
    .await;
}

fn both() -> Value {
    json!({ C: { "serve": true, "pull": true } })
}

/// Two databases, each the other's peer, known by the certificate itself:
/// what is written at either is at both, on both engines and across them,
/// and each says how far it read the other and what the other holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_databases_that_are_each_others_peers_hold_the_same_documents() {
    for (engine_a, engine_b) in [
        ("fjall", "fjall"),
        ("rocksdb", "rocksdb"),
        ("fjall", "rocksdb"),
    ] {
        let (papers_a, papers_b) = (self_signed(), self_signed());
        let a = replica(engine_a, &papers_a)
            .await
            .with_collection(C, json!({}))
            .await;
        let b = replica(engine_b, &papers_b)
            .await
            .with_collection(C, json!({}))
            .await;
        let put = a.knows("b", &papers_b.certificate, &b, both()).await;
        assert_eq!(put["name"], "b");
        assert_eq!(put["anchor"].as_str().unwrap().len(), 64);
        b.knows("a", &papers_a.certificate, &a, both()).await;

        for n in 0..5 {
            a.insert(C, json!({"_id": format!("a{n}"), "n": n})).await;
            b.insert(C, json!({"_id": format!("b{n}"), "n": n})).await;
        }
        let client = Client::new();
        let patched = client
            .patch(format!("{}/{C}/docs/a1", a.api))
            .json(&json!({"n": "patched"}))
            .send()
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::OK);
        let deleted = client
            .delete(format!("{}/{C}/docs/b2", b.api))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        until("the two hold the same documents", || async {
            let docs = a.docs(C);
            (docs.len() == 9 && docs == b.docs(C) && docs[1]["n"] == "patched").then_some(())
        })
        .await;

        // Each says what it met at the other: its stream, how far its
        // journal is read, what it tells it holds.
        let origin_a = a.get(&format!("/{C}/replication")).await["origin"].clone();
        let link = until("b read a's journal to its end", || async {
            let link = b.link("a", C).await;
            (link["checkpoint"] == link["link"]["head"] && link["checkpoint"] != 0).then_some(link)
        })
        .await;
        assert_eq!(link["link"]["origin"], origin_a);
        assert_eq!(link["link"]["address"], a.port.to_string());
        assert_eq!(link["link"]["restarts"], 0);
        assert!(link["link"]["reached_at"].is_string() && link["link"].get("error").is_none());
        assert_eq!(
            (link["serve"].clone(), link["pull"].clone()),
            (json!(true), json!(true))
        );
        until("a tells b both streams' heads", || async {
            let streams = b.link("a", C).await["link"]["streams"].clone();
            let own = a.get(&format!("/{C}/replication")).await["streams"].clone();
            let told: Vec<(Value, Value)> = streams
                .as_array()?
                .iter()
                .map(|s| (s["origin"].clone(), s["oseq"].clone()))
                .collect();
            let held: Vec<(Value, Value)> = own
                .as_array()?
                .iter()
                .map(|s| (s["origin"].clone(), s["oseq"].clone()))
                .collect();
            (told.len() == 2 && told == held).then_some(())
        })
        .await;
        let overview = a.get("/_replication").await;
        assert_eq!(overview["listening"], a.port.to_string());
        assert_eq!(overview["peers"], json!(["b"]));
        assert_eq!(overview["certificate"]["port"].as_str().unwrap().len(), 64);
        assert_eq!(
            overview["certificate"]["port"],
            overview["certificate"]["pullers"]
        );
        assert_eq!(
            a.get("/_replication/peers").await["peers"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

/// A caller that shows no certificate a peer is known by is not let in. A
/// peer is served the collections it was given and no other, and is not
/// told which there are; a peer that is removed is served no more, over
/// the connection it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_is_served_what_it_was_given_and_a_stranger_nothing() {
    let (papers_a, papers_b, papers_c) = (self_signed(), self_signed(), self_signed());
    let a = replica("fjall", &papers_a)
        .await
        .with_collection(C, json!({}))
        .await
        .with_collection("other", json!({}))
        .await;
    // A collection that is there and not replicated.
    let made = Client::new()
        .post(format!("{}/_collections", a.api))
        .json(&json!({ "name": "private" }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), StatusCode::CREATED);
    let b = replica("rocksdb", &papers_b)
        .await
        .with_collection(C, json!({}))
        .await
        .with_collection("other", json!({}))
        .await
        .with_collection("private", json!({}))
        .await
        .with_collection("absent", json!({}))
        .await;
    let c = replica("fjall", &papers_c)
        .await
        .with_collection(C, json!({}))
        .await;
    a.insert(C, json!({"_id": "given"})).await;
    a.insert("other", json!({"_id": "kept"})).await;
    a.insert("private", json!({"_id": "never"})).await;

    // b is given the first collection alone: the second is named to it
    // and not served.
    a.knows(
        "b",
        &papers_b.certificate,
        &b,
        json!({ C: { "serve": true }, "other": { "pull": false } }),
    )
    .await;
    let everything = json!({
        C: { "pull": true }, "other": { "pull": true },
        "private": { "pull": true }, "absent": { "pull": true },
    });
    b.knows("a", &papers_a.certificate, &a, everything).await;
    until_equal("b holds what it was given", &a, &b, C).await;
    // One answer for a collection it was not given, one that is not
    // replicated and one that is not there.
    for collection in ["other", "private", "absent"] {
        let why = until("b is told it is not served", || async {
            b.link("a", collection).await["link"]["error"]
                .as_str()
                .map(str::to_string)
        })
        .await;
        assert_eq!(
            why, "the peer does not serve this database the collection",
            "{collection}"
        );
        assert!(b.docs(collection).is_empty());
    }

    // c is no peer of a: its handshake ends, and it holds nothing.
    c.knows(
        "a",
        &papers_a.certificate,
        &a,
        json!({ C: { "pull": true } }),
    )
    .await;
    let why = until("c is not let in", || async {
        past_a_closed_channel(&c.link("a", C).await["link"]["error"])
    })
    .await;
    assert!(why.contains("AccessDenied"), "{why}");
    assert!(c.docs(C).is_empty());
    assert!(c.link("a", C).await["link"].get("reached_at").is_none());
    // A peer that knows a by another certificate does not take a for it.
    let stranger = self_signed();
    c.knows(
        "a",
        &stranger.certificate,
        &a,
        json!({ C: { "pull": true } }),
    )
    .await;
    a.knows(
        "c",
        &papers_c.certificate,
        &c,
        json!({ C: { "serve": true } }),
    )
    .await;
    let why = until("c does not take a for the peer it knows", || async {
        c.link("a", C).await["link"]["error"]
            .as_str()
            .map(str::to_string)
    })
    .await;
    assert!(why.contains("certificate"), "{why}");
    assert!(c.docs(C).is_empty());

    // Given the second collection, b reads it: the connection it has is
    // asked again.
    a.knows(
        "b",
        &papers_b.certificate,
        &b,
        json!({ C: { "serve": true }, "other": { "serve": true } }),
    )
    .await;
    until_equal("b holds the second collection", &a, &b, "other").await;

    // Removed, it is served no more: not what is written next, over the
    // connection it has.
    let before = b.link("a", C).await["link"]["error_at"].clone();
    a.forgets("b").await;
    a.insert(C, json!({"_id": "after"})).await;
    let refused = |before: Value| {
        let b = &b;
        async move {
            until("b is refused", || async {
                let link = b.link("a", C).await["link"].clone();
                (link["error_at"] != before).then_some(link)
            })
            .await
        }
    };
    let mut last = refused(before).await;
    let why = last["error"].as_str().unwrap().to_string();
    assert!(
        why.contains("does not serve") || why.contains("AccessDenied"),
        "{why}"
    );
    // And at its next try it is not let in. A refused handshake reads as
    // the alert, or, where the connection was closed before the client read
    // the alert (a loaded machine), as a closed channel: a try that ends so
    // is looked past, and the refusal is read at a try that reads it.
    let why = loop {
        let why = last["error"].as_str().unwrap().to_string();
        if !why.contains("does not serve") && !why.contains("channel closed") {
            break why;
        }
        last = refused(last["error_at"].clone()).await;
    };
    assert!(why.contains("AccessDenied"), "{why}");
    assert_eq!(b.docs(C).len(), 1);
    assert_eq!(
        Client::new()
            .get(format!("{}/_replication/peers/b", a.api))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    // A peer that is served and not read is not dialled: nothing was met
    // at it, all this while.
    let served_only = a.link("c", C).await;
    assert_eq!(
        (served_only["serve"].clone(), served_only["pull"].clone()),
        (json!(true), json!(false))
    );
    assert!(served_only.get("link").is_none(), "{served_only}");
}

/// A peer known by a certificate is every database that shows one issued
/// under it, for the use it is shown for; one issued under another
/// certificate is not that peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_certificate_issued_under_the_anchor_is_the_peer() {
    let (issuer_a, issuer_b, another) = (Issuer::new(), Issuer::new(), Issuer::new());
    let a = replica("fjall", &issuer_a.issue_for_both())
        .await
        .with_collection(C, json!({}))
        .await;
    let b = replica("fjall", &issuer_b.issue_for_both())
        .await
        .with_collection(C, json!({}))
        .await;
    a.knows("b", &issuer_b.pem(), &b, both()).await;
    b.knows("a", &issuer_a.pem(), &a, both()).await;
    a.insert(C, json!({"_id": "one"})).await;
    b.insert(C, json!({"_id": "two"})).await;
    until("the two hold both documents", || async {
        (a.docs(C).len() == 2 && a.docs(C) == b.docs(C)).then_some(())
    })
    .await;

    // A peer known by the very certificate it shows, where that one was
    // issued by someone else: the issuer is not looked at.
    let (leaf_e, leaf_f) = (another.issue_for_both(), another.issue_for_both());
    let e = replica("fjall", &leaf_e)
        .await
        .with_collection(C, json!({}))
        .await;
    let f = replica("fjall", &leaf_f)
        .await
        .with_collection(C, json!({}))
        .await;
    e.knows("f", &leaf_f.certificate, &f, both()).await;
    f.knows("e", &leaf_e.certificate, &e, both()).await;
    e.insert(C, json!({"_id": "from e"})).await;
    until_equal("the two that know each other's very certificate", &e, &f, C).await;

    // A database whose certificate another issuer signed, under the
    // name of the first: neither its port nor its pulls are taken.
    let c = replica("fjall", &another.issue_for_both())
        .await
        .with_collection(C, json!({}))
        .await;
    c.knows("a", &issuer_a.pem(), &a, both()).await;
    let why = until("a does not let c in", || async {
        past_a_closed_channel(&c.link("a", C).await["link"]["error"])
    })
    .await;
    assert!(why.contains("AccessDenied"), "{why}");
    assert!(c.docs(C).is_empty());

    // A certificate that is for a port alone is not taken from a reader.
    let port_only = replica(
        "fjall",
        &issuer_b.issue(vec![ExtendedKeyUsagePurpose::ServerAuth]),
    )
    .await
    .with_collection(C, json!({}))
    .await;
    port_only.knows("a", &issuer_a.pem(), &a, both()).await;
    let why = until(
        "a does not take a port's certificate from a reader",
        || async { past_a_closed_channel(&port_only.link("a", C).await["link"]["error"]) },
    )
    .await;
    assert!(why.contains("AccessDenied"), "{why}");
    assert!(port_only.docs(C).is_empty());
    // And one that is for a reader alone is not taken from a port.
    let reader_only = replica(
        "fjall",
        &issuer_b.issue(vec![ExtendedKeyUsagePurpose::ClientAuth]),
    )
    .await
    .with_collection(C, json!({}))
    .await;
    let d = replica("fjall", &issuer_a.issue_for_both())
        .await
        .with_collection(C, json!({}))
        .await;
    reader_only.knows("d", &issuer_a.pem(), &d, both()).await;
    d.knows("r", &issuer_b.pem(), &reader_only, both()).await;
    reader_only
        .insert(C, json!({"_id": "from the reader"}))
        .await;
    let why = until(
        "d does not take a reader's certificate from a port",
        || async {
            d.link("r", C).await["link"]["error"]
                .as_str()
                .map(str::to_string)
        },
    )
    .await;
    assert!(why.contains("certificate"), "{why}");
    assert!(d.docs(C).is_empty());
    // As a reader it is taken.
    d.insert(C, json!({"_id": "from d"})).await;
    until("the reader reads d", || async {
        reader_only
            .docs(C)
            .iter()
            .any(|doc| doc["_id"] == "from d")
            .then_some(())
    })
    .await;
}

/// A database whose port shows a certificate for a port alone and whose
/// pullers show one for a reader alone, both issued under the certificate
/// it is known by: each is taken for what it is shown for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_port_and_its_pullers_show_certificates_of_their_own() {
    use ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
    let (issuer_a, issuer_b) = (Issuer::new(), Issuer::new());
    let a = replica_showing(
        "fjall",
        &issuer_a.issue(vec![ServerAuth]),
        &issuer_a.issue(vec![ClientAuth]),
    )
    .await
    .with_collection(C, json!({}))
    .await;
    let b = replica_showing(
        "rocksdb",
        &issuer_b.issue(vec![ServerAuth]),
        &issuer_b.issue(vec![ClientAuth]),
    )
    .await
    .with_collection(C, json!({}))
    .await;
    a.knows("b", &issuer_b.pem(), &b, both()).await;
    b.knows("a", &issuer_a.pem(), &a, both()).await;
    a.insert(C, json!({"_id": "one"})).await;
    b.insert(C, json!({"_id": "two"})).await;
    until("the two hold both documents", || async {
        (a.docs(C).len() == 2 && a.docs(C) == b.docs(C)).then_some(())
    })
    .await;
    let shown = a.get("/_replication").await["certificate"].clone();
    assert_eq!(shown["port"].as_str().unwrap().len(), 64);
    assert_eq!(shown["pullers"].as_str().unwrap().len(), 64);
    assert_ne!(shown["port"], shown["pullers"]);
}

/// A reader that waits is answered when the journal moves, and when the
/// collection's state changes: before its wait ends. A reader that is of
/// another journal is not held back at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_that_waits_is_answered_when_the_journal_moves_or_the_state_changes() {
    let a = replica("fjall", &self_signed())
        .await
        .with_collection(C, json!({}))
        .await;
    let within = Duration::from_secs(15);
    let asks = |after: u64, wait: u64, journal_id: Option<JournalId>| Asked {
        after,
        limit: 10,
        wait: Duration::from_secs(wait),
        journal_id,
    };
    // Without a wait the answer is what there is.
    let page = page_or_wait(&a.state, C, asks(0, 0, None)).await.unwrap();
    assert!(page.changes.is_empty());
    let own = page.journal_id;

    let state = a.state.clone();
    let asked = asks(0, 30, Some(own));
    let waiting = tokio::spawn(async move { page_or_wait(&state, C, asked).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "it waits while nothing moves");
    a.insert(C, json!({"_id": "one"})).await;
    let page = tokio::time::timeout(within, waiting)
        .await
        .expect("answered before its wait ended")
        .unwrap();
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.head, 1);

    // The collection's state: a freeze answers a reader that has
    // everything.
    let state = a.state.clone();
    let asked = asks(1, 30, None);
    let waiting = tokio::spawn(async move { page_or_wait(&state, C, asked).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    let (status, _) = a
        .post(
            &format!("/{C}/replication/freeze"),
            json!({"label": "pause 7"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let page = tokio::time::timeout(within, waiting)
        .await
        .expect("answered before its wait ended")
        .unwrap();
    assert!(page.changes.is_empty());
    assert_eq!(page.frozen.as_deref(), Some("pause 7"));

    // A page that holds changes is not held back; nor is a reader that
    // names a place past the journal's end, or another journal's id.
    for (asked, changes) in [
        (asks(0, 30, None), 1),
        (asks(2, 30, None), 0),
        (asks(1, 30, Some(JournalId([3; 16]))), 0),
    ] {
        let page = tokio::time::timeout(within, page_or_wait(&a.state, C, asked))
            .await
            .expect("answered at once")
            .unwrap();
        assert_eq!(page.changes.len(), changes);
        assert_eq!(page.journal_id, own);
    }
    // The API's own route waits the same way.
    let answer = a
        .get(&format!("/{C}/replication/changes?after=0&wait=30"))
        .await;
    assert_eq!(answer["changes"].as_array().unwrap().len(), 1);
    assert_eq!(answer["frozen"], "pause 7");
    let other = "03".repeat(16);
    let answer = tokio::time::timeout(
        within,
        a.get(&format!(
            "/{C}/replication/changes?after=1&wait=30&journal_id={other}"
        )),
    )
    .await
    .expect("answered at once");
    assert!(answer["changes"].as_array().unwrap().is_empty());
}

/// A database that was given a new stream has a new journal: its reader
/// reads it from the start, takes what it held as the same, and goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_journal_with_another_id_is_read_from_its_start() {
    let (papers_a, papers_b) = (self_signed(), self_signed());
    let a = replica("rocksdb", &papers_a)
        .await
        .with_collection(C, json!({}))
        .await;
    let b = replica("fjall", &papers_b)
        .await
        .with_collection(C, json!({}))
        .await;
    a.knows(
        "b",
        &papers_b.certificate,
        &b,
        json!({ C: { "serve": true } }),
    )
    .await;
    b.knows(
        "a",
        &papers_a.certificate,
        &a,
        json!({ C: { "pull": true } }),
    )
    .await;
    for n in 0..3 {
        a.insert(C, json!({"_id": format!("k{n}")})).await;
    }
    until_equal("b holds the three", &a, &b, C).await;
    until("b read to the journal's end", || async {
        (b.link("a", C).await["checkpoint"] == 3).then_some(())
    })
    .await;
    let journal = b.get(&format!("/{C}/replication")).await["journal"].clone();

    let (status, rotated) = a.post(&format!("/{C}/replication/rotate"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    a.insert(C, json!({"_id": "after"})).await;
    until_equal("b holds what came after", &a, &b, C).await;
    let link = until("b read the new journal to its end", || async {
        let link = b.link("a", C).await;
        (link["checkpoint"] == 4).then_some(link)
    })
    .await;
    assert_eq!(link["link"]["restarts"], 1);
    assert_eq!(link["link"]["journal_id"], rotated["data"]["journal_id"]);
    assert_eq!(link["link"]["origin"], rotated["data"]["origin"]);
    // What it held it took as the same: its journal grew by the one
    // change that is new.
    assert_eq!(
        b.get(&format!("/{C}/replication")).await["journal"].as_u64(),
        journal.as_u64().map(|journal| journal + 1)
    );
}

/// A database that is another one under the same certificate, with a
/// journal of its own: its reader reads it from the start, by the
/// journal's id, and by its end where the reader was told no id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_database_under_the_same_certificate_is_read_from_its_start() {
    let (papers_a, papers_b, papers_c) = (self_signed(), self_signed(), self_signed());
    let a = replica("fjall", &papers_a)
        .await
        .with_collection(C, json!({}))
        .await;
    let b = replica("rocksdb", &papers_b)
        .await
        .with_collection(C, json!({}))
        .await;
    let c = replica("fjall", &papers_c)
        .await
        .with_collection(C, json!({}))
        .await;
    let serve = json!({ C: { "serve": true } });
    let pull = json!({ C: { "pull": true } });
    a.knows("b", &papers_b.certificate, &b, serve.clone()).await;
    b.knows("a", &papers_a.certificate, &a, pull.clone()).await;
    for n in 0..5 {
        a.insert(C, json!({"_id": format!("k{n}")})).await;
    }
    until_equal("b holds the five", &a, &b, C).await;
    until("b read to the journal's end", || async {
        (b.link("a", C).await["checkpoint"] == 5).then_some(())
    })
    .await;
    // The third holds the same five, handed to it under the first's name
    // with no journal's id: the peer is there, and not read yet.
    c.knows("a", &papers_a.certificate, &a, json!({ C: {} }))
        .await;
    let page = a.get(&format!("/{C}/replication/changes")).await;
    let (status, applied) = c
        .post(
            &format!("/{C}/replication/apply"),
            json!({"source": "a", "changes": page["changes"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(c.link("a", C).await["checkpoint"], 5);
    let pulls = c.get(&format!("/{C}/replication")).await["pulls"].clone();
    assert!(pulls[0].get("journal_id").is_none(), "{pulls}");

    // Another database shows the first's certificate: its journal is its
    // own, and shorter.
    let a2 = replica("fjall", &papers_a)
        .await
        .with_collection(C, json!({}))
        .await;
    a2.knows("b", &papers_b.certificate, &b, serve.clone())
        .await;
    a2.knows("c", &papers_c.certificate, &c, serve).await;
    for n in 0..3 {
        a2.insert(C, json!({"_id": format!("z{n}")})).await;
    }
    b.knows("a", &papers_a.certificate, &a2, pull.clone()).await;
    c.knows("a", &papers_a.certificate, &a2, pull).await;
    for reader in [&b, &c] {
        until("the reader holds what the other database wrote", || async {
            (reader.docs(C).len() == 8).then_some(())
        })
        .await;
        let link = until("the reader read the other journal to its end", || async {
            let link = reader.link("a", C).await;
            (link["checkpoint"] == 3).then_some(link)
        })
        .await;
        assert_eq!(link["link"]["restarts"], 1);
    }
}

/// Three databases: two freeze and are sealed at what they hold, while
/// the third is away and writes on. Back, it is told the seal by a peer
/// that sealed, takes the seal's changes and no other, and seals: the
/// three hold the same documents under one digest, and what the third
/// wrote meanwhile is set aside.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seal_reaches_a_database_that_was_away() {
    let papers = [self_signed(), self_signed(), self_signed()];
    let mut replicas = Vec::new();
    for (engine, papers) in ["fjall", "rocksdb", "fjall"].iter().zip(&papers) {
        replicas.push(
            replica(engine, papers)
                .await
                .with_collection(C, json!({"append_only": true}))
                .await,
        );
    }
    let names = ["a", "b", "c"];
    let connect = |one: usize, other: usize| {
        let (replicas, papers) = (&replicas, &papers);
        async move {
            replicas[one]
                .knows(
                    names[other],
                    &papers[other].certificate,
                    &replicas[other],
                    both(),
                )
                .await;
        }
    };
    for (one, other) in [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)] {
        connect(one, other).await;
    }
    let (a, b, c) = (&replicas[0], &replicas[1], &replicas[2]);
    for replica in [a, b, c] {
        replica.insert(C, json!({"kind": "record"})).await;
    }
    until("the three hold the three records", || async {
        (a.docs(C).len() == 3 && a.docs(C) == b.docs(C) && a.docs(C) == c.docs(C)).then_some(())
    })
    .await;

    // The third is away: it reaches no one and no one reaches it.
    for (one, other) in [(0, 2), (1, 2), (2, 0), (2, 1)] {
        replicas[one].forgets(names[other]).await;
    }
    a.insert(C, json!({"kind": "record", "n": "while c was away"}))
        .await;
    c.insert(C, json!({"kind": "record", "n": "c's own, meanwhile"}))
        .await;
    until("b holds what a wrote", || async {
        (b.docs(C) == a.docs(C)).then_some(())
    })
    .await;

    // The two freeze; the first holds what the second tells it holds, and
    // seals at what is on its disk.
    for replica in [a, b] {
        let (status, _) = replica
            .post(
                &format!("/{C}/replication/freeze"),
                json!({"label": "close 1"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, refused) = a
        .post(&format!("/{C}/docs"), json!({"kind": "record"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["error"]["code"], "COLLECTION_FROZEN");
    let own = a.get(&format!("/{C}/replication")).await;
    until(
        "a sees b frozen under the same label, with nothing a lacks",
        || async {
            let link = a.link("b", C).await["link"].clone();
            let told = link["streams"].as_array()?.clone();
            let held = own["streams"].as_array()?;
            let covered = told.iter().all(|stream| {
                held.iter().any(|mine| {
                    mine["origin"] == stream["origin"]
                        && mine["oseq"].as_u64() >= stream["oseq"].as_u64()
                })
            });
            (link["frozen"] == "close 1" && covered && !told.is_empty()).then_some(())
        },
    )
    .await;
    let heads: serde_json::Map<String, Value> = own["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stream| {
            (
                stream["origin"].as_str().unwrap().to_string(),
                json!({"oseq": stream["oseq"], "hash": stream["hash"]}),
            )
        })
        .collect();
    let seal = json!({"heads": heads, "statement": {"closed_by": "a", "close": 1}});
    let (status, sealed_a) = a
        .post(&format!("/{C}/replication/seal"), seal.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{sealed_a}");
    let digest = sealed_a["data"]["sealed"]["digest"].clone();
    assert!(digest.is_string());
    // The second is told the seal by the first, and seals with it.
    let told = until("b is told the seal", || async {
        let sealed = b.link("a", C).await["link"]["sealed"].clone();
        sealed.is_object().then_some(sealed)
    })
    .await;
    assert_eq!(told["digest"], digest);
    let (status, sealed_b) = b
        .post(
            &format!("/{C}/replication/seal"),
            json!({"heads": told["heads"], "statement": told["statement"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sealed_b["data"]["sealed"]["digest"], digest);

    // The third comes back to the second alone: the first stays away from
    // it.
    connect(1, 2).await;
    connect(2, 1).await;
    let told = until("c is told the seal by b", || async {
        let sealed = c.link("b", C).await["link"]["sealed"].clone();
        sealed.is_object().then_some(sealed)
    })
    .await;
    let (status, waiting) = c
        .post(
            &format!("/{C}/replication/seal"),
            json!({"heads": told["heads"], "statement": told["statement"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{waiting}");
    let sealed_c = until("c seals when it holds the seal's changes", || async {
        let status = c.get(&format!("/{C}/replication")).await;
        status["sealed"].is_object().then_some(status)
    })
    .await;
    assert_eq!(sealed_c["sealed"]["digest"], digest);
    assert_eq!(sealed_c["discarded"], 1);
    assert_eq!(c.docs(C), a.docs(C));
    assert_eq!(b.docs(C), a.docs(C));
    assert_eq!(a.docs(C).len(), 4);
    let aside = c.get(&format!("/{C}/replication/discarded")).await;
    assert_eq!(
        aside["discarded"][0]["change"]["doc"]["n"],
        "c's own, meanwhile"
    );
    for replica in [a, b] {
        assert_eq!(
            replica.get(&format!("/{C}/replication")).await["discarded"],
            0
        );
    }
    // Nothing more is written to it, at any of them.
    for replica in [a, b, c] {
        let (status, refused) = replica
            .post(&format!("/{C}/docs"), json!({"kind": "record"}))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"]["code"], "COLLECTION_SEALED");
    }
}
