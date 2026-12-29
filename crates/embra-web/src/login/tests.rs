//! The console login on the web console: the layer over the router, the
//! login route, the keeper, and the sockets a session holds.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use embra_boot::console_login::{self, Idle, Standing};
use embra_tools_core::login::{Cost, hash_with};
use futures_util::StreamExt;
use tower::ServiceExt;

use super::*;
use crate::assets::Door;
use crate::server::Peer;
use crate::state::AppState;
use crate::status::tests::stand_in::Gateway;

const T: &str = "0123456789abcdef0123456789abcdef";
const PASSPHRASE: &str = "open sesame now";
const SMALL: Cost = Cost { kib: 64, passes: 1, lanes: 1 };

/// What a test waits for, under a deadline that is only for a run that would
/// never end.
async fn within<T>(waited: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(120), waited).await.expect("within the deadline")
}

/// A passphrase's record in the directory, hashed at a small cost: the hash.
fn set_passphrase(dir: &Path, passphrase: &str, idle: Idle) -> String {
    let hash = hash_with(passphrase, b"sixteen salt b's", SMALL).unwrap();
    console_login::write(dir, &Standing::Set { hash: hash.clone(), idle, at: 1 }).unwrap();
    hash
}

fn cookies(session: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut value = format!("embra_token={T}");
    if let Some(id) = session {
        value.push_str(&format!("; {SESSION_COOKIE}={id}"));
    }
    headers.insert(header::COOKIE, value.parse().unwrap());
    headers
}

fn request(method: Method, path: &str, cookie: &str, body: Body) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path).header(header::HOST, "localhost:3345");
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    let mut req = builder.body(body).unwrap();
    let peer: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(Peer(peer)));
    req
}

/// What the console's router answers.
async fn send(state: &AppState, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    send_at(Door::Console, state, req).await
}

/// What a door's router answers, under an outer deadline: a handler that
/// hangs fails the test instead of holding it.
async fn send_at(door: Door, state: &AppState, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let router = match door {
        Door::Console => crate::server::router(state.clone()),
        Door::Swarm => crate::server::swarm_router(state.clone()),
    };
    let resp = tokio::time::timeout(Duration::from_secs(60), router.oneshot(req))
        .await
        .expect("the router answers within the deadline")
        .unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let body = tokio::time::timeout(Duration::from_secs(60), axum::body::to_bytes(resp.into_body(), 1 << 20))
        .await
        .map(|b| b.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default())
        .unwrap_or_default();
    (status, headers, body)
}

/// Every route of the console's router.
fn routes() -> Vec<(Method, String)> {
    let routes = routes_of("router", 22);
    assert!(routes.contains(&(Method::PUT, "/api/backups/b1".into())) && routes.contains(&(Method::POST, "/api/login".into())), "a route's second method is a route of its own: {routes:?}");
    routes
}

/// The two doors, each with the routes of its router.
fn doors() -> [(Door, Vec<(Method, String)>); 2] {
    [(Door::Console, routes()), (Door::Swarm, routes_of("swarm_router", 14))]
}

/// Every route of one of `server.rs`'s two routers with each of its
/// methods, read from the source, each parameter given a value: a route
/// added later, to either door, or a method added to one, is classified by
/// the tests below without being named in them.
pub(crate) fn routes_of(function: &str, at_least: usize) -> Vec<(Method, String)> {
    let source = include_str!("../server.rs");
    let start = source.find(&format!("pub(crate) fn {function}(")).expect("the router's function");
    let body = &source[start..start + source[start..].find("\n}\n").expect("its end")];
    let mut found = Vec::new();
    for piece in body.split(".route(").skip(1) {
        let piece = piece.trim_start();
        let path = piece.strip_prefix('"').and_then(|p| p.split_once('"')).map(|(p, _)| p).expect("a quoted path");
        let after = piece[path.len() + 2..].trim_start().strip_prefix(',').expect("a comma after the path").trim_start();
        // The methods stand in a chain, `get(..).put(..).layer(..)`: the
        // names at its own depth.
        let (mut depth, mut name, mut methods) = (0usize, String::new(), Vec::new());
        for c in after.chars() {
            match c {
                '(' => {
                    if depth == 0 {
                        match name.trim().trim_start_matches('.') {
                            "get" => methods.push(Method::GET),
                            "post" => methods.push(Method::POST),
                            "put" => methods.push(Method::PUT),
                            "layer" => {}
                            other => panic!("{path}: a method the test does not know: {other:?}"),
                        }
                    }
                    (depth, name) = (depth + 1, String::new());
                }
                ')' if depth == 0 => break,
                ')' => depth -= 1,
                ',' if depth == 0 => {}
                c if depth == 0 => name.push(c),
                _ => {}
            }
        }
        assert!(!methods.is_empty(), "{path}: no method");
        let path = path.replace("{*path}", "notes.txt").replace("{id}", "x1").replace("{name}", "b1");
        found.extend(methods.into_iter().map(|method| (method, path.clone())));
    }
    assert!(found.len() >= at_least, "every route of {function}: {found:?}");
    found
}

/// The routes that are served without a session: the login's own.
const OPEN_ROUTES: &[&str] = &["/api/login"];

fn state_with(passphrase: Option<Idle>) -> (AppState, Option<String>) {
    let (state, _input) = AppState::stub();
    let hash = passphrase.map(|idle| set_passphrase(state.login.dir(), PASSPHRASE, idle));
    (state, hash)
}

