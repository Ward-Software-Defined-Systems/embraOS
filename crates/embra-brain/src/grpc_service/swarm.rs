//! `/swarm` on a console and the swarm page's controls (embraOS-Epoch-Swarm,
//! experimental): both become one action, planned and carried out by the
//! same code (`swarm::command`, `swarm::act`) on the brain's hub.

use tokio::sync::mpsc;
use tonic::Status;

use embra_common::proto::brain::{conversation_response, ConversationResponse, SwarmCommandRequest, SwarmCommandResponse, SystemMessage, SystemMessageType};

use super::slash::SlashTurn;
use crate::db::WardsonDbClient;
use crate::network::Reply;
use crate::swarm::act::{self, Deps, Done, Paths};
use crate::swarm::command::{self, Action, Facts, Invites, NotAForm};
use crate::swarm::hub::Hub;

/// What a console is told when the brain was started without its part of
/// the swarm: a test, or a brain that could not start it.
const NOT_STARTED: &str = "embraOS-Epoch-Swarm (experimental) is not started in this brain.";

/// One action on `hub`, planned where the swarm stands and carried out.
pub(crate) async fn run_on(hub: &Hub, action: &Action, db: &WardsonDbClient, paths: &Paths, sealed: bool) -> Reply {
    let settings = crate::config::load_config(db).await.ok().and_then(|cfg| cfg.swarm).unwrap_or_default();
    let standing = hub.standing();
    let invites = hub.invites();
    let facts = Facts { standing: &standing, sealed, paused_here: hub.paused_here(), settings: &settings, invites: &invites };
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
    }
}

/// One action on the brain's own hub.
async fn run(action: &Action, db: &WardsonDbClient) -> Reply {
    let Some(hub) = crate::swarm::hub::hub() else { return Reply::refusal(NOT_STARTED) };
    let sealed = crate::learning::seal_state(db).await == crate::learning::SealState::Sealed;
    run_on(&hub, action, db, &Paths::in_force(), sealed).await
}

/// `/swarm` typed at a console.
pub(super) async fn handle_swarm_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, db: &WardsonDbClient) -> Option<SlashTurn> {
    let reply = match command::parse(args) {
        Ok(action) => run(&action, db).await,
        Err(NotAForm(why)) => Reply::refusal(format!("{why}.\n{}", command::USAGE)),
    };
    let kind = if reply.refused { SystemMessageType::Error } else { SystemMessageType::Info };
    let _ = tx
        .send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::System(SystemMessage { content: reply.text, msg_type: kind as i32 })) }))
        .await;
    None
}

/// The swarm page's request, on the brain's own hub.
pub(super) async fn swarm_command(request: SwarmCommandRequest, db: &WardsonDbClient) -> SwarmCommandResponse {
    let Some(hub) = crate::swarm::hub::hub() else { return SwarmCommandResponse { text: NOT_STARTED.to_string(), refused: true, started: false } };
    let sealed = crate::learning::seal_state(db).await == crate::learning::SealState::Sealed;
    answer_request(&hub, request, db, &Paths::in_force(), sealed).await
}

/// The swarm page's request: the same forms, in fields. Its form for an
/// epoch gives the bound and the machines with it: each is set first, as
/// the form of its own that it is, and the first that is refused is the
/// answer.
pub(crate) async fn answer_request(hub: &Hub, request: SwarmCommandRequest, db: &WardsonDbClient, paths: &Paths, sealed: bool) -> SwarmCommandResponse {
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
            let reply = run_on(hub, &action, db, paths, sealed).await;
            if reply.refused {
                return answer(reply);
            }
        }
    }
    match command::from_request(&request) {
        Ok(action) => answer(run_on(hub, &action, db, paths, sealed).await),
        Err(NotAForm(why)) => answer(Reply::refusal(format!("{why}."))),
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
        let dir = std::env::temp_dir().join(format!("embra-brain-swarm-rpc-{}", std::process::id()));
        let paths = Paths { settings: dir.join("settings"), known: dir.join("known") };
        let (hub, link) = idle_hub();
        let form = |names: &[&str], number: u32| SwarmCommandRequest { verb: "form".into(), names: names.iter().map(|name| name.to_string()).collect(), name: "survey".into(), text: "Map the three archives.".into(), number, confirmed: false };

        // Without a bound: nothing is formed, and the page is told what is missing.
        let reply = answer_request(&hub, form(&["boreas"], 0), &db, &paths, true).await;
        assert!(reply.refused && reply.text.starts_with("Not run: /swarm form. An epoch bounds the swarm turns each instance runs in an hour"), "{}", reply.text);
        // A machine that is no machine: refused at its own form, before the epoch's.
        let reply = answer_request(&hub, form(&["two^words"], 20), &db, &paths, true).await;
        assert!(reply.refused && reply.text.starts_with("Not run: /swarm invite. A machine is named as /swarm peers shows it"), "{}", reply.text);
        // An instance whose soul is not sealed forms nothing.
        let reply = answer_request(&hub, form(&["boreas"], 20), &db, &paths, false).await;
        assert_eq!((reply.refused, reply.text.as_str()), (true, "Not run: /swarm form. An epoch is formed by an instance whose soul is sealed."));
        assert!(link.controls.lock().unwrap().is_empty(), "the service was not asked");

        let reply = answer_request(&hub, form(&["boreas", "10.33.46.20"], 20), &db, &paths, true).await;
        assert!(!reply.refused && !reply.started && reply.text.starts_with("The epoch \"survey\" is being formed: 2 machines are called."), "{}", reply.text);
        assert_eq!(stored.lock().unwrap()["swarm"]["bound"], 20, "the bound is the operator's setting from now on");
        let controls = link.controls.lock().unwrap().clone();
        let Some(wire::control_request::Control::Form(sent)) = controls[0].control.clone() else { panic!("{controls:?}") };
        assert_eq!((sent.name.as_str(), sent.goal.as_str(), sent.bound, sent.invite.len()), ("survey", "Map the three archives.", 20, 2));

        let reply = answer_request(&hub, SwarmCommandRequest { verb: "status".into(), ..Default::default() }, &db, &paths, true).await;
        assert_eq!((reply.refused, reply.text.as_str()), (true, "/swarm has no form \"status\"."));
        let reply = answer_request(&hub, SwarmCommandRequest::default(), &db, &paths, true).await;
        assert!(!reply.refused && reply.text.starts_with("embraOS-Epoch-Swarm (experimental) is on. This instance is called atlas"), "{}", reply.text);
        // A charter is not answered before the soul is asked.
        hub.told(event(3, wire::watch_event::Change::Epoch(wire::EpochChange { phase: wire::Phase::Invited as i32, ..Default::default() })));
        let reply = answer_request(&hub, SwarmCommandRequest { verb: "accept".into(), ..Default::default() }, &db, &paths, true).await;
        assert!(reply.refused && reply.text.starts_with("Not run: /swarm accept."), "{}", reply.text);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
