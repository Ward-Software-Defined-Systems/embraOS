//! The swarm in the brain's service (embraOS-Epoch-Swarm, experimental).
//!
//! - `/swarm` on a console and the swarm page's controls: both become one
//!   action, planned and carried out by the same code (`swarm::command`,
//!   `swarm::act`) on the brain's hub ([`Desk`]).
//! - The session an instance works in while its epoch's work goes on: the
//!   brain moves every console into the epoch's session when the work
//!   begins here, and back when its operator pauses it ([`Mover`]). No
//!   console asks for such a move, so every console is told of it on the
//!   bus the mirror shares (`mirror::BusEvent::Session`).
//! - What a console may not do meanwhile: a member's console sends no
//!   message on to the intelligence ([`hold`]), and no console leaves the
//!   epoch's session ([`held`]).

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Mutex, RwLock};
use tonic::Status;
use tracing::{info, warn};

use embra_common::proto::brain::{conversation_request, conversation_response, ConversationRequest, ConversationResponse, SwarmCommandRequest, SwarmCommandResponse, SystemMessage, SystemMessageType};

use super::mirror::{MirrorBus, Moved};
use super::slash::SlashTurn;
use super::turn_gate::{Holder, TurnGate};
use super::{check_session_provider, PendingSessionDelete, ServiceCtx};
use crate::brain::Message;
use crate::db::WardsonDbClient;
use crate::network::Reply;
use crate::sessions::{EpochTag, SessionManager, SessionState};
use crate::swarm::act::{self, Deps, Done, Paths};
use crate::swarm::command::{self, Action, Facts, Invites, NotAForm};
use crate::swarm::hub::{Hub, Seat};
use crate::swarm::{texts, Off, Pause, Place, Role, Standing, SESSION_PREFIX};

/// What `/swarm` works on, from a console's stream or from the swarm
/// page's call: the brain's hub and the service's own state.
pub(super) struct Desk<'a> {
    pub(super) hub: &'a Hub,
    pub(super) db: &'a Arc<WardsonDbClient>,
    pub(super) sessions: &'a Arc<RwLock<SessionManager>>,
    pub(super) paths: &'a Paths,
}

impl Desk<'_> {
    /// The epoch this instance is in as far as the brain knows, while the
    /// service says nothing: what the hub kept of it, or after a restart
    /// of the brain the newest session of an epoch that is not over. A
    /// pause that session records is the brain's again from here on.
    async fn kept(&self) -> Option<Place> {
        if let Some(place) = self.hub.kept() {
            return Some(place);
        }
        let store = self.sessions.read().await.store();
        let metas = store.list().await.ok()?;
        let tag = metas
            .into_iter()
            .filter(|meta| meta.state != SessionState::Deleted)
            .filter_map(|meta| {
                let at = meta.last_active;
                meta.epoch.filter(|tag| tag.ended.is_none()).map(|tag| (at, tag))
            })
            .max_by_key(|(at, _)| *at)
            .map(|(_, tag)| tag)?;
        if tag.paused {
            self.hub.set_paused_here(true);
        }
        Some(Place { epoch: tag.id, role: tag.role })
    }

    /// One action, planned where the swarm stands and carried out.
    pub(super) async fn run(&self, action: &Action, sealed: bool) -> Reply {
        let Desk { hub, db, paths, .. } = self;
        let settings = crate::config::load_config(db).await.ok().and_then(|cfg| cfg.swarm).unwrap_or_default();
        let standing = hub.standing();
        let invites = hub.invites();
        let kept = match (&standing, action) {
            (Standing::Off(Off::Away(_)), Action::Pause | Action::Resume | Action::Leave(_)) => self.kept().await,
            _ => None,
        };
        let facts = Facts { standing: &standing, sealed, paused_here: hub.paused_here(), settings: &settings, invites: &invites, kept: kept.as_ref() };
        let planned = match command::plan(action, &facts) {
            Ok(planned) => planned,
            Err(reply) => return reply,
        };
        let deps = Deps { hub, db, paths };
        match act::carry_out(planned, action.word(), &deps).await {
            Done::Said(reply) => reply,
            Done::Form { name, goal, bound } => act::form(&deps, &name, &goal, bound, None).await,
            // The soul is asked before a charter is answered; that judgment is
            // the commit after this one.
            Done::Accept(_) => Reply::refusal("Not run: /swarm accept. This build does not ask the soul about a charter yet, and no charter is answered without it."),
            Done::Pause(paused) => match standing.place().cloned().or(kept) {
                Some(place) => self.pause_here(&place, paused).await,
                None => Reply::refusal("Not run: /swarm pause. This instance is in no epoch."),
            },
        }
    }

    /// The operator's own pause of this instance's swarm turns, set or
    /// lifted. It is the brain's: the service is told by the brain's
    /// report, when it answers. It is kept on the epoch's session, where a
    /// brain that starts again finds it.
    ///
    /// A pause holds from this moment, whether or not it could be
    /// recorded. A resume is recorded first: lifted in memory alone, the
    /// brain that starts next would hold work its operator released. It
    /// is refused under another provider than the epoch's session began
    /// with: the turns would be saved into a session they cannot extend.
    async fn pause_here(&self, place: &Place, paused: bool) -> Reply {
        let session = session_of(self.hub, place);
        let store = self.sessions.read().await.store();
        if paused {
            self.hub.set_paused_here(true);
            let recorded = store.retag_epoch(&session, |tag| tag.paused = true).await;
            let mut text = format!(
                "This instance's swarm turns are paused: it stays a member of epoch {} and takes no work until /swarm resume. {}",
                place.epoch,
                if self.hub.link().is_some() { "The others are told." } else { "The others are told once the swarm service answers again." }
            );
            if self.hub.in_turn() {
                text.push_str(" The turn that runs now is not cut short: /stop ends it.");
            }
            if let Err(why) = recorded {
                text.push_str(&format!(" The pause could not be recorded ({why}): a brain that starts again takes the work up."));
            }
            return Reply::said(text);
        }
        match store.session_exists(&session).await {
            Ok(true) => {
                if let Err((of_session, active)) = check_session_provider(self.db, &session).await {
                    return Reply::refusal(format!("Not run: /swarm resume. {}", texts::other_provider(&session, &of_session, &active)));
                }
                if let Err(why) = store.retag_epoch(&session, |tag| tag.paused = false).await {
                    return Reply::refusal(format!("Not run: /swarm resume. The epoch's session '{session}' could not be written ({why}); try again."));
                }
            }
            // No turn of the epoch ran here yet: nothing records the pause.
            Ok(false) => {}
            Err(why) => return Reply::refusal(format!("Not run: /swarm resume. The epoch's session '{session}' could not be checked ({why}); try again.")),
        }
        self.hub.set_paused_here(false);
        Reply::said(format!("This instance takes up the work of epoch {} again.", place.epoch))
    }

    /// The swarm page's request: the same forms, in fields. Its form for
    /// an epoch gives the bound and the machines with it: each is set
    /// first, as the form of its own that it is, and the first that is
    /// refused is the answer.
    pub(super) async fn answer(&self, request: SwarmCommandRequest, sealed: bool) -> SwarmCommandResponse {
        let answer = |reply: Reply| SwarmCommandResponse { text: reply.text, refused: reply.refused, started: false };
        if request.verb.trim() == "form" {
            let names: Vec<String> = request.names.iter().map(|name| name.trim().to_string()).filter(|name| !name.is_empty()).collect();
            let mut first = Vec::new();
            if request.number > 0 {
                first.push(Action::Bound(Some(request.number)));
            }
            if !names.is_empty() {
                first.push(Action::Invite(Invites::Clear));
                first.push(Action::Invite(Invites::Add(names)));
            }
            for action in first {
                let reply = self.run(&action, sealed).await;
                if reply.refused {
                    return answer(reply);
                }
            }
        }
        match command::from_request(&request) {
            Ok(action) => answer(self.run(&action, sealed).await),
            Err(NotAForm(why)) => answer(Reply::refusal(format!("{why}."))),
        }
    }
}

