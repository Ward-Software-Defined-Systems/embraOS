//! The console login on the web console: a session behind the token.
//!
//! The token (`access.rs`) says that a request comes from someone who has
//! the console's URL; the console passphrase says that the operator is at
//! the console now. While a passphrase is set (`embra_boot::console_login`),
//! every socket and every `/api/` route but the login's own wants a session:
//! the cookie [`SESSION_COOKIE`], which `POST /api/login` sets for the right
//! passphrase. A route that wants one answers 423 without it ([`LOCKED`]),
//! after the token's 401 and the origin's 403. The page and its assets are
//! served on the token alone: the page is what shows the login, and what the
//! display console reloads.
//!
//! The record is read at each request, as the theme is, and a session is
//! good for the passphrase and the lock stamp it was opened under: a
//! passphrase set, changed or turned off at any console, and a lock (`/lock`,
//! the page's Lock control), end every session at once. A keeper ([`keep`])
//! looks once a second, ends a session that had no input for the idle time,
//! and closes the sockets of every session that ended with
//! [`LOCK_CLOSE_CODE`]; once a passphrase is set it closes the sockets that
//! were opened while none was.
//!
//! Input is what the operator does: a terminal's typed bytes and its
//! takeover, a chat message or command, and any request that is not a read,
//! the page's activity ping (`POST /api/activity`) among them. A status
//! poll, a feed and a chat's attach are not: a page left open does not keep
//! itself open.
//!
//! A wrong passphrase is answered at once three times in a row from one
//! caller; after that each answer of that caller waits
//! (`embra_tools_core::login::wait_after`). A caller is an IPv4 address or an
//! IPv6 network (`embra_common::open_port::network_of`), so another address
//! of the network is no fresh start. The answers of one caller are checked
//! one after the other, a few of them wait at most ([`MAX_WAITING`]), and one
//! check runs at a time, also when nobody waits for it any more. No number
//! of wrong answers closes the login; a caller who has the console's URL and
//! the operator's address, or over IPv6 is on the operator's link, can keep
//! the few places taken for as long as it goes on. With no record, or the
//! login turned off, every request passes as it did before the login
//! existed.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use embra_boot::console_login::{self, Idle, Standing};
use embra_tools_core::login as passphrase;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::server::Peer;
use crate::state::AppState;

/// The session's cookie.
pub const SESSION_COOKIE: &str = "embra_session";
/// The close code of a socket that a lock or the idle time ended: one of the
/// codes RFC 6455 leaves to applications (4000 to 4999), after HTTP's 423.
pub const LOCK_CLOSE_CODE: u16 = 4423;
/// What a request that wants a session is told without one.
pub const LOCKED: &str = "embraOS web console: locked; log in with the console passphrase.\n";
/// What such a request is told when the record cannot be read. The consoles
/// stay locked and the boot menu's reset is the way back.
pub const UNREADABLE: &str = "embraOS web console: locked; the console login's record cannot be read. Restart the machine and choose \"Forget the console passphrase at this boot\" under Diagnostics in the boot menu.\n";
/// Sessions at most (a proposal of the plan of 2026-12-05, William's to
/// change): a login past it ends the session used least recently.
pub const MAX_SESSIONS: usize = 32;
/// Addresses whose wrong answers are counted, at most (a proposal, William's
/// to change): past it the address heard from least recently is forgotten.
pub const MAX_ADDRESSES: usize = 256;
/// Answers of one caller that wait to be checked, at most (an estimate,
/// William's to change): one more is told so at once.
pub const MAX_WAITING: usize = 4;
/// The largest body `POST /api/login` reads: a passphrase of
/// `embra_tools_core::login::MAX_BYTES` written as JSON, escapes and all.
pub const LOGIN_BODY_LIMIT: usize = 8 * 1024;
/// How often the keeper looks.
pub const KEEPER_TICK: Duration = Duration::from_secs(1);
/// How long the frame that closes a socket at the end of its session may
/// wait for a browser that takes nothing (an estimate, William's to change).
pub const CLOSE_WITHIN: Duration = Duration::from_secs(2);

