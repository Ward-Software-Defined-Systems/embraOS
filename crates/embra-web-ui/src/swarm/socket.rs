//! The page's socket, `/ws/swarm`: the whole state first, then each
//! change, folded into the page's signal. It connects again for the
//! page's lifetime, one second doubling to ten between attempts, and from
//! one second again after a connection that delivered. While it is away
//! the page says so: what it held is of a moment that has passed.

use embra_tools_core::swarm::{Feed, SwarmMsg};
use futures_util::StreamExt;
use gloo_net::websocket::{Message as WsMessage, WebSocketError, futures::WebSocket};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use super::Page;

fn url() -> String {
    let location = web_sys::window().map(|w| w.location());
    let protocol = location.as_ref().and_then(|l| l.protocol().ok()).unwrap_or_default();
    let host = location.as_ref().and_then(|l| l.host().ok()).unwrap_or_default();
    let scheme = if protocol == "https:" { "wss" } else { "ws" };
    format!("{scheme}://{host}/ws/swarm")
}

/// One message into the page's state. A message that changes nothing (a
/// change no newer than the state) tells nobody, so nothing is drawn
/// again for it.
fn take(page: Page, msg: SwarmMsg) {
    // An entry that arrives while the page is open is one the picture
    // plays; what a snapshot holds is of the past.
    let arrived = match &msg {
        SwarmMsg::Message { row, .. } => Some(row.clone()),
        _ => None,
    };
    let mut changed = false;
    page.feed.update_untracked(|feed| {
        let first = feed.is_none();
        changed = feed.get_or_insert_with(Feed::default).apply(msg) || first;
    });
    if changed {
        if let Some(row) = arrived {
            page.arrivals.update_value(|rows| {
                if rows.len() >= ARRIVALS_MAX {
                    rows.remove(0);
                }
                rows.push(row);
            });
        }
        page.feed.notify();
    }
}

/// The entries kept for the picture between two of its frames, and while
/// it is not on the page.
const ARRIVALS_MAX: usize = 64;

/// The web console itself is away: the page keeps nothing it cannot
/// stand for.
fn away(page: Page) {
    take(page, SwarmMsg::Offline { service: String::new(), reason: String::new() });
}

pub fn start(page: Page) {
    spawn_local(async move {
        let mut backoff_ms: u32 = 1_000;
        loop {
            if let Ok(ws) = WebSocket::open(&url()) {
                let (_sink, mut stream) = ws.split();
                let mut delivered = false;
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(WsMessage::Text(text)) => {
                            if let Ok(msg) = serde_json::from_str::<SwarmMsg>(&text) {
                                delivered = true;
                                take(page, msg);
                            }
                        }
                        Ok(WsMessage::Bytes(_)) => {}
                        // The console login ended this browser's session.
                        Err(WebSocketError::ConnectionClose(close)) if close.code == crate::login::LOCK_CLOSE_CODE => {
                            crate::login::reload();
                            return;
                        }
                        Err(_) => break,
                    }
                }
                if delivered {
                    backoff_ms = 1_000;
                }
            }
            away(page);
            TimeoutFuture::new(backoff_ms).await;
            backoff_ms = (backoff_ms * 2).min(10_000);
        }
    });
}
