//! `/ws/activity`: the activity feed to a browser. Read-only: the socket
//! gets the latest snapshot (or `offline`) first, then every message the
//! feed publishes; what the browser sends is read and dropped. No arbiter
//! role: an observer sees the same picture as the writer. A slow socket
//! skips what it missed, and the next snapshot resyncs it.

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;

use crate::login::Admission;
use crate::state::AppState;
use crate::ws_feed::show;

pub async fn ws_activity(ws: WebSocketUpgrade, State(st): State<AppState>, Extension(admission): Extension<Admission>) -> Response {
    crate::ws::bounded(ws).on_upgrade(move |socket| async move {
        let (first, feed) = st.activity.subscribe();
        show(socket, admission, vec![first], feed).await
    })
}