/// The console login of this embra-web: where its record and its lock stamp
/// are, its sessions and the wrong answers it counts.
#[derive(Clone)]
pub struct Gate {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    lock_path: PathBuf,
    /// The record and the lock stamp as they last read: how the login stands
    /// while this process has no descriptor left to read them with.
    last: Mutex<(Standing, Option<String>)>,
    table: Mutex<Table>,
    /// Moved on when a passphrase is set: the sockets opened while none was
    /// hold a receiver, and end.
    open: watch::Sender<u64>,
    /// One check of a passphrase at a time, whoever asks. The check holds
    /// it, not the request: a client that goes away does not end its check.
    checking: Arc<tokio::sync::Mutex<()>>,
}

struct Table {
    sessions: Vec<Session>,
    tried: HashMap<IpAddr, Tried>,
    /// What the keeper saw last.
    seen: Seen,
}

struct Session {
    id: String,
    /// The hash of the passphrase it was opened with.
    hash: String,
    /// The lock stamp it was opened under.
    stamp: Option<String>,
    last_input: Instant,
    last_used: Instant,
    /// Dropped when the session ends: every socket it opened holds a
    /// receiver, which then reads the end.
    alive: watch::Sender<()>,
}

struct Tried {
    tries: passphrase::Tries,
    /// The last answer from this caller.
    last: Instant,
    /// The caller's answers are checked one after the other.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// The places of the answers that wait or are checked ([`MAX_WAITING`]).
    places: Arc<tokio::sync::Semaphore>,
}

/// What a request gets of the login.
pub enum Admit {
    Pass(Admission),
    /// A passphrase is set and the request has no live session.
    Locked,
    /// The record cannot be read.
    Unreadable,
}

/// A request the login let through: the session it came with, if one was
/// wanted, and how a socket it opens learns that it has to end.
#[derive(Clone)]
pub struct Admission {
    gate: Gate,
    session: Option<String>,
    end: End,
}

#[derive(Clone)]
enum End {
    /// The session's: ends when the session does.
    Session(watch::Receiver<()>),
    /// Admitted while no passphrase was set: ends when one is.
    Open(watch::Receiver<u64>),
}

impl Admission {
    /// The operator's input: the session's idle time starts again.
    pub fn touch(&self) {
        if let Some(id) = &self.session {
            self.gate.touch(id);
        }
    }

    /// Resolves when the socket has to end: its session ended, or a
    /// passphrase was set while none had been when it opened.
    pub async fn ended(&mut self) {
        match &mut self.end {
            // The session's sender never sends: only its drop is read.
            End::Session(rx) => while rx.changed().await.is_ok() {},
            End::Open(rx) => {
                let _ = rx.changed().await;
            }
        }
    }

    /// Whether it has ended by now. What a browser sent before stands in the
    /// socket still, and the task that reads it can be ahead of the one that
    /// ends it.
    pub fn is_over(&self) -> bool {
        match &self.end {
            End::Session(rx) => rx.has_changed().is_err(),
            End::Open(rx) => rx.has_changed().unwrap_or(true),
        }
    }
}

/// How the record stands, as far as a session cares: a session is good for
/// the hash it was opened with.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Unset,
    Off,
    Set(String),
    Unreadable,
}

