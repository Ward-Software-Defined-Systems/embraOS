//! Replication between two databases as they are run: the database's own
//! program twice, each with its replication port, each the other's peer.
//!
//! One run for each pair of engines. The two sync; one is killed and the
//! other goes on inserting, updating and deleting; the one that comes
//! back is killed again in the middle of catching up and started once
//! more; the whole journal is then handed to it twice over. At the end
//! the two hold the same documents, nothing that was deleted is back, a
//! collection that was not given is not served, and one key that was
//! changed at both while they were apart is reported at each and kept as
//! each had it.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;

const C: &str = "ledger";
/// How many documents the one that stays writes while the other is away:
/// more than a dozen pages of its journal.
const AWAY: usize = 12_000;

struct Instance {
    name: &'static str,
    engine: &'static str,
    child: Option<Child>,
    api: String,
    api_port: u16,
    port: u16,
    /// The key of its API: another instance's is another one, so what
    /// answers to this one is this instance, whoever took its port.
    key: String,
    /// The certificate its peers know it by.
    anchor: String,
    /// What its replication port shows, and what its pullers show: the
    /// same, or one for each use issued under the anchor.
    port_papers: (String, String),
    reader_papers: (String, String),
    dir: TempDir,
}

/// A certificate and its key, as PEM, issued under `issuer` for one use.
fn issued(
    issuer: &rcgen::Certificate,
    issuer_key: &rcgen::KeyPair,
    usage: rcgen::ExtendedKeyUsagePurpose,
) -> (String, String) {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(vec!["replica.invalid".to_string()]).unwrap();
    params.extended_key_usages = vec![usage];
    let certificate = params.signed_by(&key, issuer, issuer_key).unwrap();
    (certificate.pem(), key.serialize_pem())
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn until<T, F, Fut>(what: &str, mut look: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if let Some(found) = look().await {
            return found;
        }
        assert!(Instant::now() < deadline, "not within its time: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

impl Instance {
    /// The port's certificate and key, and the pullers'.
    fn files(&self) -> [PathBuf; 4] {
        ["port.pem", "port.key", "reader.pem", "reader.key"].map(|name| self.dir.path().join(name))
    }

    /// Start the program on this instance's directory and ports: `false`
    /// when it ended before it answered.
    async fn spawn(&mut self) -> bool {
        let [certificate, key, reader_certificate, reader_key] = self.files();
        // The pullers' own certificate is named where it is another one.
        let mut readers = Vec::new();
        if self.reader_papers != self.port_papers {
            readers = vec![
                "--replication-client-cert".into(),
                reader_certificate.into_os_string(),
                "--replication-client-key".into(),
                reader_key.into_os_string(),
            ];
        }
        let child = Command::new(env!("CARGO_BIN_EXE_wardsondb"))
            .args(["--bind", "127.0.0.1", "--storage-engine", self.engine])
            .args(["--port", &self.api_port.to_string()])
            .args(["--replication", "--replication-bind", "127.0.0.1"])
            .args(["--replication-port", &self.port.to_string()])
            .arg("--replication-cert")
            .arg(&certificate)
            .arg("--replication-key")
            .arg(&key)
            .args(&readers)
            .args(["--api-key", &self.key])
            .arg("--no-bitmap")
            .arg("--data-dir")
            .arg(self.dir.path().join("data"))
            .arg("--log-file")
            .arg(self.dir.path().join("wardsondb.log"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let client = Client::new();
        for _ in 0..600 {
            let asked = client
                .get(format!("{}/_collections", self.api))
                .header("x-api-key", &self.key)
                .send()
                .await;
            if asked.is_ok_and(|answer| answer.status().is_success()) {
                return true;
            }
            let ended = self
                .child
                .as_mut()
                .is_some_and(|child| child.try_wait().unwrap().is_some());
            if ended {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// A new instance, on ports of its own: started again on others when
    /// something took one meanwhile.
    ///
    /// `issued`: the instance is known by an issuer's certificate, its
    /// port shows one issued for a port alone, and its pullers one issued
    /// for a reader alone. Otherwise it is known by the one certificate it
    /// shows for both.
    async fn start(name: &'static str, engine: &'static str, issued_under: bool) -> Instance {
        let (anchor, port_papers, reader_papers) = if issued_under {
            use rcgen::{BasicConstraints, ExtendedKeyUsagePurpose, IsCa, KeyUsagePurpose};
            let issuer_key = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![
                KeyUsagePurpose::KeyCertSign,
                KeyUsagePurpose::DigitalSignature,
            ];
            let issuer = params.self_signed(&issuer_key).unwrap();
            (
                issuer.pem(),
                issued(&issuer, &issuer_key, ExtendedKeyUsagePurpose::ServerAuth),
                issued(&issuer, &issuer_key, ExtendedKeyUsagePurpose::ClientAuth),
            )
        } else {
            let made =
                rcgen::generate_simple_self_signed(vec!["replica.invalid".to_string()]).unwrap();
            let papers = (made.cert.pem(), made.key_pair.serialize_pem());
            (papers.0.clone(), papers.clone(), papers)
        };
        let mut instance = Instance {
            name,
            engine,
            child: None,
            api: String::new(),
            api_port: 0,
            port: 0,
            key: uuid::Uuid::now_v7().simple().to_string(),
            anchor,
            port_papers,
            reader_papers,
            dir: TempDir::new().unwrap(),
        };
        let papers = [
            &instance.port_papers.0,
            &instance.port_papers.1,
            &instance.reader_papers.0,
            &instance.reader_papers.1,
        ];
        for (file, text) in instance.files().iter().zip(papers) {
            std::fs::write(file, text).unwrap();
        }
        for _ in 0..5 {
            instance.api_port = free_port();
            instance.port = free_port();
            instance.api = format!("http://127.0.0.1:{}", instance.api_port);
            if instance.spawn().await {
                return instance;
            }
            instance.kill();
        }
        panic!("the program did not come up on ports of its own");
    }

    /// End the process between two instructions: no shutdown.
    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    async fn restart(&mut self) {
        assert!(self.child.is_none());
        assert!(
            self.spawn().await,
            "{} did not come up again on its ports",
            self.name
        );
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let request = request.header("x-api-key", &self.key);
        let answer = request.send().await.unwrap();
        let status = answer.status();
        (status, answer.json::<Value>().await.unwrap())
    }

    async fn get(&self, path: &str) -> Value {
        let (status, answer) = self
            .send(Client::new().get(format!("{}{path}", self.api)))
            .await;
        assert_eq!(status, StatusCode::OK, "{} {path}: {answer}", self.name);
        answer["data"].clone()
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(
            Client::new()
                .post(format!("{}{path}", self.api))
                .json(&body),
        )
        .await
    }

    async fn replicated(&self, collection: &str) {
        let (status, _) = self
            .post("/_collections", json!({ "name": collection }))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, answer) = self
            .send(Client::new().put(format!("{}/{collection}/replication", self.api)))
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    async fn knows(&self, other: &Instance, collections: Value) {
        let body = json!({
            "anchor": other.anchor,
            "addresses": [format!("127.0.0.1:{}", other.port)],
            "collections": collections,
        });
        let (status, answer) = self
            .send(
                Client::new()
                    .put(format!("{}/_replication/peers/{}", self.api, other.name))
                    .json(&body),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    async fn forgets(&self, other: &Instance) {
        let (status, _) = self
            .send(Client::new().delete(format!("{}/_replication/peers/{}", self.api, other.name)))
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Every document of the collection, by id.
    async fn docs(&self, collection: &str) -> Vec<Value> {
        let (status, answer) = self
            .post(&format!("/{collection}/query"), json!({ "limit": 100_000 }))
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let mut docs = answer["data"].as_array().unwrap().clone();
        docs.sort_by(|a, b| a["_id"].as_str().cmp(&b["_id"].as_str()));
        docs
    }

    async fn status(&self) -> Value {
        self.get(&format!("/{C}/replication")).await
    }

    async fn is_there(&self, id: &str) -> bool {
        let answer = Client::new()
            .get(format!("{}/{C}/docs/{id}", self.api))
            .header("x-api-key", &self.key)
            .send()
            .await
            .unwrap();
        match answer.status() {
            StatusCode::OK => true,
            StatusCode::NOT_FOUND => false,
            other => panic!("{other}"),
        }
    }

    /// The whole journal, a page at a time.
    async fn journal(&self) -> Vec<Value> {
        let mut pages = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .get(&format!(
                    "/{C}/replication/changes?after={after}&limit=1000"
                ))
                .await;
            let changes = page["changes"].as_array().unwrap().clone();
            let Some(last) = changes.last() else {
                return pages;
            };
            after = last["lseq"].as_u64().unwrap();
            pages.push(Value::Array(changes));
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn until_equal(what: &str, one: &Instance, other: &Instance) -> Vec<Value> {
    until(what, || async {
        let docs = one.docs(C).await;
        (docs == other.docs(C).await).then_some(docs)
    })
    .await
}

/// A caller of a replication port that shows `certificate`: what the port
/// answers for a path, or that the handshake ended.
async fn asks(port: u16, shown: Option<(&str, &str)>, path: &str) -> Result<StatusCode, String> {
    let mut client = Client::builder()
        .use_rustls_tls()
        .danger_accept_invalid_certs(true);
    if let Some((certificate, key)) = shown {
        let pem = format!("{certificate}{key}");
        client = client.identity(reqwest::Identity::from_pem(pem.as_bytes()).unwrap());
    }
    client
        .build()
        .unwrap()
        .get(format!("https://127.0.0.1:{port}{path}"))
        .send()
        .await
        .map(|answer| answer.status())
        .map_err(|e| format!("{e:?}"))
}

async fn two_instances(engine_a: &'static str, engine_b: &'static str, issued_under: bool) {
    let a = Instance::start("a", engine_a, issued_under).await;
    let mut b = Instance::start("b", engine_b, issued_under).await;
    let both = json!({ C: { "serve": true, "pull": true } });
    for instance in [&a, &b] {
        instance.replicated(C).await;
    }
    a.knows(&b, both.clone()).await;
    b.knows(&a, both.clone()).await;

    // Sync: what each writes is at both.
    for n in 0..10 {
        for instance in [&a, &b] {
            let id = format!("{}{n}", instance.name);
            let (status, _) = instance
                .post(&format!("/{C}/docs"), json!({"_id": id, "n": n}))
                .await;
            assert_eq!(status, StatusCode::CREATED);
        }
    }
    let synced = until_equal("the two hold what each wrote", &a, &b).await;
    assert_eq!(synced.len(), 20);
    until("each read the other's journal to its end", || async {
        let (at_a, at_b) = (a.status().await, b.status().await);
        (at_a["journal"] == 20 && at_b["journal"] == 20).then_some(())
    })
    .await;

    // Disconnect: the second is gone between two instructions.
    b.kill();
    // The first goes on: it inserts, updates and deletes.
    let documents: Vec<Value> = (0..AWAY)
        .map(|n| json!({"_id": format!("w{n:05}"), "group": n % 10, "n": n}))
        .collect();
    for chunk in documents.chunks(6_000) {
        let (status, answer) = a
            .post(&format!("/{C}/docs/_bulk"), json!({ "documents": chunk }))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        assert_eq!(answer["data"]["inserted"], chunk.len());
    }
    let (status, updated) = a
        .post(
            &format!("/{C}/docs/_update_by_query"),
            json!({"filter": {"group": 3}, "update": {"$set": {"seen": true}}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, deleted) = a
        .post(
            &format!("/{C}/docs/_delete_by_query"),
            json!({"filter": {"group": 7}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    for id in ["a3", "b4"] {
        let (status, _) = a
            .send(Client::new().delete(format!("{}/{C}/docs/{id}", a.api)))
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let whole = a.status().await["journal"].as_u64().unwrap();
    assert_eq!(whole as usize, 20 + AWAY + AWAY / 10 + AWAY / 10 + 2);

    // The second comes back, and is killed in the middle of catching up.
    b.restart().await;
    let part = until("the second is part of the way", || async {
        let journal = b.status().await["journal"].as_u64().unwrap();
        (journal > 20).then_some(journal)
    })
    .await;
    b.kill();
    assert!(
        part < whole,
        "the catch-up ended before it was interrupted: nothing was shown of an interruption"
    );
    // Started once more, it goes on from where it was.
    b.restart().await;
    let after_restart = b.status().await["journal"].as_u64().unwrap();
    assert!(
        (part..whole).contains(&after_restart) || after_restart == whole,
        "{after_restart}: what it took before it was killed is there"
    );
    until("the second read the first's journal to its end", || async {
        (b.status().await["journal"] == whole).then_some(())
    })
    .await;
    let caught_up = until_equal("the second holds what the first holds", &a, &b).await;
    assert_eq!(caught_up.len(), 20 + AWAY - AWAY / 10 - 2);
    assert_eq!(b.status().await["journal"], whole, "each change once");

    // Replay: the whole journal of the first, handed to the second twice.
    let pages = a.journal().await;
    assert!(pages.len() >= 12);
    for round in 0..2 {
        for page in &pages {
            let (status, applied) = b
                .post(
                    &format!("/{C}/replication/apply"),
                    json!({ "changes": page }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{applied}");
            let outcomes = applied["data"]["outcomes"].as_array().unwrap();
            assert!(
                outcomes.len() == page.as_array().unwrap().len()
                    && outcomes.iter().all(|outcome| outcome == "same"),
                "round {round}: a change that was held was taken again"
            );
        }
    }
    assert_eq!(b.status().await["journal"], whole);
    // Equal contents, and nothing that was deleted is back.
    assert_eq!(b.docs(C).await, caught_up);
    assert_eq!(a.docs(C).await, caught_up);
    for id in ["a3", "b4", "w00007", "w11997"] {
        assert!(
            !a.is_there(id).await && !b.is_there(id).await,
            "{id} is back"
        );
    }
    assert!(b.is_there("w00003").await);
    assert_eq!(
        caught_up.iter().filter(|doc| doc["seen"] == true).count(),
        AWAY / 10
    );
    for instance in [&a, &b] {
        assert_eq!(instance.status().await["conflicts"], 0);
    }

    // A collection that was not given is not served: one the first
    // replicates and did not give, and one it does not replicate.
    a.replicated("unshared").await;
    let (status, _) = a.post("/_collections", json!({ "name": "plain" })).await;
    assert_eq!(status, StatusCode::CREATED);
    for collection in ["unshared", "plain"] {
        let (status, _) = a
            .post(&format!("/{collection}/docs"), json!({"_id": "kept here"}))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        b.replicated(collection).await;
    }
    b.knows(
        &a,
        json!({
            C: { "serve": true, "pull": true },
            "unshared": { "pull": true },
            "plain": { "pull": true },
        }),
    )
    .await;
    for collection in ["unshared", "plain"] {
        let why = until("the second is told it is not served", || async {
            b.get("/_replication/peers/a").await["collections"][collection]["link"]["error"]
                .as_str()
                .map(str::to_string)
        })
        .await;
        assert_eq!(why, "the peer does not serve this database the collection");
        assert!(b.docs(collection).await.is_empty());
    }
    // The port itself: the peer is answered for what it was given and
    // for nothing else, and a caller that is no peer is not let in.
    let peer = Some((b.reader_papers.0.as_str(), b.reader_papers.1.as_str()));
    assert_eq!(
        asks(a.port, peer, &format!("/v1/{C}/changes?after={whole}")).await,
        Ok(StatusCode::OK)
    );
    for path in [
        "/v1/unshared/changes",
        "/v1/plain/changes",
        "/v1/absent/changes",
        "/_health",
        "/ledger/docs/a1",
        "/v1/ledger/replication",
    ] {
        assert_eq!(
            asks(a.port, peer, path).await,
            Ok(StatusCode::NOT_FOUND),
            "{path}"
        );
    }
    let stranger = rcgen::generate_simple_self_signed(vec!["replica.invalid".to_string()]).unwrap();
    let (certificate, key) = (stranger.cert.pem(), stranger.key_pair.serialize_pem());
    for shown in [None, Some((certificate.as_str(), key.as_str()))] {
        let refused = asks(a.port, shown, &format!("/v1/{C}/changes")).await;
        assert!(refused.is_err(), "{refused:?}");
    }

    // One key that is changed at both while they are apart: each reports
    // it, and each keeps what it had. A caller that was the peer and has a
    // session of its own with the port is not let in while it is none:
    // no session is taken up again.
    let was_peer = Client::builder()
        .use_rustls_tls()
        .danger_accept_invalid_certs(true)
        .pool_max_idle_per_host(0)
        .identity(
            reqwest::Identity::from_pem(
                format!("{}{}", b.reader_papers.0, b.reader_papers.1).as_bytes(),
            )
            .unwrap(),
        )
        .build()
        .unwrap();
    let journal = format!("https://127.0.0.1:{}/v1/{C}/changes?after={whole}", a.port);
    let answered = was_peer.get(&journal).send().await.unwrap();
    assert_eq!(answered.status(), StatusCode::OK);
    drop(answered);
    a.forgets(&b).await;
    b.forgets(&a).await;
    let refused = was_peer.get(&journal).send().await;
    assert!(
        refused.is_err(),
        "{:?}",
        refused.map(|answer| answer.status())
    );
    for instance in [&a, &b] {
        let (status, answer) = instance
            .send(
                Client::new()
                    .patch(format!("{}/{C}/docs/a7", instance.api))
                    .json(&json!({"said_by": instance.name})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    let (status, _) = a.post(&format!("/{C}/docs"), json!({"_id": "after"})).await;
    assert_eq!(status, StatusCode::CREATED);
    a.knows(&b, both.clone()).await;
    b.knows(&a, both).await;
    for instance in [&a, &b] {
        until("the key that diverged is reported", || async {
            (instance.status().await["conflicts"] == 1).then_some(())
        })
        .await;
        let conflicts = instance.get(&format!("/{C}/replication/conflicts")).await;
        let conflicts = conflicts["conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0]["id"], "a7");
        assert_eq!(conflicts[0]["why"], "version");
        assert_eq!(
            instance.get(&format!("/{C}/docs/a7")).await["said_by"],
            instance.name,
            "and kept"
        );
    }
    // Everything else is the same at both.
    until("the document written after is at both", || async {
        b.is_there("after").await.then_some(())
    })
    .await;
    let (at_a, at_b) = (a.docs(C).await, b.docs(C).await);
    let differ: Vec<&Value> = at_a
        .iter()
        .zip(&at_b)
        .filter(|(one, other)| one != other)
        .map(|(one, _)| &one["_id"])
        .collect();
    assert_eq!(at_a.len(), at_b.len());
    assert_eq!(differ, [&json!("a7")]);
}

/// A request that is refused is one line of the log, and nothing its caller
/// wrote stands in it: whoever reaches the port wrote it, as long as it
/// liked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_request_is_logged_without_what_it_asked_for() {
    let mut instance = Instance::start("alone", "fjall", false).await;
    let asked = "a-path-nobody-is-let-in-to";
    let answer = Client::new()
        .get(format!("{}/{asked}", instance.api))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
    let log = instance.dir.path().join("wardsondb.log");
    let said = until("the refusal is logged", || async {
        std::fs::read_to_string(&log)
            .ok()
            .filter(|said| said.contains("Unauthorized request"))
    })
    .await;
    assert!(!said.contains(asked), "{said}");
    instance.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_instances_on_fjall() {
    two_instances("fjall", "fjall", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_instances_on_rocksdb() {
    two_instances("rocksdb", "rocksdb", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_instances_on_fjall_and_rocksdb() {
    // Each known by an issuer's certificate, its port and its pullers
    // showing one of their own.
    two_instances("fjall", "rocksdb", true).await;
}
