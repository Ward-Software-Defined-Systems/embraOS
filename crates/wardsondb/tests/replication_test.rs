//! Replication over the API port: two servers, one client between them.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::Instant;

use clap::Parser;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;

use wardsondb::config::Config;
use wardsondb::engine::storage::{MemoryConfig, Storage};
use wardsondb::server::metrics::Metrics;
use wardsondb::server::{AppState, build_router};

/// A server on a port of its own: with or without `--replication`, with or
/// without API keys.
async fn serve(engine: &str, replication: bool, api_keys: Vec<String>) -> (String, TempDir) {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_string_lossy().to_string();
    let mut args = vec![
        "wardsondb",
        "--storage-engine",
        engine,
        "--data-dir",
        data_dir.as_str(),
    ];
    if replication {
        args.push("--replication");
    }
    let config = Config::try_parse_from(args).unwrap();
    let storage = Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
    // What `main` does with the flag.
    storage.replication.set_on(config.replication);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(AppState {
        storage,
        config,
        started_at: Instant::now(),
        metrics: Arc::new(Metrics::new()),
        api_keys,
    });
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    (base, tmp)
}

async fn body(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    (status, response.json().await.unwrap())
}

async fn get(client: &Client, url: String) -> (StatusCode, Value) {
    body(client.get(url).send().await.unwrap()).await
}

async fn post(client: &Client, url: String, json: Value) -> (StatusCode, Value) {
    body(client.post(url).json(&json).send().await.unwrap()).await
}