impl Kind {
    fn of(standing: &Standing) -> Kind {
        match standing {
            Standing::Unset => Kind::Unset,
            Standing::Off { .. } => Kind::Off,
            Standing::Set { hash, .. } => Kind::Set(hash.clone()),
            Standing::Unreadable(_) => Kind::Unreadable,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    kind: Kind,
    stamp: Option<String>,
}

impl Gate {
    /// The login whose record is in `dir` (`console_login::DIR` in the OS)
    /// and whose lock stamp is at `lock_path`.
    pub fn new(dir: impl Into<PathBuf>, lock_path: impl Into<PathBuf>) -> Gate {
        let (dir, lock_path) = (dir.into(), lock_path.into());
        let (standing, stamp) = (console_login::read(&dir), console_login::lock_stamp(&lock_path));
        let seen = Seen { kind: Kind::of(&standing), stamp: stamp.clone() };
        Gate {
            inner: Arc::new(Inner {
                dir,
                lock_path,
                last: Mutex::new((standing, stamp)),
                table: Mutex::new(Table { sessions: Vec::new(), tried: HashMap::new(), seen }),
                open: watch::channel(0).0,
                checking: Arc::new(tokio::sync::Mutex::new(())),
            }),
        }
    }

    /// How the login stands now, or as it last read (`Inner::last`).
    pub fn standing(&self) -> Standing {
        let asked = console_login::ask(&self.inner.dir);
        let mut last = self.inner.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Ok(standing) = asked {
            last.0 = standing;
        }
        last.0.clone()
    }

    fn stamp(&self) -> Option<String> {
        let asked = console_login::ask_lock_stamp(&self.inner.lock_path);
        let mut last = self.inner.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Ok(stamp) = asked {
            last.1 = stamp;
        }
        last.1.clone()
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.inner.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The login's word on a request with these headers.
    pub fn admit(&self, headers: &HeaderMap) -> Admit {
        // Subscribed before the record is read: a passphrase set between the
        // two still ends a socket that is let in here as open.
        let open = self.inner.open.subscribe();
        match self.standing() {
            Standing::Unset | Standing::Off { .. } => Admit::Pass(Admission { gate: self.clone(), session: None, end: End::Open(open) }),
            Standing::Set { hash, idle, .. } => match self.session_of(headers, &hash, idle) {
                Some((id, alive)) => Admit::Pass(Admission { gate: self.clone(), session: Some(id), end: End::Session(alive) }),
                None => Admit::Locked,
            },
            Standing::Unreadable(_) => Admit::Unreadable,
        }
    }

    /// The live session among the request's session cookies: opened with
    /// this hash, under the lock stamp that stands, and with input within
    /// the idle time. The first that is, when several are sent.
    fn session_of(&self, headers: &HeaderMap, hash: &str, idle: Idle) -> Option<(String, watch::Receiver<()>)> {
        let stamp = self.stamp();
        let now = Instant::now();
        let mut table = self.table();
        for candidate in session_cookies(headers) {
            let Some(session) = table
                .sessions
                .iter_mut()
                .find(|s| crate::access::constant_time_eq(s.id.as_bytes(), candidate.as_bytes()))
            else {
                continue;
            };
            let within = idle.duration().is_none_or(|d| now.duration_since(session.last_input) < d);
            if session.hash == hash && session.stamp == stamp && within {
                session.last_used = now;
                return Some((session.id.clone(), session.alive.subscribe()));
            }
        }
        None
    }

    fn touch(&self, id: &str) {
        let now = Instant::now();
        if let Some(session) = self.table().sessions.iter_mut().find(|s| s.id == id) {
            session.last_input = now;
            session.last_used = now;
        }
    }

    /// A new session for the passphrase of this hash, under this stamp. Past
    /// [`MAX_SESSIONS`] the session used least recently ends.
    fn open_session(&self, hash: &str, stamp: Option<String>) -> anyhow::Result<String> {
        let id = crate::access::generate_token()?;
        let now = Instant::now();
        let mut table = self.table();
        while table.sessions.len() >= MAX_SESSIONS {
            let Some(oldest) = table.sessions.iter().enumerate().min_by_key(|(_, s)| s.last_used).map(|(i, _)| i) else {
                break;
            };
            table.sessions.swap_remove(oldest);
        }
        table.sessions.push(Session {
            id: id.clone(),
            hash: hash.to_string(),
            stamp,
            last_input: now,
            last_used: now,
            alive: watch::channel(()).0,
        });
        Ok(id)
    }

    /// The keeper's one look, at `now`: every session that no longer holds
    /// (another passphrase or none, another lock stamp, no input within the
    /// idle time) ends and its sockets are told; and once a passphrase is set
    /// where none was, the sockets opened without a session end too. Turning
    /// the login off ends no socket that has none: a first boot's "no login"
    /// leaves the console that answered it as it was.
    pub fn tick(&self, now: Instant) {
        let standing = self.standing();
        let seen = Seen { kind: Kind::of(&standing), stamp: self.stamp() };
        let idle = standing.idle().and_then(Idle::duration);
        let mut table = self.table();
        table.sessions.retain(|s| {
            seen.kind == Kind::Set(s.hash.clone()) && s.stamp == seen.stamp && idle.is_none_or(|d| now.duration_since(s.last_input) < d)
        });
        if matches!(seen.kind, Kind::Set(_)) && !matches!(table.seen.kind, Kind::Set(_)) {
            self.inner.open.send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        table.seen = seen;
    }

    /// The caller's turn, made on its first answer, and a place to wait for
    /// it in: none when [`MAX_WAITING`] of its answers wait already. Past
    /// [`MAX_ADDRESSES`] the caller heard from least recently is forgotten.
    fn turn_of(&self, from: IpAddr) -> Option<(Arc<tokio::sync::Mutex<()>>, tokio::sync::OwnedSemaphorePermit)> {
        let mut table = self.table();
        if !table.tried.contains_key(&from) && table.tried.len() >= MAX_ADDRESSES
            && let Some(oldest) = table.tried.iter().min_by_key(|(_, t)| t.last).map(|(ip, _)| *ip)
        {
            table.tried.remove(&oldest);
        }
        let tried = table.tried.entry(from).or_insert_with(|| Tried {
            tries: passphrase::Tries::default(),
            last: Instant::now(),
            turn: Arc::new(tokio::sync::Mutex::new(())),
            places: Arc::new(tokio::sync::Semaphore::new(MAX_WAITING)),
        });
        let place = tried.places.clone().try_acquire_owned().ok()?;
        Some((tried.turn.clone(), place))
    }

    /// When the caller's next answer may be checked: its last answer and
    /// the wait its wrong answers in a row earned.
    fn not_before(&self, from: IpAddr) -> Instant {
        match self.table().tried.get(&from) {
            Some(tried) => tried.last + tried.tries.wait(),
            None => Instant::now(),
        }
    }

    fn answered(&self, from: IpAddr, right: bool) {
        if let Some(tried) = self.table().tried.get_mut(&from) {
            if right {
                tried.tries.succeeded();
            } else {
                tried.tries.failed();
            }
            tried.last = Instant::now();
        }
    }

    /// A passphrase typed at a login page, from this address.
    pub async fn log_in(&self, from: IpAddr, typed: String) -> Response {
        let hash = match self.standing() {
            Standing::Set { hash, .. } => hash,
            Standing::Unset | Standing::Off { .. } => {
                return answer(StatusCode::CONFLICT, "No passphrase is set on this machine: the console is open.");
            }
            Standing::Unreadable(_) => return crate::access::refusal(StatusCode::LOCKED, UNREADABLE),
        };
        let from = embra_common::open_port::network_of(from);
        let Some((turn, place)) = self.turn_of(from) else {
            return answer(StatusCode::TOO_MANY_REQUESTS, "Too many answers from this address wait to be checked. Try again in a moment.");
        };
        let turn = turn.lock_owned().await;
        tokio::time::sleep_until(self.not_before(from)).await;
        let checking = self.inner.checking.clone().lock_owned().await;
        // From here on nothing ends the check but its end: a client that goes
        // away drops this future, and the thread goes on. So the thread holds
        // the locks and counts the answer, and a caller that asks and leaves
        // has one check running and its wrong answers counted like any other.
        let (gate, checked) = (self.clone(), hash.clone());
        let right = tokio::task::spawn_blocking(move || {
            let right = passphrase::verify(&typed, &checked);
            gate.answered(from, right);
            drop((checking, turn, place));
            right
        })
        .await
        .unwrap_or(false);
        if !right {
            return answer(StatusCode::FORBIDDEN, "That is not the console passphrase.");
        }
        // Read again: a passphrase changed at another console meanwhile is
        // not opened with the old one.
        let stamp = self.stamp();
        if Kind::of(&self.standing()) != Kind::Set(hash.clone()) {
            return answer(StatusCode::CONFLICT, "The console login changed at another console meanwhile: log in again.");
        }
        match self.open_session(&hash, stamp) {
            Ok(id) => (
                StatusCode::OK,
                [(header::SET_COOKIE, session_cookie(&id)), (header::CACHE_CONTROL, "no-store".to_string())],
                Json(json!({ "ok": true })),
            )
                .into_response(),
            Err(e) => answer(StatusCode::INTERNAL_SERVER_ERROR, &format!("No session could be opened: {e}")),
        }
    }

    /// Every console locks: a new lock stamp, and this embra-web's sessions
    /// end at once rather than at the keeper's next look.
    pub fn lock(&self) -> Response {
        if !matches!(self.standing(), Standing::Set { .. }) {
            return answer(
                StatusCode::CONFLICT,
                "No passphrase is set on this machine, so there is nothing to lock with: /login set sets one.",
            );
        }
        match console_login::lock_now(&self.inner.lock_path) {
            Ok(_) => {
                self.tick(Instant::now());
                ([(header::CACHE_CONTROL, "no-store")], Json(json!({ "ok": true }))).into_response()
            }
            Err(e) => answer(StatusCode::INTERNAL_SERVER_ERROR, &format!("The lock could not be written: {e}")),
        }
    }
}

/// The `embra_session` values of the `Cookie` headers, in their order.
fn session_cookies(headers: &HeaderMap) -> Vec<String> {
    let prefix = format!("{SESSION_COOKIE}=");
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter_map(|c| c.strip_prefix(prefix.as_str()))
        .map(str::to_string)
        .collect()
}

/// The session's cookie: the token cookie's attributes, and no expiry of
/// its own (the idle time ends it here).
pub fn session_cookie(id: &str) -> String {
    format!("{SESSION_COOKIE}={id}; Path=/; Secure; HttpOnly; SameSite=Strict")
}

/// The frame that closes a socket the login ended.
pub fn lock_close() -> Message {
    Message::Close(Some(CloseFrame { code: LOCK_CLOSE_CODE, reason: Utf8Bytes::from_static("locked") }))
}

fn answer(status: StatusCode, error: &str) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(json!({ "ok": false, "error": error }))).into_response()
}

/// Whether a request is the operator's input: anything but a read.
pub fn is_input(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD)
}

/// The layer over every socket and every `/api/` route but the login's.
pub async fn require_session(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    match st.login.admit(req.headers()) {
        Admit::Pass(admission) => {
            if is_input(req.method()) {
                admission.touch();
            }
            req.extensions_mut().insert(admission);
            next.run(req).await
        }
        Admit::Locked => crate::access::refusal(StatusCode::LOCKED, LOCKED),
        Admit::Unreadable => crate::access::refusal(StatusCode::LOCKED, UNREADABLE),
    }
}

/// `GET /api/login`: how the login stands, and whether this browser may see
/// the console (`open`): no passphrase, the login off, or a live session.
pub async fn api_login_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let standing = st.login.standing();
    let login = match &standing {
        Standing::Unset => "none",
        Standing::Off { .. } => "off",
        Standing::Set { .. } => "set",
        Standing::Unreadable(_) => "unreadable",
    };
    let open = matches!(st.login.admit(&headers), Admit::Pass(_));
    let idle_minutes = standing.idle().map(Idle::minutes);
    ([(header::CACHE_CONTROL, "no-store")], Json(json!({ "login": login, "open": open, "idle_minutes": idle_minutes })))
        .into_response()
}

