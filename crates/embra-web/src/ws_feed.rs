//! The sockets that show a feed and take nothing from the browser:
//! `/ws/activity`, `/ws/tools` and `/ws/swarm`.

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::login::{Admission, CLOSE_WITHIN, lock_close};

/// What such a socket shows after its first messages.
pub(crate) trait Feed: Send {
    /// The next message; none when the feed is gone.
    fn next(&mut self) -> impl Future<Output = Option<String>> + Send;
}

/// A browser that fell behind skips what it missed.
impl Feed for broadcast::Receiver<String> {
    async fn next(&mut self) -> Option<String> {
        loop {
            match self.recv().await {
                Ok(msg) => return Some(msg),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return None,
            }
        }
    }
}

/// Sends `first`, then each message of the feed, until the browser leaves,
/// the feed is gone or the console login ends the session. What the browser
/// sends is read and dropped.
///
/// A browser that takes nothing holds the write it is sent. So the session's
/// end is waited for beside all of this, and the frame that says it has a
/// moment to go.
pub(crate) async fn show(socket: WebSocket, mut admission: Admission, first: Vec<String>, mut feed: impl Feed) {
    let (mut sender, mut receiver) = socket.split();
    let shown = async {
        for msg in first {
            if sender.send(Message::Text(msg.into())).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                msg = feed.next() => {
                    let Some(msg) = msg else { return };
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        return;
                    }
                }
                inbound = receiver.next() => match inbound {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                    // Nothing is accepted from the browser on this socket.
                    Some(Ok(_)) => {}
                },
            }
        }
    };
    tokio::select! {
        () = shown => {}
        () = admission.ended() => {
            let _ = tokio::time::timeout(CLOSE_WITHIN, sender.send(lock_close())).await;
        }
    }
}
