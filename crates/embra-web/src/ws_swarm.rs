//! `/ws/swarm`: the swarm feed to a swarm page (embraOS-Epoch-Swarm,
//! experimental). Read-only, as `/ws/activity` is: the socket gets the
//! whole state first (or what the machine says of a service that does not
//! answer), then every change; what the browser sends is read and
//! dropped, so it is no input and never moves the console's idle time.
//! One difference: a socket that fell behind is sent the whole state
//! again, since a change it missed is in no later message.

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::login::Admission;
use crate::state::AppState;
use crate::swarm_feed::SwarmFeed;

pub async fn ws_swarm(ws: WebSocketUpgrade, State(st): State<AppState>, Extension(mut admission): Extension<Admission>) -> Response {
    crate::ws::bounded(ws).on_upgrade(move |socket| async move { handle_swarm_socket(socket, st.swarm, &mut admission).await })
}

/// What a socket is sent next: the feed's next message, or, after it
/// fell behind, the whole state as it stands now. What was still queued
/// for it then is older than that state and is let go, so that no earlier
/// snapshot is laid over it. `None` when the feed is gone.
async fn next(feed: &SwarmFeed, rx: &mut broadcast::Receiver<String>) -> Option<String> {
    match rx.recv().await {
        Ok(json) => Some(json),
        Err(RecvError::Lagged(_)) => {
            *rx = rx.resubscribe();
            Some(feed.whole())
        }
        Err(RecvError::Closed) => None,
    }
}

/// Until the browser leaves, or the console login ends its session.
async fn handle_swarm_socket(socket: WebSocket, feed: SwarmFeed, admission: &mut Admission) {
    let (mut sender, mut receiver) = socket.split();
    let (first, mut rx) = feed.subscribe();
    if sender.send(Message::Text(first.into())).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            msg = next(&feed, &mut rx) => match msg {
                Some(json) => {
                    if sender.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            inbound = receiver.next() => match inbound {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                // Nothing is accepted from the browser on this socket.
                Some(Ok(_)) => {}
            },
            () = admission.ended() => {
                let _ = sender.send(crate::login::lock_close()).await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_feed::FEED_CAPACITY;
    use embra_tools_core::swarm::{Snapshot, SwarmMsg};
    use serde_json::Value;

    fn no_leases() -> crate::swarm_bridge::Here {
        crate::swarm_bridge::Here::default()
    }

    fn json(text: &str) -> Value {
        serde_json::from_str(text).expect("the feed's JSON")
    }

    /// A socket that falls behind missed changes that are in no later
    /// message: it is sent the whole state again, as it stands then, and
    /// after it only what came after. What was queued for it before is
    /// let go: an earlier snapshot among it would be laid over the state.
    #[tokio::test]
    async fn a_lagging_socket_is_sent_the_state_again() {
        let feed = SwarmFeed::new(no_leases);
        let (first, mut rx) = feed.subscribe();
        assert_eq!(json(&first)["t"], "offline");
        feed.publish(SwarmMsg::Snapshot(Box::new(Snapshot { seq: 1, ..Snapshot::default() })));
        // A socket that keeps up is sent each message as it is.
        assert_eq!(json(&next(&feed, &mut rx).await.unwrap())["seq"], 1);
        feed.publish(SwarmMsg::Can { seq: 2, at_ms: 1, can: vec!["form".into()] });
        assert_eq!(json(&next(&feed, &mut rx).await.unwrap())["t"], "can");

        // The service starts again and counts anew, and more changes follow than a socket is held.
        feed.publish(SwarmMsg::Offline { service: "starting".into(), reason: String::new() });
        feed.publish(SwarmMsg::Snapshot(Box::new(Snapshot { seq: 1, ..Snapshot::default() })));
        let last = FEED_CAPACITY as u64 + 40;
        for seq in 2..=last {
            feed.publish(SwarmMsg::Can { seq, at_ms: seq, can: vec![format!("act{seq}")] });
        }
        let again = json(&next(&feed, &mut rx).await.unwrap());
        assert_eq!((again["t"].as_str(), again["seq"].as_u64(), again["can"][0].as_str()), (Some("snapshot"), Some(last), Some(format!("act{last}").as_str())), "the whole state, with every change in it");
        // Nothing older follows it: the next message is the next change.
        feed.publish(SwarmMsg::Can { seq: last + 1, at_ms: 1, can: vec!["void".into()] });
        let after = json(&next(&feed, &mut rx).await.unwrap());
        assert_eq!((after["t"].as_str(), after["seq"].as_u64()), (Some("can"), Some(last + 1)));
        assert!(rx.try_recv().is_err(), "and nothing else is queued");
    }
}