/// Whether this instance's soul is sealed: what forming an epoch and
/// answering a charter need.
pub(super) async fn sealed(db: &WardsonDbClient) -> bool {
    crate::learning::seal_state(db).await == crate::learning::SealState::Sealed
}

/// `/swarm` typed at a console.
pub(super) async fn handle_swarm_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, ctx: &ServiceCtx) -> Option<SlashTurn> {
    let paths = Paths::in_force();
    let desk = Desk { hub: &ctx.swarm, db: &ctx.db, sessions: &ctx.session_mgr, paths: &paths };
    let reply = match command::parse(args) {
        Ok(action) => desk.run(&action, sealed(&ctx.db).await).await,
        Err(NotAForm(why)) => Reply::refusal(format!("{why}.\n{}", command::USAGE)),
    };
    let kind = if reply.refused { SystemMessageType::Error } else { SystemMessageType::Info };
    say(tx, kind, reply.text).await;
    None
}

async fn say(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, kind: SystemMessageType, content: String) {
    let _ = tx
        .send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::System(SystemMessage { content, msg_type: kind as i32 })) }))
        .await;
}

/// The session of the epoch this instance is in: the one the brain is
/// seated in, or the one the epoch's id names.
fn session_of(hub: &Hub, place: &Place) -> String {
    hub.seat().filter(|seat| seat.epoch == place.epoch).map_or_else(|| place.session(), |seat| seat.session)
}

// ----- what is held while an epoch's work goes on here

/// The commands a member's console is not run while its epoch's work goes
/// on: each starts a turn of the operator's own. The commands that would
/// take the console out of the epoch's session are held on every instance
/// ([`held`]); every other command runs.
const HELD_FOR_A_MEMBER: [&str; 2] = ["/continue", "/feedback-loop"];

/// A console's request, at a member of an epoch whose work goes on.
/// `Some` is the request when it goes on to the loop; `None` when it was
/// held here, with the sentence that says so.
///
/// While the epoch runs a member's turns are the swarm's: a message typed
/// at its console is not sent on to the intelligence. A message that
/// answers a question the console was asked is no message to the
/// intelligence, and passes: a provider's setup step, a restore's
/// confirmation. An attach passes, and so does every command but those
/// that start a turn. The gate follows the service's word: a service that
/// does not answer holds nothing.
pub(super) async fn hold(req: ConversationRequest, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, ctx: &ServiceCtx) -> Option<ConversationRequest> {
    let Standing::Running(place) = ctx.swarm.standing() else { return Some(req) };
    if place.role != Role::Member {
        return Some(req);
    }
    let held = match &req.request_type {
        Some(conversation_request::RequestType::UserMessage(_)) => {
            ctx.pending_key_setup.lock().await.is_none() && ctx.pending_openai_compat_setup.lock().await.is_none() && ctx.pending_backup_restore.lock().await.is_none()
        }
        Some(conversation_request::RequestType::SlashCommand(command)) => HELD_FOR_A_MEMBER.contains(&command.command.trim()),
        Some(conversation_request::RequestType::SessionAttach(_)) | None => false,
    };
    if !held {
        return Some(req);
    }
    say(tx, SystemMessageType::Info, texts::member_gate(&place.epoch)).await;
    None
}

/// Why a command that takes this instance's consoles out of its epoch's
/// session is not run, when it is not: while the epoch's work goes on
/// here, a new session, a switch, a close and a session's deletion wait
/// for `/swarm pause`. The epoch's own session is not deleted while the
/// instance is in the epoch at all, paused or not.
pub(super) fn held(hub: &Hub, command: &str, args: &str) -> Option<String> {
    let standing = hub.standing();
    let (place, running) = match &standing {
        Standing::Running(place) => (place, true),
        Standing::Paused(place, _) => (place, false),
        _ => return None,
    };
    let session = session_of(hub, place);
    match command {
        "/new" | "/switch" | "/close" if running => Some(texts::held(command, &place.epoch, &session)),
        "/sessions" => {
            let mut words = args.split_whitespace();
            match (words.next(), words.next()) {
                (Some("delete"), Some(_)) if running => Some(texts::held("/sessions delete", &place.epoch, &session)),
                (Some("delete"), Some(name)) if name == session => Some(texts::held_own_session(&place.epoch, &session)),
                _ => None,
            }
        }
        _ => None,
    }
}

// ----- the session an instance works in

/// The pause before a move that could not be made is tried again.
pub(super) const MOVE_RETRY: Duration = Duration::from_secs(5);

/// Follows where the swarm stands and keeps the brain's consoles in the
/// session that goes with it. One runs for the life of the brain.
///
/// - The epoch's work goes on here ([`Standing::Running`]): the consoles
///   are in the epoch's session, `epoch-<id>`, which is made the first
///   time. Once they are, the brain is seated (`Hub::seat`), and swarm
///   turns run.
/// - Its operator paused this instance ([`Pause::Here`]): the consoles
///   are back in the session they came from.
/// - Anything else: no seat. A pause of the whole epoch leaves the
///   consoles where they are, and the session commands free.
///
/// Every move is made under the turn gate: no turn runs across one, and a
/// turn that runs is waited for.
#[derive(Clone)]
pub(super) struct Mover {
    pub(super) hub: Arc<Hub>,
    pub(super) db: Arc<WardsonDbClient>,
    pub(super) sessions: Arc<RwLock<SessionManager>>,
    pub(super) gate: Arc<TurnGate>,
    pub(super) bus: Arc<MirrorBus>,
    pub(super) pending_session_delete: Arc<Mutex<Option<PendingSessionDelete>>>,
    /// The timezone the brain started with, for a status line when the
    /// configuration cannot be read.
    pub(super) config_tz: String,
    /// The pause before a move that could not be made is tried again
    /// ([`MOVE_RETRY`]; a test's own).
    pub(super) retry: Duration,
}

impl Mover {
    pub(super) async fn follow(self) {
        let mut standing = self.hub.subscribe();
        // The first of a run of failures is said, to the log and to the consoles.
        let mut failing = false;
        loop {
            let now = standing.borrow_and_update().clone();
            match self.settle(&now).await {
                Ok(()) => {
                    failing = false;
                    if standing.changed().await.is_err() {
                        return;
                    }
                }
                Err(why) => {
                    if !failing {
                        warn!("swarm: the consoles were not moved ({why}); it is tried again until it can be");
                        self.bus.notice(SystemMessageType::Warning, format!("The swarm could not move this instance to the session of its epoch: {why}. No swarm turn runs here until it can; it is tried again until then."));
                    }
                    failing = true;
                    tokio::select! {
                        changed = standing.changed() => {
                            if changed.is_err() {
                                return;
                            }
                        }
                        () = tokio::time::sleep(self.retry) => {}
                    }
                }
            }
        }
    }

    /// Brings the consoles to where `standing` has them.
    pub(super) async fn settle(&self, standing: &Standing) -> Result<(), String> {
        match standing {
            Standing::Running(place) => self.enter(place).await,
            Standing::Paused(place, Pause::Here) => self.step_out(place).await,
            Standing::Off(_) | Standing::Idle | Standing::Forming | Standing::Invited | Standing::Paused(_, Pause::Epoch) | Standing::Ended(_) => {
                self.hub.set_seat(None);
                Ok(())
            }
        }
    }