#[tokio::test]
async fn the_token_is_asked_before_the_session() {
    let (state, _) = state_with(Some(Idle::After(30)));
    // No token: the token's 401, whatever the login would say.
    let (status, _, body) = send(&state, request(Method::GET, "/api/status", "", Body::empty())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(!body.contains("passphrase"), "nothing of the login before the token: {body}");
    // The token and a write from another origin: the origin's 403.
    let mut req = request(Method::POST, "/api/stop", &format!("embra_token={T}"), Body::empty());
    req.headers_mut().insert(header::ORIGIN, "https://elsewhere.example:3345".parse().unwrap());
    assert_eq!(send(&state, req).await.0, StatusCode::FORBIDDEN);
    // The token and no session: the login's 423.
    let (status, _, body) = send(&state, request(Method::GET, "/api/status", &format!("embra_token={T}"), Body::empty())).await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(body, LOCKED);
    // The swarm page's door asks in the same order: the token, the origin, the session.
    let (status, _, body) = send_at(Door::Swarm, &state, request(Method::GET, "/api/status", "", Body::empty())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, _, _) = send_at(Door::Swarm, &state, request(Method::GET, "/embraOS_Epoch_Swarm", "", Body::empty())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the page is behind the token on its own door too");
    let mut req = request(Method::POST, "/api/stop", &format!("embra_token={T}"), Body::empty());
    req.headers_mut().insert(header::ORIGIN, "https://localhost:3346".parse().unwrap());
    assert_eq!(send_at(Door::Swarm, &state, req).await.0, StatusCode::FORBIDDEN, "the request's own host is the console's door: another origin");
    let (status, _, body) = send_at(Door::Swarm, &state, request(Method::GET, "/api/status", &format!("embra_token={T}"), Body::empty())).await;
    assert_eq!((status, body.as_str()), (StatusCode::LOCKED, LOCKED));
}

/// Nothing of either door answers a request without the access token: no
/// route, the login's own among them, no page and no asset.
#[tokio::test]
async fn every_route_of_both_doors_and_every_page_wants_the_token() {
    let (state, _) = state_with(None);
    for (door, routes) in doors() {
        let pages = [door.page().path(), "/", "/index.html", "/favicon.ico", "/nothing/of/that/name"].map(|path| (Method::GET, path.to_string()));
        for (method, path) in routes.into_iter().chain(pages) {
            for cookie in ["", "embra_token=another"] {
                let (status, _, body) = send_at(door, &state, request(method.clone(), &path, cookie, Body::empty())).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{door:?}: {method} {path} with {cookie:?}: {body}");
            }
        }
    }
}

#[tokio::test]
async fn the_page_and_the_login_routes_need_no_session_and_every_other_route_does() {
    let (state, _) = state_with(Some(Idle::After(30)));
    let token = format!("embra_token={T}");
    for (door, routes) in doors() {
        for (method, path) in routes {
            let (status, _, body) = send_at(door, &state, request(method.clone(), &path, &token, Body::empty())).await;
            if OPEN_ROUTES.contains(&path.as_str()) {
                assert_ne!(status, StatusCode::LOCKED, "{door:?}: {method} {path} is the login's own");
            } else {
                assert_eq!((status, body.as_str()), (StatusCode::LOCKED, LOCKED), "{door:?}: {method} {path} wants a session");
            }
        }
        // The page and an asset are served on the token alone: the page
        // shows the login.
        let page = door.page().path();
        for path in [page.to_string(), format!("{page}?kiosk=1")] {
            let (status, _, body) = send_at(door, &state, request(Method::GET, &path, &token, Body::empty())).await;
            assert_eq!(status, StatusCode::OK, "{door:?}: {path}");
            assert!(body.contains("<html") || body.contains("<!DOCTYPE"), "{door:?}: {path} is the page");
        }
    }
    let (status, _, body) = send(&state, request(Method::GET, "/api/login", &token, Body::empty())).await;
    assert_eq!(status, StatusCode::OK);
    let said: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(said, json!({ "login": "set", "open": false, "idle_minutes": 30 }));
}

#[tokio::test]
async fn with_no_passphrase_set_every_request_passes_as_before() {
    for off in [false, true] {
        let (state, _) = state_with(None);
        if off {
            console_login::write(state.login.dir(), &Standing::Off { at: 1 }).unwrap();
        }
        let token = format!("embra_token={T}");
        for (door, routes) in doors() {
            for (method, path) in routes {
                let (status, _, body) = send_at(door, &state, request(method.clone(), &path, &token, Body::empty())).await;
                assert_ne!(status, StatusCode::LOCKED, "{door:?}: {method} {path} (off: {off}): {body}");
            }
        }
        let (_, _, body) = send(&state, request(Method::GET, "/api/login", &token, Body::empty())).await;
        let said: serde_json::Value = serde_json::from_str(&body).unwrap();
        let login = if off { "off" } else { "none" };
        assert_eq!(said, json!({ "login": login, "open": true, "idle_minutes": null }));
        // A login or a lock with nothing to log in with is refused, and says so.
        let (status, _, body) = send(
            &state,
            request(Method::POST, "/api/login", &token, Body::from(format!("{{\"passphrase\":\"{PASSPHRASE}\"}}"))),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, _, body) = send(&state, request(Method::POST, "/api/lock", &token, Body::empty())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains("/login set"), "{body}");
        assert!(console_login::lock_stamp(state.login.lock_path()).is_none(), "nothing was locked");
    }
}

#[tokio::test]
async fn a_record_that_cannot_be_read_keeps_the_console_locked() {
    let (state, _) = state_with(None);
    std::fs::create_dir_all(state.login.dir()).unwrap();
    std::fs::write(state.login.dir().join(console_login::RECORD_NAME), "state=set\nhash=$argon2id$v=19$x\n").unwrap();
    let token = format!("embra_token={T}");
    for (door, routes) in doors() {
        for (method, path) in routes {
            if OPEN_ROUTES.contains(&path.as_str()) {
                continue;
            }
            let (status, _, body) = send_at(door, &state, request(method.clone(), &path, &token, Body::empty())).await;
            assert_eq!((status, body.as_str()), (StatusCode::LOCKED, UNREADABLE), "{door:?}: {method} {path}");
        }
    }
    let (_, _, body) = send(&state, request(Method::GET, "/api/login", &token, Body::empty())).await;
    let said: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(said, json!({ "login": "unreadable", "open": false, "idle_minutes": null }));
    // No passphrase opens it: the boot menu's reset is the way back.
    let (status, headers, body) = send(
        &state,
        request(Method::POST, "/api/login", &token, Body::from(format!("{{\"passphrase\":\"{PASSPHRASE}\"}}"))),
    )
    .await;
    assert_eq!((status, body.as_str()), (StatusCode::LOCKED, UNREADABLE));
    assert!(headers.get(header::SET_COOKIE).is_none());
}

/// A process that has no descriptor left opens no file, and that says
/// nothing of the login's record: the login stands as it last read. Before,
/// the record counted as damaged, so every session ended and the page told
/// the operator to restart the machine and forget the passphrase. The limit
/// is a process's own, so the test runs itself in one of its own.
#[test]
fn a_console_that_has_no_descriptor_left_stands_as_it_did() {
    const ALONE: &str = "EMBRA_WEB_TEST_NO_DESCRIPTOR";
    if std::env::var_os(ALONE).is_none() {
        let itself = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["login::tests::a_console_that_has_no_descriptor_left_stands_as_it_did", "--exact", "--nocapture"])
            .env(ALONE, "1")
            .output()
            .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&itself.stdout), String::from_utf8_lossy(&itself.stderr));
        assert!(itself.status.success() && said.contains("1 passed"), "{said}");
        return;
    }
    let (state, hash) = state_with(Some(Idle::After(30)));
    let gate = state.login.clone();
    let id = gate.open_session(&hash.unwrap(), None).unwrap();
    // The keeper reads the record every second.
    gate.tick(Instant::now());
    // SAFETY: the call reads one struct of ours; no other test runs in this process.
    let few = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &few) }, 0);
    let mut every = Vec::new();
    while let Ok(file) = std::fs::File::open("/dev/null") {
        every.push(file);
    }
    gate.tick(Instant::now());
    assert!(matches!(gate.admit(&cookies(Some(&id))), Admit::Pass(_)), "the session goes on");
    assert!(matches!(gate.admit(&cookies(None)), Admit::Locked), "a browser without one is locked out as before, with the login to show");
    assert!(matches!(gate.standing(), Standing::Set { .. }));
    // A file opens again: what was written meanwhile is read.
    every.clear();
    console_login::lock_now(gate.lock_path()).unwrap();
    assert!(matches!(gate.admit(&cookies(Some(&id))), Admit::Locked), "a lock");
    std::fs::write(gate.dir().join(console_login::RECORD_NAME), "damaged").unwrap();
    assert!(matches!(gate.admit(&cookies(None)), Admit::Unreadable), "and a record that is damaged is one");
}