/// A collection, replicated, admitting every stream: its status.
async fn enabled(client: &Client, base: &str) -> Value {
    let (status, _) = post(
        client,
        format!("{base}/_collections"),
        json!({"name": "ledger"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, answer) = body(
        client
            .put(format!("{base}/ledger/replication"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer["data"].clone()
}

/// Read `from`'s journal after this replica's checkpoint for it and apply
/// it at `to`, a page at a time: the outcomes.
async fn pull(client: &Client, to: &str, from: &str, source: &str) -> Vec<String> {
    let mut outcomes = Vec::new();
    // Each round reads on from the checkpoint the round before left.
    for _ in 0..500 {
        let (_, status) = get(client, format!("{to}/ledger/replication")).await;
        let after = status["data"]["pulls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pull| pull["source"] == source)
            .map_or(0, |pull| pull["checkpoint"].as_u64().unwrap());
        let (code, page) = get(
            client,
            format!("{from}/ledger/replication/changes?after={after}&limit=3"),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{page}");
        let changes = page["data"]["changes"].as_array().unwrap().clone();
        if changes.is_empty() {
            return outcomes;
        }
        let (code, applied) = post(
            client,
            format!("{to}/ledger/replication/apply"),
            json!({"source": source, "changes": changes}),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{applied}");
        assert!(applied["data"].get("stopped").is_none(), "{applied}");
        outcomes.extend(
            applied["data"]["outcomes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|outcome| outcome.as_str().unwrap().to_string()),
        );
    }
    panic!("the checkpoint for {source} does not move: the same page is read again")
}

/// Without `--replication` every replication route answers 404, whatever
/// the collection: the knowledge of another database's changes is not
/// something a server has by default.
#[tokio::test]
async fn every_replication_route_answers_404_without_the_flag() {
    let (base, _tmp) = serve("fjall", false, Vec::new()).await;
    let client = Client::new();
    post(
        &client,
        format!("{base}/_collections"),
        json!({"name": "ledger"}),
    )
    .await;
    let answers = [
        get(&client, format!("{base}/_replication")).await,
        get(&client, format!("{base}/ledger/replication")).await,
        body(
            client
                .put(format!("{base}/ledger/replication"))
                .send()
                .await
                .unwrap(),
        )
        .await,
        get(&client, format!("{base}/ledger/replication/changes")).await,
        post(
            &client,
            format!("{base}/ledger/replication/apply"),
            json!({"changes": []}),
        )
        .await,
        get(&client, format!("{base}/ledger/replication/conflicts")).await,
        get(&client, format!("{base}/nowhere/replication")).await,
    ];
    for (status, answer) in answers {
        assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
        assert_eq!(answer["error"]["code"], "REPLICATION_OFF", "{answer}");
    }
    // The collection is one like any other.
    let (status, _) = post(&client, format!("{base}/ledger/docs"), json!({"n": 1})).await;
    assert_eq!(status, StatusCode::CREATED);
}

/// With the flag: a collection is enabled, written through the document
/// routes, read a page at a time from one server and applied at another
/// (fjall to RocksDB), which then holds the same documents; a diverged
/// document is listed where it diverged.
#[tokio::test]
async fn two_servers_reach_the_same_documents_over_the_routes() {
    let client = Client::new();
    let (a, _ta) = serve("fjall", true, Vec::new()).await;
    let (b, _tb) = serve("rocksdb", true, Vec::new()).await;
    let status_a = enabled(&client, &a).await;
    let status_b = enabled(&client, &b).await;
    assert_ne!(
        status_a["origin"], status_b["origin"],
        "each replica has a stream of its own"
    );
    assert_eq!(
        (status_a["journal"].as_u64(), status_a["admit"].clone()),
        (Some(0), json!("all"))
    );
    let (_, overview) = get(&client, format!("{a}/_replication")).await;
    assert_eq!(overview["data"]["collections"], json!(["ledger"]));

    for n in 0..7 {
        let (status, _) = post(
            &client,
            format!("{a}/ledger/docs"),
            json!({"_id": format!("r{n}"), "n": n}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    client
        .patch(format!("{a}/ledger/docs/r1"))
        .json(&json!({"n": 100}))
        .send()
        .await
        .unwrap();
    client
        .delete(format!("{a}/ledger/docs/r2"))
        .send()
        .await
        .unwrap();

    assert_eq!(pull(&client, &b, &a, "a").await, vec!["applied"; 9]);
    assert_eq!(
        pull(&client, &b, &a, "a").await,
        Vec::<String>::new(),
        "read to the journal's end"
    );
    for id in ["r0", "r1", "r6"] {
        let (_, at_a) = get(&client, format!("{a}/ledger/docs/{id}")).await;
        let (_, at_b) = get(&client, format!("{b}/ledger/docs/{id}")).await;
        assert_eq!(at_a["data"], at_b["data"], "{id}");
        assert_eq!(at_b["data"]["_origin"], status_a["origin"]);
    }
    let (status, _) = get(&client, format!("{b}/ledger/docs/r2")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, info) = get(&client, format!("{b}/ledger")).await;
    assert_eq!(info["data"]["doc_count"], 6);
    let (_, status) = get(&client, format!("{b}/ledger/replication")).await;
    assert_eq!(
        (
            status["data"]["journal"].as_u64(),
            status["data"]["synced"].as_u64()
        ),
        (Some(9), Some(9))
    );
    assert_eq!(
        status["data"]["pulls"],
        json!([{"source": "a", "checkpoint": 9}])
    );

    // The same page again writes nothing.
    let (_, page) = get(&client, format!("{a}/ledger/replication/changes?after=0")).await;
    let (_, applied) = post(
        &client,
        format!("{b}/ledger/replication/apply"),
        json!({"changes": page["data"]["changes"]}),
    )
    .await;
    assert_eq!(applied["data"]["outcomes"], json!(vec!["same"; 9]));

    // Both change one document, each without the other's change.
    client
        .patch(format!("{a}/ledger/docs/r0"))
        .json(&json!({"n": "a's"}))
        .send()
        .await
        .unwrap();
    client
        .patch(format!("{b}/ledger/docs/r0"))
        .json(&json!({"n": "b's"}))
        .send()
        .await
        .unwrap();
    assert_eq!(pull(&client, &b, &a, "a").await, ["conflict"]);
    let (_, conflicts) = get(&client, format!("{b}/ledger/replication/conflicts")).await;
    let conflicts = conflicts["data"]["conflicts"].as_array().unwrap();
    assert_eq!(
        (conflicts.len(), conflicts[0]["id"].as_str()),
        (1, Some("r0"))
    );
    let (_, kept) = get(&client, format!("{b}/ledger/docs/r0")).await;
    assert_eq!(kept["data"]["n"], "b's");

    // What the routes refuse.
    let (status, answer) = body(
        client
            .put(format!("{a}/ledger/replication"))
            .body("{\"admit\": 7}")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        (status, answer["error"]["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_REPLICATION")),
        "{answer}"
    );
    let (status, answer) = body(
        client
            .put(format!("{a}/ledger/ttl"))
            .json(&json!({"retention_days": 7, "field": "_created_at"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        (status, answer["error"]["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_REPLICATION")),
        "{answer}"
    );
    post(
        &client,
        format!("{a}/_collections"),
        json!({"name": "plain"}),
    )
    .await;
    let (status, answer) = get(&client, format!("{a}/plain/replication")).await;
    assert_eq!(
        (status, answer["error"]["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("NOT_REPLICATED"))
    );
    let (status, answer) = get(&client, format!("{a}/nowhere/replication/changes")).await;
    assert_eq!(
        (status, answer["error"]["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("COLLECTION_NOT_FOUND"))
    );
    // The admission is changed where it is enabled again.
    let listed = json!({"admit": {"listed": [status_b["origin"]]}});
    let (status, answer) = body(
        client
            .put(format!("{a}/ledger/replication"))
            .json(&listed)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        (
            answer["data"]["admit"].clone(),
            answer["data"]["origin"].clone()
        ),
        (listed["admit"].clone(), status_a["origin"].clone())
    );
}

/// The replication routes are behind the API keys like every other route.
#[tokio::test]
async fn the_replication_routes_are_behind_the_api_keys() {
    let (base, _tmp) = serve("fjall", true, vec!["made-up-key".to_string()]).await;
    let client = Client::new();
    for url in [
        format!("{base}/_replication"),
        format!("{base}/ledger/replication"),
        format!("{base}/ledger/replication/changes"),
    ] {
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{url}");
        let response = client
            .get(&url)
            .bearer_auth("made-up-key")
            .send()
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED, "{url}");
    }
}

/// The database's own program, killed without a word after its last write
/// was answered, and its directory opened again: every change that was
/// answered is in the journal with its document, the stream's head is its
/// last change, and the next write continues the stream. On both engines.
#[tokio::test]
async fn a_database_that_is_killed_holds_every_write_it_answered() {
    use wardsondb::replication::change::Hash;
    for engine in ["fjall", "rocksdb"] {
        let tmp = TempDir::new().unwrap();
        let client = Client::new();
        // A port of its own: taken, let go, and given to the program, which
        // is started again on another when something else took it meanwhile.
        let mut started = None;
        for _ in 0..5 {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_wardsondb"))
                .args([
                    "--bind",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                    "--storage-engine",
                    engine,
                    "--replication",
                    "--no-bitmap",
                ])
                .arg("--data-dir")
                .arg(tmp.path())
                .arg("--log-file")
                .arg(tmp.path().join("wardsondb.log"))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let base = format!("http://127.0.0.1:{port}");
            let mut up = false;
            for _ in 0..100 {
                if client
                    .get(format!("{base}/_health"))
                    .send()
                    .await
                    .is_ok_and(|answer| answer.status().is_success())
                {
                    up = true;
                    break;
                }
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if up {
                started = Some((child, base));
                break;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let (mut child, base) = started.expect("the program came up on a port");
        let origin = enabled(&client, &base).await["origin"].clone();
        for n in 0..20 {
            let (status, _) = post(
                &client,
                format!("{base}/ledger/docs"),
                json!({"_id": format!("k{n}"), "n": n}),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let (status, _) = body(
            client
                .delete(format!("{base}/ledger/docs/k3"))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // No shutdown: the process is gone between two instructions.
        child.kill().unwrap();
        child.wait().unwrap();

        let storage =
            Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
        storage.replication.set_on(true);
        let status = storage.replication_status("ledger").unwrap();
        assert_eq!(
            (status.journal, status.synced, status.origin.to_hex()),
            (21, 21, origin.as_str().unwrap().to_string()),
            "{engine}"
        );
        let page = storage.changes_after("ledger", 0, 1_000).unwrap();
        assert_eq!(page.changes.len(), 21);
        let mut prev = Hash::NONE;
        for (at, one) in page.changes.iter().enumerate() {
            assert_eq!((one.change.oseq, one.change.prev), (at as u64 + 1, prev));
            assert_eq!(one.change.verify("ledger"), Ok(()));
            prev = one.change.hash;
        }
        assert_eq!(storage.scan_all_documents("ledger").unwrap().len(), 19);
        assert!(
            storage.get_document("ledger", "k3").is_err()
                && storage.get_document("ledger", "k19").is_ok()
        );
        let next = storage
            .insert_document("ledger", json!({"_id": "after"}))
            .unwrap();
        assert_eq!(next["_oseq"], 22, "the stream goes on where it ended");
    }
}