    /// The status line a console's status bar reads, with `session`.
    async fn status_line(&self, session: Option<&str>) -> String {
        let cfg = crate::config::load_config(&self.db).await.ok();
        let name = cfg.as_ref().map_or("Embra", |cfg| cfg.name.as_str());
        let tz = cfg.as_ref().map_or(self.config_tz.as_str(), |cfg| cfg.timezone.as_str());
        let model = match cfg.as_ref() {
            Some(cfg) => super::display_model_for(&cfg.api_provider, cfg),
            None => crate::provider::anthropic::DEFAULT_DISPLAY_NAME.to_string(),
        };
        super::operational_status_line(name, session.unwrap_or("<none>"), tz, &model)
    }

    /// The epoch's work goes on here: the consoles go into its session,
    /// and the brain is seated.
    async fn enter(&self, place: &Place) -> Result<(), String> {
        let _pass = self.gate.enter(Holder::Move).await;
        // Asked for when the work began; a turn that ran meanwhile was
        // waited for, and it may be so no longer.
        if self.hub.standing() != Standing::Running(place.clone()) {
            return Ok(());
        }
        let session = place.session();
        let (store, active) = {
            let mgr = self.sessions.read().await;
            (mgr.store(), mgr.active_session.clone())
        };
        let exists = store.session_exists(&session).await.map_err(|why| format!("session '{session}' could not be checked ({why})"))?;
        let tag = if exists { store.get_meta(&session).await.map_err(|why| format!("session '{session}' could not be read ({why})"))?.and_then(|meta| meta.epoch) } else { None };
        // Its operator paused this instance, and a brain before this one
        // was told: the pause holds. The standing follows, and that is
        // settled next.
        if tag.as_ref().is_some_and(|tag| tag.paused) {
            self.hub.set_paused_here(true);
            return Ok(());
        }
        if active.as_deref() == Some(session.as_str()) {
            if tag.as_ref().is_some_and(|tag| tag.role != place.role) {
                let _ = store.retag_epoch(&session, |tag| tag.role = place.role).await;
            }
            self.hub.set_seat(Some(Seat { epoch: place.epoch.clone(), session }));
            return Ok(());
        }
        // The session is extended by the provider it began under, and by
        // no other: this instance stands back until its operator is on
        // that provider again.
        if exists && let Err((of_session, of_brain)) = check_session_provider(&self.db, &session).await {
            self.hub.set_paused_here(true);
            let _ = store.retag_epoch(&session, |tag| tag.paused = true).await;
            let why = texts::other_provider(&session, &of_session, &of_brain);
            warn!("swarm: the work of epoch {} is not taken up: {why}", place.epoch);
            self.bus.notice(SystemMessageType::Warning, format!("The work of epoch {} goes on, and this instance does not take it up: its swarm turns are paused. {why}", place.epoch));
            return Ok(());
        }
        // A deletion that waits for its reason was begun in the session
        // the consoles leave: its turn would run in this one.
        if let Some(flow) = self.pending_session_delete.lock().await.take() {
            self.bus.notice(SystemMessageType::Info, format!("Session delete flow for '{}' cancelled: this instance moves to the session of its epoch.", flow.name));
        }
        // Where the consoles go back to: where they are now, unless that
        // is an epoch's own session.
        let came_from = active.clone().filter(|name| !name.starts_with(SESSION_PREFIX));
        let history = if exists {
            store
                .retag_epoch(&session, |tag| {
                    tag.role = place.role;
                    if came_from.is_some() {
                        tag.came_from = came_from.clone();
                    }
                })
                .await
                .map_err(|why| format!("session '{session}' could not be written ({why})"))?;
            store.reattach(&session).await.map_err(|why| format!("session '{session}' could not be attached ({why})"))?
        } else {
            let tag = EpochTag { id: place.epoch.clone(), role: place.role, came_from, ended: None, paused: false };
            store.create_for_epoch(tag).await.map_err(|why| format!("session '{session}' could not be made ({why})"))?;
            Vec::new()
        };
        if let Some(previous) = &active {
            let _ = store.detach(previous).await;
        }
        self.sessions.write().await.active_session = Some(session.clone());
        crate::activity::emit(crate::activity::Event::SessionAttached { name: session.clone() });
        self.hub.set_seat(Some(Seat { epoch: place.epoch.clone(), session: session.clone() }));
        info!(target: "sessions", session = %session, epoch = %place.epoch, "the consoles are in the epoch's session");
        let status = self.status_line(Some(&session)).await;
        self.bus.moved(Moved { why: texts::seated(place, &session, exists), session: Some(session), history, status });
        Ok(())
    }

    /// Its operator paused this instance: the consoles go back to the
    /// session they came from.
    async fn step_out(&self, place: &Place) -> Result<(), String> {
        self.hub.set_seat(None);
        let _pass = self.gate.enter(Holder::Move).await;
        if self.hub.standing() != Standing::Paused(place.clone(), Pause::Here) {
            return Ok(());
        }
        let session = place.session();
        let (store, active) = {
            let mgr = self.sessions.read().await;
            (mgr.store(), mgr.active_session.clone())
        };
        // The consoles are elsewhere already: a pause that was set while
        // the service was away, or before the brain was seated.
        if active.as_deref() != Some(session.as_str()) {
            return Ok(());
        }
        let came_from = store.get_meta(&session).await.ok().flatten().and_then(|meta| meta.epoch).and_then(|tag| tag.came_from);
        let _ = store.detach(&session).await;
        self.back(&session, came_from, texts::stepped_out(&place.epoch)).await;
        Ok(())
    }