#[derive(Deserialize)]
struct LoginBody {
    passphrase: String,
}

/// `POST /api/login`: `{"passphrase": "…"}`. 200 with the session's cookie
/// for the right passphrase, 403 for a wrong one, 409 when none is set or it
/// changed meanwhile, 423 when the record cannot be read.
pub async fn api_login_post(State(st): State<AppState>, ConnectInfo(Peer(peer)): ConnectInfo<Peer>, body: Bytes) -> Response {
    let Ok(LoginBody { passphrase: typed }) = serde_json::from_slice::<LoginBody>(&body) else {
        return answer(StatusCode::BAD_REQUEST, "The request carries no passphrase.");
    };
    st.login.log_in(peer.ip(), typed).await
}

/// `POST /api/lock`: every console locks. Wants a session, as every route
/// but the login's: a lock from someone who has the URL and not the
/// passphrase would let them lock the operator out again and again.
pub async fn api_lock(State(st): State<AppState>) -> Response {
    st.login.lock()
}

/// `POST /api/activity`: the page's ping on the operator's keys, pointer and
/// touch. The layer has counted it as input; nothing else is done.
pub async fn api_activity() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[cfg(test)]
impl Gate {
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.inner.dir
    }

    pub(crate) fn lock_path(&self) -> &std::path::Path {
        &self.inner.lock_path
    }

    pub(crate) fn session_count(&self) -> usize {
        self.table().sessions.len()
    }

    /// Whether a passphrase is checked at this moment.
    pub(crate) fn checks_now(&self) -> bool {
        self.inner.checking.try_lock().is_err()
    }

    /// The wrong answers in a row counted for the caller at this address.
    pub(crate) fn wrong_in_a_row(&self, from: IpAddr) -> u32 {
        self.table().tried.get(&embra_common::open_port::network_of(from)).map_or(0, |t| t.tries.wrong_in_a_row)
    }
}

#[cfg(test)]
pub(crate) mod tests;

/// The keeper: [`Gate::tick`] once a second for the process's life.
pub async fn keep(gate: Gate) {
    let mut every = tokio::time::interval(KEEPER_TICK);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let now = every.tick().await;
        gate.tick(now);
    }
}
