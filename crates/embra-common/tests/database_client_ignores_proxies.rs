//! The database's client goes to the database itself whatever proxy the
//! environment names: reqwest reads `HTTPS_PROXY` and `ALL_PROXY` by default,
//! and a proxy would see the database's key. A test binary of its own, so
//! that the environment it sets reaches no other test.

use embra_common::tls::test_support::{StandInDatabase, TestCa};

#[tokio::test]
async fn the_database_client_goes_to_the_database_whatever_proxy_the_environment_names() {
    // A proxy that takes the connection and never answers: a request sent
    // to it would hang, and fail at its bound.
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_at = format!("http://{}", proxy.local_addr().unwrap());
    // SAFETY: this binary has one test, and nothing else reads the
    // environment while it is set.
    unsafe {
        for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy"] {
            std::env::set_var(name, &proxy_at);
        }
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }
    let ca = TestCa::new();
    let database = StandInDatabase::start(&ca, "wardsondb.localhost", |_, _| (200, "{}".into())).await;
    let client = embra_common::tls::database_client(&ca.authority(), database.address.ip(), Some("0123456789abcdef0123456789abcdef"))
        .unwrap()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let answered = client.get(format!("https://wardsondb.localhost:{}/_health", database.address.port())).send().await.expect("the database itself answered");
    assert_eq!(answered.status(), 200);
    assert_eq!(database.seen().len(), 1);
    drop(proxy);
    // The key's header is marked sensitive: a log of the request never prints it.
    assert!(embra_common::tls::database_bearer("0123456789abcdef0123456789abcdef").unwrap().is_sensitive());
}