    /// The consoles leave `from` for the session they came from, when it
    /// can be attached: it is there, not deleted, and under the active
    /// provider. They are in no session otherwise, and are told how to get
    /// into one.
    async fn back(&self, from: &str, came_from: Option<String>, why: String) {
        let store = self.sessions.read().await.store();
        let mut returned: Option<(String, Vec<Message>)> = None;
        if let Some(name) = came_from
            && store.session_exists(&name).await.unwrap_or(false)
            && check_session_provider(&self.db, &name).await.is_ok()
            && let Ok(history) = store.reattach(&name).await
        {
            returned = Some((name, history));
        }
        match returned {
            Some((name, history)) => {
                self.sessions.write().await.active_session = Some(name.clone());
                crate::activity::emit(crate::activity::Event::SessionAttached { name: name.clone() });
                info!(target: "sessions", session = %name, left = %from, "the consoles are back in the session they came from");
                let status = self.status_line(Some(&name)).await;
                self.bus.moved(Moved { why: format!("{why} Its consoles are back in session '{name}'."), session: Some(name), history, status });
            }
            None => {
                self.sessions.write().await.clear_active(from);
                info!(target: "sessions", left = %from, "the consoles are in no session");
                let status = self.status_line(None).await;
                self.bus.moved(Moved { why: format!("{why} No session is attached now: /switch <name> or /new <name>."), session: None, history: Vec::new(), status });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::hub::test_support::{FakeLink, event};
    use embra_common::proto::swarm as wire;
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{method, path};

    /// A database that holds one configuration document and takes what is
    /// written to it.
    async fn config_store() -> (wiremock::MockServer, WardsonDbClient, Arc<Mutex<serde_json::Value>>) {
        let server = wiremock::MockServer::start().await;
        let stored = Arc::new(Mutex::new(serde_json::json!({
            "_id": "config", "name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "phase2", "created_at": "", "version": "test",
            "kg_temporal_window_secs": 1800, "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50, "api_provider": "anthropic"
        })));
        let read = stored.clone();
        wiremock::Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(move |_: &wiremock::Request| wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": *read.lock().unwrap()}))).mount(&server).await;
        wiremock::Mock::given(method("GET")).and(path("/config.system")).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": {}}))).mount(&server).await;
        let written = stored.clone();
        wiremock::Mock::given(method("POST"))
            .and(path("/config.system/docs"))
            .respond_with(move |request: &wiremock::Request| {
                *written.lock().unwrap() = serde_json::from_slice(&request.body).unwrap();
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": {"_id": "config"}}))
            })
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        (server, db, stored)
    }

    fn idle_hub() -> (Arc<Hub>, Arc<FakeLink>) {
        let hub = Hub::new();
        let link = FakeLink::new(0);
        hub.up(link.clone());
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(wire::Snapshot { seq: 1, phase: wire::Phase::Idle as i32, this: Some(wire::ThisMachine { id: vec![1; 32], name: "atlas".into(), ..Default::default() }), ..Default::default() })) });
        hub.told(event(2, wire::watch_event::Change::Peer(wire::FoundPeer { id: vec![7; 32], name: "boreas".into(), reach: Some(wire::Endpoint { ip: vec![10, 33, 46, 11], scope: 0, port: 3347 }), open: true, ..Default::default() })));
        (hub, link)
    }

    /// The swarm page's form for an epoch is one request: its bound and
    /// its machines are set as the forms of their own that they are, then
    /// the epoch is formed, and the service is handed all of it. A request
    /// that is refused on the way says why and forms nothing; a form the
    /// command does not have is refused with its sentence.
    #[tokio::test]
    async fn the_pages_form_sets_the_bound_and_the_machines_and_forms_the_epoch() {
        let (_server, db, stored) = config_store().await;
        let db = Arc::new(db);
        let sessions = Arc::new(RwLock::new(SessionManager::new((*db).clone())));
        let dir = std::env::temp_dir().join(format!("embra-brain-swarm-rpc-{}", std::process::id()));
        let paths = Paths { settings: dir.join("settings"), known: dir.join("known") };
        let (hub, link) = idle_hub();
        let desk = Desk { hub: &hub, db: &db, sessions: &sessions, paths: &paths };
        let form = |names: &[&str], number: u32| SwarmCommandRequest { verb: "form".into(), names: names.iter().map(|name| name.to_string()).collect(), name: "survey".into(), text: "Map the three archives.".into(), number, confirmed: false };

        // Without a bound: nothing is formed, and the page is told what is missing.
        let reply = desk.answer(form(&["boreas"], 0), true).await;
        assert!(reply.refused && reply.text.starts_with("Not run: /swarm form. An epoch bounds the swarm turns each instance runs in an hour"), "{}", reply.text);
        // A machine that is no machine: refused at its own form, before the epoch's.
        let reply = desk.answer(form(&["two^words"], 20), true).await;
        assert!(reply.refused && reply.text.starts_with("Not run: /swarm invite. A machine is named as /swarm peers shows it"), "{}", reply.text);
        // An instance whose soul is not sealed forms nothing.
        let reply = desk.answer(form(&["boreas"], 20), false).await;
        assert_eq!((reply.refused, reply.text.as_str()), (true, "Not run: /swarm form. An epoch is formed by an instance whose soul is sealed."));
        assert!(link.controls.lock().unwrap().is_empty(), "the service was not asked");

        let reply = desk.answer(form(&["boreas", "10.33.46.20"], 20), true).await;
        assert!(!reply.refused && !reply.started && reply.text.starts_with("The epoch \"survey\" is being formed: 2 machines are called."), "{}", reply.text);
        assert_eq!(stored.lock().unwrap()["swarm"]["bound"], 20, "the bound is the operator's setting from now on");
        let controls = link.controls.lock().unwrap().clone();
        let Some(wire::control_request::Control::Form(sent)) = controls[0].control.clone() else { panic!("{controls:?}") };
        assert_eq!((sent.name.as_str(), sent.goal.as_str(), sent.bound, sent.invite.len()), ("survey", "Map the three archives.", 20, 2));

        let reply = desk.answer(SwarmCommandRequest { verb: "status".into(), ..Default::default() }, true).await;
        assert_eq!((reply.refused, reply.text.as_str()), (true, "/swarm has no form \"status\"."));
        let reply = desk.answer(SwarmCommandRequest::default(), true).await;
        assert!(!reply.refused && reply.text.starts_with("embraOS-Epoch-Swarm (experimental) is on. This instance is called atlas"), "{}", reply.text);
        // A charter is not answered before the soul is asked.
        hub.told(event(3, wire::watch_event::Change::Epoch(wire::EpochChange { phase: wire::Phase::Invited as i32, ..Default::default() })));
        let reply = desk.answer(SwarmCommandRequest { verb: "accept".into(), ..Default::default() }, true).await;
        assert!(reply.refused && reply.text.starts_with("Not run: /swarm accept."), "{}", reply.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ----- the session an instance works in, and what is held meanwhile

    use super::super::mirror::{self, BusEvent};
    use super::super::turn_gate::Turns;
    use super::super::{console_request, trigger_refusal, ActBudget, BrainGrpcService, KeySetupStep, BRAIN_HELP};
    use crate::db::mem::MemDb;
    use crate::provider::ProviderKind;
    use crate::swarm::hub::test_support::hub_in_epoch;
    use crate::swarm::view::test_support::running;
    use embra_common::proto::brain::{SessionAttach, SlashCommand, UserMessage};
    use embra_common::proto::brain::brain_service_server::BrainService;

    /// The epoch of the hub's test support, as it is shown, and its session.
    const EPOCH: &str = "3f9a1c2e77b0";
    const SESSION: &str = "epoch-3f9a1c2e77b0";

    fn config(provider: &str) -> serde_json::Value {
        serde_json::json!({
            "_id": "config", "name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "phase2", "created_at": "", "version": "test",
            "kg_temporal_window_secs": 1800, "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50, "api_provider": provider
        })
    }

    /// A brain with a database of its own, in the epoch of the hub's test
    /// support: its consoles in session `main`, which holds one exchange.
    struct Brain {
        _server: wiremock::MockServer,
        mem: MemDb,
        db: Arc<WardsonDbClient>,
        sessions: Arc<RwLock<SessionManager>>,
        hub: Arc<Hub>,
        link: Arc<FakeLink>,
        mover: Mover,
        paths: Paths,
        /// The bus from the brain's start, for what was put on it.
        events: tokio::sync::broadcast::Receiver<BusEvent>,
    }

    /// One console's stream: what the bus sends it.
    struct Console {
        frames: mpsc::Receiver<Result<ConversationResponse, Status>>,
        _shown: mirror::Shown,
    }

    fn word(frame: ConversationResponse) -> String {
        match frame.response_type {
            Some(conversation_response::ResponseType::System(system)) => {
                let kind = match SystemMessageType::try_from(system.msg_type) {
                    Ok(SystemMessageType::TranscriptReset) => "reset",
                    Ok(SystemMessageType::Reconnection) => "row",
                    Ok(SystemMessageType::Info) => "info",
                    Ok(SystemMessageType::Warning) => "warning",
                    Ok(SystemMessageType::Error) => "error",
                    _ => "system",
                };
                format!("{kind}:{}", system.content)
            }
            Some(conversation_response::ResponseType::ModeChange(mode)) => format!("status:{}", mode.message),
            other => format!("{other:?}"),
        }
    }

    impl Console {
        /// What the console is sent up to the first frame that begins with
        /// `last`, a word a frame. The deadline is one no loaded machine
        /// reaches when the frame comes.
        async fn through(&mut self, last: &str) -> Vec<String> {
            let mut words = Vec::new();
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(120), self.frames.recv()).await.expect("the frame comes").expect("the stream is up").expect("a frame");
                words.push(word(frame));
                if words.last().is_some_and(|word| word.starts_with(last)) {
                    return words;
                }
            }
        }
    }

    /// What one request of a console's is answered with, a word a frame.
    async fn answered(ctx: &ServiceCtx, request: conversation_request::RequestType) -> Vec<String> {
        let (tx, mut frames) = mpsc::channel(256);
        let stop = ctx.turns.stop.subscribe();
        console_request(ConversationRequest { request_type: Some(request) }, &tx, ctx, "UTC", "", &stop).await;
        drop(tx);
        let mut words = Vec::new();
        while let Some(frame) = frames.recv().await {
            words.push(word(frame.expect("a frame")));
        }
        words
    }

    fn message(text: &str) -> conversation_request::RequestType {
        conversation_request::RequestType::UserMessage(UserMessage { content: text.to_string(), timestamp: None, attachment_ids: Vec::new(), file_paths: Vec::new() })
    }

    fn typed(command: &str, args: &str) -> conversation_request::RequestType {
        conversation_request::RequestType::SlashCommand(SlashCommand { command: command.to_string(), args: args.to_string() })
    }

    impl Brain {
        /// As member `me` of the epoch: 0 leads it.
        async fn in_epoch(me: u32) -> Brain {
            let (hub, link) = hub_in_epoch(me);
            Brain::with(hub, link).await
        }

        async fn with(hub: Arc<Hub>, link: Arc<FakeLink>) -> Brain {
            let (server, mem, db) = MemDb::start().await;
            mem.put("config.system", config("anthropic"));
            let db = Arc::new(db);
            let mut manager = SessionManager::new((*db).clone());
            let store = manager.store();
            store.create("main").await.unwrap();
            store.append_turn("main", &[Message::user("hello"), Message::assistant("hi")], None, None).await.unwrap();
            manager.active_session = Some("main".to_string());
            let sessions = Arc::new(RwLock::new(manager));
            let bus = MirrorBus::new();
            let events = bus.subscribe();
            let mover = Mover { hub: hub.clone(), db: db.clone(), sessions: sessions.clone(), gate: TurnGate::new(), bus, pending_session_delete: Arc::new(tokio::sync::Mutex::new(None)), config_tz: "UTC".to_string(), retry: Duration::from_millis(20) };
            let dir = std::env::temp_dir().join(format!("embra-brain-swarm-mover-{}-{}", std::process::id(), server.address().port()));
            let paths = Paths { settings: dir.join("settings"), known: dir.join("known") };
            Brain { _server: server, mem, db, sessions, hub, link, mover, paths, events }
        }

        /// The same machine after its brain started again: what is on
        /// disk, and nothing the brain before it kept in memory.
        async fn started_again(&self, hub: Arc<Hub>, link: Arc<FakeLink>) -> Brain {
            let (server, mem, db) = MemDb::start().await;
            for collection in ["config.system", "sessions.main.meta", "sessions.main.history", &format!("sessions.{SESSION}.meta"), &format!("sessions.{SESSION}.history")] {
                for doc in self.mem.docs(collection) {
                    mem.put(collection, doc);
                }
            }
            let db = Arc::new(db);
            let sessions = Arc::new(RwLock::new(SessionManager::new((*db).clone())));
            let bus = MirrorBus::new();
            let events = bus.subscribe();
            let mover = Mover { hub: hub.clone(), db: db.clone(), sessions: sessions.clone(), gate: TurnGate::new(), bus, pending_session_delete: Arc::new(tokio::sync::Mutex::new(None)), config_tz: "UTC".to_string(), retry: Duration::from_millis(20) };
            Brain { _server: server, mem, db, sessions, hub, link, mover, paths: self.paths.clone(), events }
        }

        fn console(&self) -> Console {
            let (tx, frames) = mpsc::channel(256);
            Console { frames, _shown: mirror::Shown::start(Arc::new(self.mover.bus.outlet()), self.mover.bus.subscribe(), tx) }
        }

        /// A console's stream of this brain's service.
        fn ctx(&self) -> ServiceCtx {
            ServiceCtx {
                db: self.db.clone(),
                session_mgr: self.sessions.clone(),
                in_turn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                pending_provider: Arc::new(tokio::sync::Mutex::new(None)),
                pending_key_setup: Arc::new(tokio::sync::Mutex::new(None)),
                pending_openai_compat_setup: Arc::new(tokio::sync::Mutex::new(None)),
                pending_session_delete: self.mover.pending_session_delete.clone(),
                pending_backup_restore: Arc::new(tokio::sync::Mutex::new(None)),
                license: super::super::license::Gate::without_a_text(),
                login: Arc::new(super::super::login::Flow::nowhere()),
                turns: Turns { gate: self.mover.gate.clone(), stop: Arc::new(tokio::sync::watch::channel(0u64).0) },
                mirror: Arc::new(self.mover.bus.outlet()),
                swarm: self.hub.clone(),
            }
        }

        /// `/swarm <line>` at a console of an instance whose soul is sealed.
        async fn swarm(&self, line: &str) -> Reply {
            Desk { hub: &self.hub, db: &self.db, sessions: &self.sessions, paths: &self.paths }.run(&command::parse(line).unwrap(), true).await
        }

        /// Brings the consoles to where the swarm stands now.
        async fn settle(&self) {
            self.mover.settle(&self.hub.standing()).await.unwrap();
        }

        async fn active(&self) -> Option<String> {
            self.sessions.read().await.active_session.clone()
        }

        async fn tag(&self) -> Option<EpochTag> {
            let store = self.sessions.read().await.store();
            store.get_meta(SESSION).await.unwrap().and_then(|meta| meta.epoch)
        }

        async fn state(&self, session: &str) -> SessionState {
            let store = self.sessions.read().await.store();
            store.get_meta(session).await.unwrap().expect("the session is there").state
        }

        /// What was put on the bus since it was last asked, a word an event.
        fn on_the_bus(&mut self) -> Vec<String> {
            let mut words = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                words.push(match event {
                    BusEvent::Session(moved) => format!("session:{}", moved.session.as_deref().unwrap_or("-")),
                    BusEvent::Notice { text, .. } => format!("notice:{text}"),
                    other => format!("{other:?}"),
                });
            }
            words
        }

        /// The service stops answering, as the brain's loop folds it.
        fn service_away(&self) {
            self.hub.down();
        }

        /// The service answers again, and says the epoch's work goes on.
        fn service_back(&self, me: u32) {
            self.hub.up(self.link.clone());
            self.hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(running(me))) });
        }
    }

    fn status_of(session: &str) -> String {
        format!("status:Operational — Name: Embra — Session: {session} — TZ: ")
    }

    /// When the work of an epoch begins on an instance, the brain moves
    /// every console into the epoch's session, which it makes: each is
    /// replayed that session, shown its name, and told what the epoch
    /// makes of the console. The session says which epoch it is of, what
    /// this instance is in it and where its consoles came from; the brain
    /// is seated, and nothing moves a second time. A member's own pause
    /// brings every console back to the session it came from, with that
    /// session's history, and its resume takes them into the epoch's
    /// again. The pause is the brain's own: the service is asked nothing.
    #[tokio::test]
    async fn joining_moves_every_console_to_the_epochs_session() {
        let mut brain = Brain::in_epoch(1).await;
        let (mut first, mut second) = (brain.console(), brain.console());
        assert_eq!(brain.hub.seat(), None);
        brain.settle().await;

        assert_eq!(brain.active().await.as_deref(), Some(SESSION));
        assert_eq!(brain.hub.seat(), Some(Seat { epoch: EPOCH.into(), session: SESSION.into() }));
        assert_eq!(brain.tag().await, Some(EpochTag { id: EPOCH.into(), role: Role::Member, came_from: Some("main".into()), ended: None, paused: false }));
        assert_eq!((brain.state(SESSION).await, brain.state("main").await), (SessionState::Active, SessionState::Detached));
        let begun = format!(
            "info:Epoch {EPOCH} has begun, and this instance is a member of it. Its consoles are in the epoch's session '{SESSION}' while the epoch's work goes on here: its turns are the swarm's, and a message typed here is not sent on. /swarm pause gives this console back, /swarm leave leaves the epoch."
        );
        for console in [&mut first, &mut second] {
            let told = console.through("info:").await;
            assert_eq!(told.len(), 3, "{told:?}");
            assert_eq!(told[0], format!("reset:{SESSION}"));
            assert!(told[1].starts_with(&status_of(SESSION)), "{}", told[1]);
            assert_eq!(told[2], begun);
        }
        assert_eq!(brain.on_the_bus(), [format!("session:{SESSION}")]);
        brain.settle().await;
        assert!(brain.on_the_bus().is_empty(), "the consoles are where the epoch has them");

        // The operator's own pause: every console is back where it came from.
        let paused = brain.swarm("pause").await;
        assert_eq!(paused.text, format!("This instance's swarm turns are paused: it stays a member of epoch {EPOCH} and takes no work until /swarm resume. The others are told."));
        assert!(brain.hub.paused_here() && brain.tag().await.unwrap().paused);
        assert_eq!(brain.hub.standing(), Standing::Paused(Place { epoch: EPOCH.into(), role: Role::Member }, Pause::Here));
        brain.settle().await;
        assert_eq!((brain.active().await.as_deref(), brain.hub.seat()), (Some("main"), None));
        assert_eq!((brain.state(SESSION).await, brain.state("main").await), (SessionState::Detached, SessionState::Active));
        for console in [&mut first, &mut second] {
            let told = console.through("info:").await;
            assert_eq!(told[..3], ["reset:main".to_string(), "row:[user] hello".to_string(), "row:[assistant] hi".to_string()], "{told:?}");
            assert!(told[3].starts_with(&status_of("main")), "{}", told[3]);
            assert_eq!(told[4], format!("info:This instance's swarm turns are paused by its operator; it stays a member of epoch {EPOCH}. Its consoles are back in session 'main'."));
            assert_eq!(told.len(), 5);
        }

        // And its resume: into the epoch's session again.
        assert_eq!(brain.swarm("resume").await.text, format!("This instance takes up the work of epoch {EPOCH} again."));
        assert!(!brain.hub.paused_here() && !brain.tag().await.unwrap().paused);
        brain.settle().await;
        assert_eq!((brain.active().await.as_deref(), brain.hub.seat().map(|seat| seat.session)), (Some(SESSION), Some(SESSION.to_string())));
        assert_eq!(brain.tag().await.unwrap().came_from.as_deref(), Some("main"));
        let told = first.through("info:").await;
        assert_eq!(told[0], format!("reset:{SESSION}"));
        assert_eq!(told[2], format!("info:This instance takes up the work of epoch {EPOCH}: its consoles are in the epoch's session '{SESSION}' again."));
        assert!(brain.link.controls.lock().unwrap().is_empty(), "the service was asked nothing");
    }

    /// The leader's consoles go into the epoch's session too, and are told
    /// what it makes of them: what the members send arrives there, and the
    /// operator's messages go to the intelligence as always. A session
    /// delete that waited for its reason in the session they leave is
    /// cancelled, and said to be.
    #[tokio::test]
    async fn the_leaders_consoles_are_in_the_epochs_session_while_it_runs() {
        let brain = Brain::in_epoch(0).await;
        let mut console = brain.console();
        *brain.mover.pending_session_delete.lock().await = Some(PendingSessionDelete { name: "notes".to_string(), phase: super::super::DeleteFlowPhase::AwaitingReason });
        brain.settle().await;
        assert_eq!(brain.tag().await.map(|tag| tag.role), Some(Role::Leader));
        assert!(brain.mover.pending_session_delete.lock().await.is_none());
        let told = console.through("info:Epoch").await;
        assert_eq!(told[0], "info:Session delete flow for 'notes' cancelled: this instance moves to the session of its epoch.");
        assert_eq!(
            told.last().unwrap(),
            &format!("info:Epoch {EPOCH} has begun, and this instance leads it. Its consoles are in the epoch's session '{SESSION}' while the epoch's work goes on: what its members send arrives here, and what you type goes to the intelligence as always. /swarm shows where the epoch stands.")
        );
        // The leader's console is its operator's: a message goes on.
        let ctx = brain.ctx();
        let (tx, _frames) = mpsc::channel(4);
        assert!(hold(ConversationRequest { request_type: Some(message("where do we stand?")) }, &tx, &ctx).await.is_some());
    }

    /// While the work of its epoch goes on, a member's turns are the
    /// swarm's: a message typed at its console is answered with why it was
    /// not sent on, and so is a command that starts a turn. Every other
    /// command runs. What would take the consoles out of the epoch's
    /// session is held with its own sentence, and nothing of it is done.
    /// A message that answers a question the console was asked is none to
    /// the intelligence, and passes. The gate is the standing's: a member
    /// that paused, an epoch that is paused, a service that does not
    /// answer hold no message.
    #[tokio::test]
    async fn a_members_console_takes_no_message_while_its_epoch_runs_and_its_commands_still_run() {
        let brain = Brain::in_epoch(1).await;
        brain.mem.put("soul.invariant", serde_json::json!({"_id": "soul"}));
        brain.settle().await;
        let ctx = brain.ctx();
        let gate = format!(
            "info:Your message was not sent on: this instance is a member of epoch {EPOCH}, and its turns are the swarm's until the epoch ends. /swarm pause gives this console back, /swarm leave leaves the epoch, and /stop ends the turn that runs."
        );
        assert_eq!(answered(&ctx, message("what do you see?")).await, [gate.as_str()]);
        assert_eq!(answered(&ctx, typed("/continue", "")).await, [gate.as_str()]);
        assert_eq!(answered(&ctx, typed("/feedback-loop", "")).await, [gate.as_str()]);

        assert_eq!(answered(&ctx, typed("/help", "")).await, [format!("info:{BRAIN_HELP}")]);
        let listed = answered(&ctx, typed("/sessions", "")).await;
        assert!(listed[0].contains(&format!("  {SESSION} [epoch] [Active]")) && listed[0].contains("  main [Detached]"), "{listed:?}");
        let standing = answered(&ctx, typed("/swarm", "")).await;
        assert!(standing[0].starts_with(&format!("info:This instance is a member of epoch {EPOCH} \"survey\".")), "{standing:?}");

        let held = |command: &str| format!("info:Not run: {command}. This instance works in epoch {EPOCH}, in its session '{SESSION}'; /swarm pause first.");
        assert_eq!(answered(&ctx, typed("/new", "notes")).await, [held("/new")]);
        assert_eq!(answered(&ctx, typed("/switch", "main")).await, [held("/switch")]);
        assert_eq!(answered(&ctx, typed("/close", "")).await, [held("/close")]);
        assert_eq!(answered(&ctx, typed("/sessions", "delete main")).await, [held("/sessions delete")]);
        assert_eq!(brain.active().await.as_deref(), Some(SESSION));
        assert!(!brain.mem.has("sessions.notes.meta") && ctx.pending_session_delete.lock().await.is_none());
        assert_eq!(brain.state(SESSION).await, SessionState::Active);

        // An answer to a question the console was asked passes.
        let (tx, mut frames) = mpsc::channel(4);
        let asked = |text: &str| ConversationRequest { request_type: Some(message(text)) };
        *ctx.pending_key_setup.lock().await = Some(KeySetupStep::Key(ProviderKind::Gemini));
        assert!(hold(asked("a key"), &tx, &ctx).await.is_some());
        *ctx.pending_key_setup.lock().await = None;
        assert!(hold(asked("a message"), &tx, &ctx).await.is_none());
        assert_eq!(word(frames.recv().await.unwrap().unwrap()), gate);
        // An attach is no message.
        assert!(hold(ConversationRequest { request_type: Some(conversation_request::RequestType::SessionAttach(SessionAttach { session_name: String::new(), mirror: false })) }, &tx, &ctx).await.is_some());

        // Its operator's own pause, a pause of the epoch, a service that is away: nothing is held.
        brain.hub.set_paused_here(true);
        assert!(hold(asked("a message"), &tx, &ctx).await.is_some());
        brain.hub.set_paused_here(false);
        let mut paused = running(1);
        paused.seq = 20;
        paused.phase = wire::Phase::Paused as i32;
        brain.hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(paused)) });
        assert!(hold(asked("a message"), &tx, &ctx).await.is_some());
        brain.service_back(1);
        assert!(hold(asked("a message"), &tx, &ctx).await.is_none());
        brain.service_away();
        assert!(hold(asked("a message"), &tx, &ctx).await.is_some());
    }

    /// A member's operator holds its own instance's swarm turns whether or
    /// not the swarm service answers. While it does not, nothing is held
    /// at the console, and `/swarm pause` is still taken: it is kept on
    /// the epoch's session, and holds when the service answers again and
    /// says the work goes on. A brain that starts again while the service
    /// is away knows its epoch by that session, and one that starts again
    /// once it answers finds the pause there before it takes any work up.
    /// Leaving is said to the others and waits for the service.
    #[tokio::test]
    async fn a_pause_works_while_the_service_is_away() {
        let brain = Brain::in_epoch(1).await;
        brain.settle().await;
        brain.service_away();
        assert!(matches!(brain.hub.standing(), Standing::Off(Off::Away(_))));
        assert_eq!(super::held(&brain.hub, "/switch", "main"), None, "a service that does not answer holds nothing");

        let left = brain.swarm("leave").await;
        assert!(left.refused && left.text.starts_with(&format!("Not run: /swarm leave. An instance leaves epoch {EPOCH} by saying so to its other members, through the swarm service, which does not answer")), "{}", left.text);
        let paused = brain.swarm("pause").await;
        assert_eq!(paused.text, format!("This instance's swarm turns are paused: it stays a member of epoch {EPOCH} and takes no work until /swarm resume. The others are told once the swarm service answers again."));
        assert!(brain.tag().await.unwrap().paused);
        assert!(brain.swarm("pause").await.text.starts_with("This instance's swarm turns are paused already"));

        // The service answers again: the work goes on, and not here.
        brain.service_back(1);
        assert_eq!(brain.hub.standing(), Standing::Paused(Place { epoch: EPOCH.into(), role: Role::Member }, Pause::Here));
        brain.settle().await;
        assert_eq!((brain.active().await.as_deref(), brain.hub.seat()), (Some("main"), None));

        // A brain that starts again while the service is away: its epoch is the one its session names.
        let (fresh, link) = (Hub::new(), FakeLink::new(1));
        let again = brain.started_again(fresh.clone(), link.clone()).await;
        assert_eq!(fresh.kept(), None);
        assert!(again.swarm("pause").await.text.starts_with("This instance's swarm turns are paused already"), "the session's record is the brain's again");
        assert!(fresh.paused_here());
        assert_eq!(again.swarm("resume").await.text, format!("This instance takes up the work of epoch {EPOCH} again."));
        assert!(!fresh.paused_here() && !again.tag().await.unwrap().paused);
        assert!(again.swarm("pause").await.text.ends_with("The others are told once the swarm service answers again."));

        // And one that starts again once the service answers: the pause is found before any work is taken up.
        let (hub, link) = hub_in_epoch(1);
        let later = again.started_again(hub.clone(), link).await;
        assert_eq!(hub.standing(), Standing::Running(Place { epoch: EPOCH.into(), role: Role::Member }), "the brain that started knows of no pause yet");
        later.settle().await;
        assert!(hub.paused_here() && hub.seat().is_none());
        assert_eq!(later.active().await, None, "no console was moved");
        assert_eq!(hub.standing(), Standing::Paused(Place { epoch: EPOCH.into(), role: Role::Member }, Pause::Here));
    }

    /// An instance stays on the provider it began an epoch with: the
    /// epoch's session is extended by that provider's turns and no
    /// other's. A resume under another provider is refused with the way
    /// back, and the pause stays. When the epoch's work is taken up for
    /// everyone and this instance is on another provider, it stands back:
    /// its swarm turns are paused, on record, and every console is told
    /// why; no console is moved.
    #[tokio::test]
    async fn an_epochs_session_is_taken_up_under_the_provider_it_began_with_and_no_other() {
        let mut brain = Brain::in_epoch(1).await;
        brain.settle().await;
        assert!(!brain.swarm("pause").await.refused);
        brain.settle().await;
        assert_eq!(brain.active().await.as_deref(), Some("main"));
        brain.mem.put("config.system", config("gemini"));
        brain.on_the_bus();

        let refused = brain.swarm("resume").await;
        let why = format!("The epoch's session '{SESSION}' was recorded under anthropic, and the active provider is gemini: an instance stays on the provider it began an epoch with. /close, then /provider anthropic, then /swarm resume.");
        assert_eq!((refused.refused, refused.text), (true, format!("Not run: /swarm resume. {why}")));
        assert!(brain.hub.paused_here() && brain.tag().await.unwrap().paused);

        // The pause is lifted behind the brain's back (a record a brain before it left unpaused).
        let store = brain.sessions.read().await.store();
        store.retag_epoch(SESSION, |tag| tag.paused = false).await.unwrap();
        brain.hub.set_paused_here(false);
        brain.settle().await;
        assert!(brain.hub.paused_here() && brain.tag().await.unwrap().paused && brain.hub.seat().is_none());
        assert_eq!(brain.active().await.as_deref(), Some("main"));
        assert_eq!(brain.on_the_bus(), [format!("notice:The work of epoch {EPOCH} goes on, and this instance does not take it up: its swarm turns are paused. {why}")]);

        // Back on the provider the epoch began with.
        brain.mem.put("config.system", config("anthropic"));
        assert!(!brain.swarm("resume").await.refused);
        brain.settle().await;
        assert_eq!(brain.active().await.as_deref(), Some(SESSION));
    }

    /// What is held, by where the swarm stands. While the epoch's work
    /// goes on here, on a leader as on a member: a new session, a switch,
    /// a close and any session's deletion. While this instance is in the
    /// epoch and no work goes on here (its own pause, the epoch's): its
    /// own session's deletion alone. In no epoch, or once it is over:
    /// nothing. The three calls a page makes for a session answer the
    /// same sentence as a failed precondition.
    #[tokio::test]
    async fn what_takes_the_consoles_out_of_a_running_epochs_session_is_held() {
        let own = |command: &str| Some(format!("Not run: {command}. This instance works in epoch {EPOCH}, in its session '{SESSION}'; /swarm pause first."));
        for me in [0, 1] {
            let (hub, _link) = hub_in_epoch(me);
            for (command, args) in [("/new", "notes"), ("/switch", "main"), ("/close", "")] {
                assert_eq!(held(&hub, command, args), own(command), "{command} as member {me}");
            }
            assert_eq!(held(&hub, "/sessions", "delete main"), own("/sessions delete"));
            assert_eq!(held(&hub, "/sessions", &format!("delete {SESSION}")), own("/sessions delete"));
            for (command, args) in [("/sessions", ""), ("/sessions", "restore main"), ("/sessions", "delete"), ("/help", ""), ("/swarm", "pause"), ("/status", ""), ("/attach", "x")] {
                assert_eq!(held(&hub, command, args), None, "{command} {args}");
            }
        }

        let (hub, link) = hub_in_epoch(1);
        let its_own = Some(format!("Not run: /sessions delete. Session '{SESSION}' is the session of epoch {EPOCH}, which this instance is in: it is deleted like any other once the epoch is over."));
        let mut epoch_paused = running(1);
        epoch_paused.seq = 20;
        epoch_paused.phase = wire::Phase::Paused as i32;
        for paused_by_the_leader in [false, true] {
            if paused_by_the_leader {
                hub.set_paused_here(false);
                hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(epoch_paused.clone())) });
            } else {
                hub.set_paused_here(true);
            }
            assert!(matches!(hub.standing(), Standing::Paused(..)));
            for (command, args) in [("/new", "notes"), ("/switch", "main"), ("/close", ""), ("/sessions", "delete main")] {
                assert_eq!(held(&hub, command, args), None, "{command} {args}");
            }
            assert_eq!(held(&hub, "/sessions", &format!("delete {SESSION}")), its_own);
        }
        let mut over = running(1);
        over.seq = 30;
        over.phase = wire::Phase::Ended as i32;
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(over)) });
        assert_eq!(held(&hub, "/sessions", &format!("delete {SESSION}")), None, "once the epoch is over its session is like any other");
        assert_eq!(held(&hub, "/new", "notes"), None);
        drop(link);

        // The unary calls.
        let brain = Brain::in_epoch(0).await;
        brain.settle().await;
        let mut service = BrainGrpcService::new((*brain.db).clone(), "UTC".to_string(), String::new(), mpsc::channel(1).1);
        service.swarm = brain.hub.clone();
        service.session_manager = brain.sessions.clone();
        use embra_common::proto::brain::{CloseSessionRequest, CreateSessionRequest, SwitchSessionRequest};
        let refused = service.create_session(tonic::Request::new(CreateSessionRequest { name: "notes".into() })).await.unwrap_err();
        assert_eq!((refused.code(), refused.message()), (tonic::Code::FailedPrecondition, own("/new").unwrap().as_str()));
        let refused = service.switch_session(tonic::Request::new(SwitchSessionRequest { name: "main".into() })).await.unwrap_err();
        assert_eq!((refused.code(), refused.message()), (tonic::Code::FailedPrecondition, own("/switch").unwrap().as_str()));
        let refused = service.close_session(tonic::Request::new(CloseSessionRequest {})).await.unwrap_err();
        assert_eq!((refused.code(), refused.message()), (tonic::Code::FailedPrecondition, own("/close").unwrap().as_str()));
        assert_eq!(brain.active().await.as_deref(), Some(SESSION));
        assert!(!brain.mem.has("sessions.notes.meta"));
    }

    /// A console that attaches while this instance works in an epoch is in
    /// the epoch's session, whichever session it names: it is replayed
    /// that one and told why. No briefing is started there, however long
    /// the session was idle: its turns are the swarm's. And a reminder or
    /// a job that asks for a turn gets none meanwhile, with the reason.
    #[tokio::test]
    async fn an_attach_lands_in_the_epochs_session_and_no_turn_of_the_brains_own_starts_there() {
        let brain = Brain::in_epoch(1).await;
        brain.mem.put("soul.invariant", serde_json::json!({"_id": "soul"}));
        brain.settle().await;
        // The epoch's session holds a turn, and was idle for a day.
        let store = brain.sessions.read().await.store();
        store.append_turn(SESSION, &[Message::user("[Swarm task 0.4 from atlas] Map the east wing."), Message::assistant("Mapped.")], None, None).await.unwrap();
        let mut meta = brain.mem.docs(&format!("sessions.{SESSION}.meta")).remove(0);
        meta["last_active"] = serde_json::json!((chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339());
        brain.mem.put(&format!("sessions.{SESSION}.meta"), meta);

        let ctx = brain.ctx();
        let told = answered(&ctx, conversation_request::RequestType::SessionAttach(SessionAttach { session_name: "main".to_string(), mirror: false })).await;
        assert_eq!(told[..3], [format!("reset:{SESSION}"), "row:[user] [Swarm task 0.4 from atlas] Map the east wing.".to_string(), "row:[assistant] Mapped.".to_string()], "{told:?}");
        assert_eq!(told[3], format!("row:Session '{SESSION}' attached (2 messages restored)"));
        assert!(told[4].starts_with(&status_of(SESSION)), "{}", told[4]);
        assert_eq!(told[5], format!("info:Not run: the attach of session 'main'. This instance works in epoch {EPOCH}, in its session '{SESSION}'; /swarm pause first."));
        assert_eq!(told.len(), 6, "no briefing follows: {told:?}");
        assert_eq!(brain.active().await.as_deref(), Some(SESSION));
        {
            let manager = brain.sessions.read().await;
            assert!(manager.pending_resume_briefing.is_none() && !manager.briefing_attempt_recent(SESSION, Duration::from_secs(3600)), "no briefing was decided on");
        }
        // The same console, naming no session or the epoch's own: told nothing of a held attach.
        let told = answered(&ctx, conversation_request::RequestType::SessionAttach(SessionAttach { session_name: String::new(), mirror: false })).await;
        assert!(told.len() == 5 && !told.iter().any(|word| word.contains("Not run")), "{told:?}");

        let refusal = trigger_refusal(&ctx, &mut ActBudget::new()).await;
        assert_eq!(refusal.as_deref(), Some("this instance works in epoch 3f9a1c2e77b0, and its turns are the swarm's meanwhile"));
        brain.hub.set_paused_here(true);
        assert_eq!(trigger_refusal(&ctx, &mut ActBudget::new()).await, None, "a paused member's turns are its operator's");
    }

    /// A move that cannot be made is tried again, and nothing is seated
    /// meanwhile: no swarm turn runs in a session the brain could not
    /// make. The first failure of a run of them is said to the consoles,
    /// and the others are not.
    #[tokio::test]
    async fn a_move_that_fails_is_said_once_and_tried_again() {
        let mut brain = Brain::in_epoch(1).await;
        brain.mem.fail(&format!("sessions.{SESSION}.meta"), true);
        let failed = brain.mover.settle(&brain.hub.standing()).await.unwrap_err();
        assert!(failed.starts_with(&format!("session '{SESSION}' could not be checked (")), "{failed}");
        assert_eq!((brain.hub.seat(), brain.active().await.as_deref()), (None, Some("main")));

        // The deadlines are ones no loaded machine reaches when the thing waited for comes.
        let following = tokio::spawn(brain.mover.clone().follow());
        let tried = brain.mem.refused();
        tokio::time::timeout(Duration::from_secs(120), async {
            while brain.mem.refused() < tried + 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the move is tried again while the database refuses");
        let said = brain.on_the_bus();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with(&format!("notice:The swarm could not move this instance to the session of its epoch: session '{SESSION}' could not be checked (")), "{}", said[0]);
        assert!(said[0].ends_with("No swarm turn runs here until it can; it is tried again until then."), "{}", said[0]);
        assert_eq!(brain.hub.seat(), None);

        brain.mem.fail(&format!("sessions.{SESSION}.meta"), false);
        tokio::time::timeout(Duration::from_secs(120), async {
            while brain.hub.seat().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the brain is seated once the database answers");
        assert_eq!(brain.active().await.as_deref(), Some(SESSION));
        // Seated before the move is put on the bus: the next look finds it there.
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let said = brain.on_the_bus();
                if !said.is_empty() {
                    break assert_eq!(said, [format!("session:{SESSION}")]);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the move is on the bus");
        following.abort();
    }
}