#[tokio::test]
async fn the_right_passphrase_opens_a_session_and_sets_the_cookie_http_only_secure_and_strict() {
    let (state, _) = state_with(Some(Idle::After(30)));
    let token = format!("embra_token={T}");
    let (status, headers, body) = send(
        &state,
        request(Method::POST, "/api/login", &token, Body::from(format!("{{\"passphrase\":\"  {PASSPHRASE} \"}}"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cookie = headers.get(header::SET_COOKIE).and_then(|v| v.to_str().ok()).expect("a session cookie").to_string();
    let (pair, attributes) = cookie.split_once("; ").unwrap();
    let id = pair.strip_prefix("embra_session=").expect("the session's cookie");
    assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
    assert_eq!(attributes, "Path=/; Secure; HttpOnly; SameSite=Strict");
    assert!(!cookie.contains(T), "the session is not the token");
    // The session opens every route that wanted it.
    let with_session = format!("embra_token={T}; {pair}");
    let (status, _, _) = send(&state, request(Method::GET, "/api/sessions", &with_session, Body::empty())).await;
    assert_ne!(status, StatusCode::LOCKED);
    let (_, _, body) = send(&state, request(Method::GET, "/api/login", &with_session, Body::empty())).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["open"], json!(true));
    // A body that is no login is refused without a check.
    let (status, _, _) = send(&state, request(Method::POST, "/api/login", &token, Body::from("passphrase=x"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test(start_paused = true)]
async fn a_wrong_passphrase_opens_nothing_and_the_next_attempt_waits_longer() {
    let (state, _) = state_with(Some(Idle::After(30)));
    let gate = state.login.clone();
    let from: IpAddr = "192.0.2.7".parse().unwrap();
    let mut waits = Vec::new();
    for _ in 0..6 {
        let start = Instant::now();
        let resp = gate.log_in(from, "not it at all".to_string()).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(resp.headers().get(header::SET_COOKIE).is_none(), "a wrong passphrase opens nothing");
        waits.push(Instant::now().duration_since(start).as_secs());
    }
    assert_eq!(waits, [0, 0, 0, 1, 2, 4], "three at once, then a wait that doubles");
    assert_eq!(gate.session_count(), 0);
    // Another address is not held back by this one's answers.
    let start = Instant::now();
    let other: IpAddr = "192.0.2.8".parse().unwrap();
    assert_eq!(gate.log_in(other, "not it either".to_string()).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(Instant::now().duration_since(start), Duration::ZERO);
    // The right passphrase waits its address's turn too, then opens a
    // session and clears the count.
    let start = Instant::now();
    let resp = gate.log_in(from, PASSPHRASE.to_string()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(Instant::now().duration_since(start).as_secs(), 8);
    let start = Instant::now();
    assert_eq!(gate.log_in(from, "wrong once more".to_string()).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(Instant::now().duration_since(start), Duration::ZERO, "the count starts again");
    // An IPv4 address mapped into IPv6 is the same address.
    let mapped: IpAddr = "::ffff:192.0.2.8".parse().unwrap();
    for _ in 0..2 {
        assert_eq!(gate.log_in(mapped, "not it".to_string()).await.status(), StatusCode::FORBIDDEN);
    }
    let start = Instant::now();
    assert_eq!(gate.log_in(other, "not it".to_string()).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(Instant::now().duration_since(start).as_secs(), 1, "its fourth wrong answer in a row");
}

/// A cost at which a check takes a good part of a second in a test build:
/// long enough to look at while it runs.
const SLOW: Cost = Cost { kib: 4_096, passes: 40, lanes: 1 };

/// Lets the other tasks and the blocking threads of this runtime go on.
async fn others_go_on() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// A client that goes away while its answer is checked takes neither the
/// one check at a time nor the count with it: the check goes on, on a
/// thread nothing stops, and holds both until it ends. Before, each such
/// request was one more check beside the others, at 19 MiB each, and none
/// was a wrong answer.
#[tokio::test]
async fn a_check_whose_client_goes_away_keeps_its_lock_and_is_counted() {
    let (state, _) = state_with(None);
    let hash = hash_with(PASSPHRASE, b"sixteen salt b's", SLOW).unwrap();
    console_login::write(state.login.dir(), &Standing::Set { hash, idle: Idle::After(30), at: 1 }).unwrap();
    let gate = &state.login;
    // On a machine under load a check may be over before it is looked at:
    // the next client's says it.
    for client in 1..=10 {
        let from = IpAddr::from([192, 0, 2, client]);
        {
            let mut asked = std::pin::pin!(gate.log_in(from, "a wrong one".to_string()));
            // Until the check has begun and its lock is taken.
            within(async {
                while futures_util::poll!(asked.as_mut()).is_pending() && !gate.checks_now() {
                    others_go_on().await;
                }
            })
            .await;
        }
        // The client is gone, the check is not.
        let counted = gate.wrong_in_a_row(from);
        if !gate.checks_now() {
            continue;
        }
        assert_eq!(counted, 0, "nothing is counted before the check has ended");
        within(async {
            while gate.checks_now() {
                others_go_on().await;
            }
        })
        .await;
        assert_eq!(gate.wrong_in_a_row(from), 1, "a wrong answer nobody waited for is one");
        return;
    }
    panic!("the lock went with each client, and not with its check");
}

/// The answers of one caller that wait for their turn are few: one more is
/// told so at once, and nobody else is. When one of them has been checked
/// there is room again.
#[tokio::test(start_paused = true)]
async fn a_few_answers_of_one_caller_wait_and_one_more_is_told_so() {
    let (state, _) = state_with(Some(Idle::After(30)));
    let gate = &state.login;
    let from: IpAddr = "192.0.2.7".parse().unwrap();
    // Wrong answers enough for a wait before the next.
    for _ in 0..embra_tools_core::login::FREE_TRIES {
        assert_eq!(gate.log_in(from, "a wrong one".to_string()).await.status(), StatusCode::FORBIDDEN);
    }
    let mut waiting: Vec<_> = (0..MAX_WAITING).map(|_| Box::pin(gate.log_in(from, "a wrong one".to_string()))).collect();
    for asked in &mut waiting {
        assert!(futures_util::poll!(asked.as_mut()).is_pending(), "it waits");
    }
    let more = tokio::time::timeout(Duration::from_secs(3_600), gate.log_in(from, PASSPHRASE.to_string())).await;
    assert_eq!(more.expect("it is answered and does not wait behind them").status(), StatusCode::TOO_MANY_REQUESTS);
    // Another caller is asked nothing of this one's queue.
    assert_eq!(gate.log_in("192.0.2.8".parse().unwrap(), PASSPHRASE.to_string()).await.status(), StatusCode::OK);
    // A client that goes away gives its place back, and so does an answer that was checked.
    drop(waiting.pop());
    let mut next = Box::pin(gate.log_in(from, PASSPHRASE.to_string()));
    assert!(futures_util::poll!(next.as_mut()).is_pending(), "there is room again");
    for asked in waiting {
        assert_eq!(asked.await.status(), StatusCode::FORBIDDEN);
    }
    assert_eq!(next.await.status(), StatusCode::OK, "the right answer waits its turn and is right");
}

/// A host has as many IPv6 addresses as it likes, within its network: its
/// wrong answers are counted for the network (the first 64 bits), so that
/// another address is no fresh start. An IPv4 caller is its address,
/// written either way.
#[tokio::test(start_paused = true)]
async fn an_ipv6_caller_is_counted_by_its_network() {
    let (state, _) = state_with(Some(Idle::After(30)));
    let gate = &state.login;
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    for (n, from) in ["fe80::1", "fe80::2", "fe80::abcd:1"].into_iter().enumerate() {
        assert_eq!(gate.log_in(ip(from), "a wrong one".to_string()).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(gate.wrong_in_a_row(ip("fe80::9")), n as u32 + 1);
    }
    assert_eq!(gate.wrong_in_a_row(ip("2001:db8:0:1::1")), 0);
    assert_eq!(gate.log_in(ip("2001:db8:0:1::1"), "a wrong one".to_string()).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(gate.wrong_in_a_row(ip("2001:db8:0:1:ffff::2")), 1, "one network");
    assert_eq!(gate.wrong_in_a_row(ip("2001:db8:0:2::1")), 0, "another");
    assert_eq!(gate.log_in(ip("::ffff:192.0.2.7"), "a wrong one".to_string()).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(gate.wrong_in_a_row(ip("192.0.2.7")), 1);
    assert_eq!(gate.wrong_in_a_row(ip("192.0.2.8")), 0);
}

#[tokio::test]
async fn the_live_session_is_taken_when_several_session_cookies_are_sent() {
    let (state, hash) = state_with(Some(Idle::After(30)));
    let gate = state.login.clone();
    let id = gate.open_session(&hash.unwrap(), None).unwrap();
    let stale = "ffffffffffffffffffffffffffffffff";
    for value in [
        format!("embra_token={T}; {SESSION_COOKIE}={stale}; {SESSION_COOKIE}={id}"),
        format!("{SESSION_COOKIE}={id}; embra_token={T}; {SESSION_COOKIE}={stale}"),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, value.parse().unwrap());
        assert!(matches!(gate.admit(&headers), Admit::Pass(_)), "{value}");
    }
    // Two Cookie headers, the live one in the second.
    let mut headers = HeaderMap::new();
    headers.append(header::COOKIE, format!("{SESSION_COOKIE}={stale}").parse().unwrap());
    headers.append(header::COOKIE, format!("{SESSION_COOKIE}={id}").parse().unwrap());
    assert!(matches!(gate.admit(&headers), Admit::Pass(_)));
    // Only stale ones: locked.
    assert!(matches!(gate.admit(&cookies(Some(stale))), Admit::Locked));
    assert!(matches!(gate.admit(&cookies(None)), Admit::Locked));
}

#[tokio::test(start_paused = true)]
async fn the_session_table_is_bounded_and_the_least_recently_used_goes_first() {
    let (state, hash) = state_with(Some(Idle::Never));
    let (gate, hash) = (state.login.clone(), hash.unwrap());
    let mut ids = Vec::new();
    for _ in 0..MAX_SESSIONS {
        ids.push(gate.open_session(&hash, None).unwrap());
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    // The first is used again: the second is now the least recently used.
    assert!(matches!(gate.admit(&cookies(Some(&ids[0]))), Admit::Pass(_)));
    tokio::time::advance(Duration::from_secs(1)).await;
    let newest = gate.open_session(&hash, None).unwrap();
    assert_eq!(gate.session_count(), MAX_SESSIONS);
    assert!(matches!(gate.admit(&cookies(Some(&ids[1]))), Admit::Locked), "the least recently used went");
    for id in [&ids[0], &ids[2], &ids[MAX_SESSIONS - 1], &newest] {
        assert!(matches!(gate.admit(&cookies(Some(id))), Admit::Pass(_)), "{id} stays");
    }
}

/// Whether the admission's socket has been told to end, without waiting
/// for it: a bounded wait on the paused clock.
async fn told(admission: &mut Admission) -> bool {
    tokio::time::timeout(Duration::from_millis(1), admission.ended()).await.is_ok()
}

#[tokio::test(start_paused = true)]
async fn a_session_without_input_for_the_idle_time_is_ended_and_its_sockets_are_told() {
    let (state, hash) = state_with(Some(Idle::After(30)));
    let (gate, hash) = (state.login.clone(), hash.unwrap());
    let almost = Duration::from_secs(29 * 60 + 58);
    let id = gate.open_session(&hash, None).unwrap();
    let Admit::Pass(mut socket) = gate.admit(&cookies(Some(&id))) else { panic!("the session admits") };
    let with_session = format!("embra_token={T}; {SESSION_COOKIE}={id}");
    tokio::time::advance(almost).await;
    gate.tick(Instant::now());
    assert!(!told(&mut socket).await, "within the idle time");
    // A write through the router is input: the page's ping.
    let (status, _, _) = send(&state, request(Method::POST, "/api/activity", &with_session, Body::empty())).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    tokio::time::advance(almost).await;
    gate.tick(Instant::now());
    assert!(!told(&mut socket).await, "the ping started the time again");
    // A read is not input, and the time runs out from the ping.
    let (status, _, _) = send(&state, request(Method::GET, "/api/models", &with_session, Body::empty())).await;
    assert_eq!(status, StatusCode::OK);
    tokio::time::advance(Duration::from_secs(2)).await;
    gate.tick(Instant::now());
    assert!(told(&mut socket).await, "thirty minutes without input");
    assert!(matches!(gate.admit(&cookies(Some(&id))), Admit::Locked));
    assert_eq!(gate.session_count(), 0);
    let (status, _, _) = send(&state, request(Method::POST, "/api/activity", &with_session, Body::empty())).await;
    assert_eq!(status, StatusCode::LOCKED, "an ended session is not woken by a ping");
    // A socket's own input starts the time again.
    let id = gate.open_session(&hash, None).unwrap();
    let Admit::Pass(mut socket) = gate.admit(&cookies(Some(&id))) else { panic!("the session admits") };
    tokio::time::advance(almost).await;
    socket.touch();
    tokio::time::advance(almost).await;
    gate.tick(Instant::now());
    assert!(!told(&mut socket).await);
    tokio::time::advance(Duration::from_secs(2)).await;
    gate.tick(Instant::now());
    assert!(told(&mut socket).await);
    // The layer holds the idle time between the keeper's looks too.
    let (state, hash) = state_with(Some(Idle::After(1)));
    let id = state.login.open_session(&hash.unwrap(), None).unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(matches!(state.login.admit(&cookies(Some(&id))), Admit::Locked), "before any look");
    // Never: no time ends a session.
    let (state, hash) = state_with(Some(Idle::Never));
    let id = state.login.open_session(&hash.unwrap(), None).unwrap();
    tokio::time::advance(Duration::from_secs(400 * 24 * 3600)).await;
    state.login.tick(Instant::now());
    assert!(matches!(state.login.admit(&cookies(Some(&id))), Admit::Pass(_)));
}

#[tokio::test(start_paused = true)]
async fn a_new_lock_stamp_ends_every_session_within_a_tick() {
    let (state, hash) = state_with(Some(Idle::After(30)));
    let (gate, hash) = (state.login.clone(), hash.unwrap());
    let ids = [gate.open_session(&hash, None).unwrap(), gate.open_session(&hash, None).unwrap()];
    let mut sockets: Vec<Admission> = ids
        .iter()
        .map(|id| match gate.admit(&cookies(Some(id))) {
            Admit::Pass(a) => a,
            _ => panic!("the session admits"),
        })
        .collect();
    // `/lock` at another console: a new stamp, which the next look reads.
    console_login::lock_now(gate.lock_path()).unwrap();
    for id in &ids {
        assert!(matches!(gate.admit(&cookies(Some(id))), Admit::Locked), "the layer reads the stamp at once");
    }
    gate.tick(Instant::now());
    for socket in &mut sockets {
        assert!(told(socket).await);
    }
    // The page's Lock control ends this embra-web's sessions without a look.
    let id = gate.open_session(&hash, console_login::lock_stamp(gate.lock_path())).unwrap();
    let Admit::Pass(mut socket) = gate.admit(&cookies(Some(&id))) else { panic!("a new session admits") };
    assert_eq!(gate.lock().status(), StatusCode::OK);
    assert!(told(&mut socket).await);
    assert_eq!(gate.session_count(), 0);
    // A passphrase changed at another console ends the sessions of the old one.
    let id = gate.open_session(&hash, console_login::lock_stamp(gate.lock_path())).unwrap();
    let Admit::Pass(mut socket) = gate.admit(&cookies(Some(&id))) else { panic!("a new session admits") };
    set_passphrase(gate.dir(), "another passphrase", Idle::After(30));
    assert!(matches!(gate.admit(&cookies(Some(&id))), Admit::Locked));
    gate.tick(Instant::now());
    assert!(told(&mut socket).await);
}

#[tokio::test(start_paused = true)]
async fn a_passphrase_that_is_set_ends_the_sockets_opened_without_one() {
    let (state, _) = state_with(None);
    let gate = state.login.clone();
    let Admit::Pass(mut opened) = gate.admit(&cookies(None)) else { panic!("no passphrase admits") };
    gate.tick(Instant::now());
    assert!(!told(&mut opened).await, "nothing changed");
    set_passphrase(gate.dir(), PASSPHRASE, Idle::After(30));
    gate.tick(Instant::now());
    assert!(told(&mut opened).await, "a passphrase is set where none was");
    assert!(matches!(gate.admit(&cookies(None)), Admit::Locked));
    // "No login" at a first boot leaves the consoles that are open as they are.
    let (state, _) = state_with(None);
    let gate = state.login.clone();
    let Admit::Pass(mut opened) = gate.admit(&cookies(None)) else { panic!("no passphrase admits") };
    console_login::write(gate.dir(), &Standing::Off { at: 2 }).unwrap();
    gate.tick(Instant::now());
    assert!(!told(&mut opened).await, "the login turned off ends no socket");
    // And from off, a passphrase set ends them.
    set_passphrase(gate.dir(), PASSPHRASE, Idle::After(30));
    gate.tick(Instant::now());
    assert!(told(&mut opened).await);
}

/// A socket of the router, over plain TCP, ends with the lock's close code
/// when the console locks, and the same handshake is refused after.
#[tokio::test]
async fn a_feed_socket_ends_when_its_session_does() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::{Error, Message as WsMessage};

    let (mut state, hash) = state_with(Some(Idle::After(30)));
    state.gateway = Gateway { most: Some(1), ..Gateway::default() }.start().await;
    let gate = state.login.clone();
    let hash = hash.unwrap();
    // Each door's sockets, over a listener of its own.
    let mut servers = Vec::new();
    let mut sockets = Vec::new();
    for (door, routes) in [(Door::Console, vec!["/ws/activity", "/ws/tools", "/ws/terminal", "/ws/chat"]), (Door::Swarm, vec!["/ws/swarm", "/ws/activity", "/ws/chat"])] {
        let app = match door {
            Door::Console => crate::server::router(state.clone()),
            Door::Swarm => crate::server::swarm_router(state.clone()),
        };
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        servers.push(tokio::spawn(async move { axum::serve(tcp, app.into_make_service_with_connect_info::<Peer>()).await }));
        sockets.extend(routes.into_iter().map(|route| (addr, route)));
    }
    for (addr, route) in sockets {
        let id = gate.open_session(&hash, console_login::lock_stamp(gate.lock_path())).unwrap();
        let handshake = |id: &str| {
            let mut req = format!("ws://{addr}{route}?token={T}").into_client_request().unwrap();
            req.headers_mut().insert(header::COOKIE, format!("{SESSION_COOKIE}={id}").parse().unwrap());
            req
        };
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(30), tokio_tungstenite::connect_async(handshake(&id)))
            .await
            .expect("the handshake within the deadline")
            .expect("the session opens the socket");
        // The socket is up: its first frame.
        let first = tokio::time::timeout(Duration::from_secs(30), socket.next()).await.expect("a first frame");
        assert!(matches!(first, Some(Ok(_))), "{route}: {first:?}");
        assert_eq!(gate.lock().status(), StatusCode::OK);
        let close = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(frame) = socket.next().await {
                if let Ok(WsMessage::Close(frame)) = frame {
                    return frame;
                }
            }
            None
        })
        .await
        .expect("the close within the deadline")
        .expect("a close frame");
        assert_eq!(u16::from(close.code), LOCK_CLOSE_CODE, "{route}");
        assert_eq!(close.reason.as_str(), "locked");
        match tokio_tungstenite::connect_async(handshake(&id)).await {
            Err(Error::Http(resp)) => assert_eq!(resp.status(), StatusCode::LOCKED, "{route}"),
            other => panic!("{route}: the ended session opens no socket: {:?}", other.map(|_| ())),
        }
    }
    for server in servers {
        server.abort();
    }
}

/// A terminal whose browser has stopped reading ends with its session as
/// any other does, and at once: what it sends after the lock takes no
/// control and types nothing. The task that writes to the browser waits in
/// its write then, and looks for the end between two writes alone.
#[tokio::test]
async fn a_browser_that_stopped_reading_types_nothing_once_its_session_has_ended() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let (state, mut typed) = AppState::stub();
    let hash = set_passphrase(state.login.dir(), PASSPHRASE, Idle::After(30));
    let gate = state.login.clone();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let app = crate::server::router(state.clone());
    let server = tokio::spawn(async move { axum::serve(tcp, app.into_make_service_with_connect_info::<Peer>()).await });

    let id = gate.open_session(&hash, console_login::lock_stamp(gate.lock_path())).unwrap();
    let mut req = format!("ws://{addr}/ws/terminal?token={T}").into_client_request().unwrap();
    req.headers_mut().insert(header::COOKIE, format!("{SESSION_COOKIE}={id}").parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(req).await.expect("the session opens the socket");
    assert!(matches!(socket.next().await, Some(Ok(_))), "it is up");
    // It writes, as the first console does.
    socket.send(WsMessage::binary(b"before".to_vec())).await.unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(30), typed.recv()).await.unwrap(), Some(b"before".to_vec()));

    // The browser reads nothing from here on, and the console writes until
    // no byte of it is taken any more: its last screen stays in the queue.
    let screen = bytes::Bytes::from(vec![b'x'; 1 << 20]);
    within(async {
        let mut looks = 0;
        while looks < 50 {
            if state.bridge.waiting() == 0 {
                state.bridge.publish(screen.clone());
                looks = 0;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
            looks += 1;
        }
    })
    .await;

    assert_eq!(gate.lock().status(), StatusCode::OK);
    // The socket's place among the consoles is free, though nothing of the
    // close was read.
    tokio::time::timeout(Duration::from_secs(30), async {
        while state.arbiter.is_writer(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the socket's end does not wait for its browser");
    let _ = socket.send(WsMessage::text(r#"{"t":"takeover"}"#)).await;
    let _ = socket.send(WsMessage::binary(b"after".to_vec())).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!state.arbiter.is_writer(1), "no control is taken");
    assert!(typed.try_recv().is_err(), "nothing is typed");
    server.abort();
}

/// Waits until a count has stood still for a while: what is written to a
/// browser that reads nothing waits by then.
async fn stands_still(count: &AtomicUsize) {
    within(async {
        let (mut last, mut looks) = (0, 0);
        while looks < 50 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            let now = count.load(Ordering::Relaxed);
            looks = if now == last && now > 0 { looks + 1 } else { 0 };
            last = now;
        }
    })
    .await;
}

/// What a browser sent, and the console had not read when the session ended,
/// is not acted on after it: here a takeover, which any console may ask for.
#[tokio::test]
async fn what_stands_in_a_socket_when_its_session_ends_is_not_acted_on() {
    use embra_common::open_port::{self, Held, Keeps, Places};
    use futures_util::{FutureExt, SinkExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tower::Layer;

    let keeps = Keeps { in_all: 8, of_one: 8, patience: Duration::from_secs(600) };
    let from: SocketAddr = "192.0.2.7:40000".parse().unwrap();
    for route in ["/ws/terminal", "/ws/chat"] {
        let (mut state, hash) = state_with(Some(Idle::After(30)));
        state.gateway = Gateway { most: Some(1), ..Gateway::default() }.start().await;
        let gate = state.login.clone();
        let (writer, _its_frames) = state.arbiter.connect();
        let id = gate.open_session(&hash.unwrap(), console_login::lock_stamp(gate.lock_path())).unwrap();
        let mut req = format!("ws://localhost:3345{route}?token={T}").into_client_request().unwrap();
        req.headers_mut().insert(header::COOKIE, format!("{SESSION_COOKIE}={id}").parse().unwrap());
        // A pipe: what is written to it wakes the task that reads it at
        // once, before the session's end wakes the one that ends it.
        let (theirs, ours) = tokio::io::duplex(1 << 16);
        let held = Held::over(ours, Places::new(keeps).take(from.ip()).unwrap(), keeps);
        let stage = held.stage();
        let app = axum::Extension(ConnectInfo(Peer(from))).layer(crate::server::router(state.clone()));
        tokio::spawn(open_port::serve(held, keeps, stage, app));
        let (mut socket, _) = tokio_tungstenite::client_async(req, theirs).await.expect("the session opens the socket");
        assert!(matches!(within(socket.next()).await, Some(Ok(_))), "{route}: it is up");

        socket.send(WsMessage::text(r#"{"t":"takeover"}"#)).now_or_never().expect("written at once").unwrap();
        assert_eq!(gate.lock().status(), StatusCode::OK);
        within(async { while let Some(Ok(_)) = socket.next().await {} }).await;
        assert!(state.arbiter.is_writer(writer), "{route}: the console that writes is the one it was");
    }
}

/// The chat's socket, whose browser takes nothing of a long conversation,
/// ends with its session too, and is no console from there on.
#[tokio::test]
async fn a_chat_whose_browser_stopped_reading_ends_with_its_session() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let (mut state, hash) = state_with(Some(Idle::After(30)));
    let gate = state.login.clone();
    let brain = Gateway::default();
    let said = brain.said.clone();
    state.gateway = brain.start().await;
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let app = crate::server::router(state.clone());
    let server = tokio::spawn(async move { axum::serve(tcp, app.into_make_service_with_connect_info::<Peer>()).await });
    let id = gate.open_session(&hash.unwrap(), console_login::lock_stamp(gate.lock_path())).unwrap();
    let mut req = format!("ws://{addr}/ws/chat?token={T}").into_client_request().unwrap();
    req.headers_mut().insert(header::COOKIE, format!("{SESSION_COOKIE}={id}").parse().unwrap());
    let (_unread, _) = tokio_tungstenite::connect_async(req).await.expect("the session opens the socket");
    stands_still(&said).await;
    assert!(state.arbiter.is_writer(1), "it is the console that writes");

    assert_eq!(gate.lock().status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(30), async {
        while state.arbiter.is_writer(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the socket's end does not wait for its browser");
    server.abort();
}

/// A feed that always has more to say, and counts it.
struct Endless(Arc<AtomicUsize>);

impl crate::ws_feed::Feed for Endless {
    async fn next(&mut self) -> Option<String> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Some("x".repeat(1 << 16))
    }
}

/// And a socket that shows a feed.
#[tokio::test]
async fn a_feed_whose_browser_takes_nothing_ends_with_its_session() {
    use axum::extract::ws::WebSocketUpgrade;

    let (state, hash) = state_with(Some(Idle::After(30)));
    let gate = state.login.clone();
    let id = gate.open_session(&hash.unwrap(), None).unwrap();
    let Admit::Pass(admission) = gate.admit(&cookies(Some(&id))) else { panic!("the session admits") };
    let said = Arc::new(AtomicUsize::new(0));
    let (done, mut ended) = tokio::sync::mpsc::channel(1);
    let shown = {
        let said = said.clone();
        async move |ws: WebSocketUpgrade| {
            ws.on_upgrade(move |socket| async move {
                crate::ws_feed::show(socket, admission, Vec::new(), Endless(said)).await;
                let _ = done.send(()).await;
            })
        }
    };
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(tcp, axum::Router::new().route("/feed", axum::routing::get(shown))).await });
    let (_unread, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/feed")).await.expect("the socket");
    stands_still(&said).await;
    assert!(ended.try_recv().is_err(), "it waits for its browser");

    assert_eq!(gate.lock().status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(30), ended.recv()).await.expect("and its end does not").unwrap();
    server.abort();
}

#[test]
fn the_pages_lock_has_no_password_hashing_crate() {
    let lock = include_str!("../../../embra-web-ui/Cargo.lock");
    assert!(lock.contains("name = \"embra-tools-core\""), "the page's lock is read");
    for package in ["argon2", "password-hash", "blake2"] {
        assert!(!lock.contains(&format!("name = \"{package}\"")), "the page carries {package}");
    }
}

#[test]
fn a_request_is_input_unless_it_reads() {
    for method in [Method::GET, Method::HEAD] {
        assert!(!is_input(&method), "{method}");
    }
    for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
        assert!(is_input(&method), "{method}");
    }
}
