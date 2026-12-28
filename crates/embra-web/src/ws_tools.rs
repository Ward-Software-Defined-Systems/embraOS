//! `/ws/tools`: the tool-call feed to a browser. Read-only: the socket gets
//! the backlog first (and `offline` while the brain is away), then every
//! call the feed publishes; what the browser sends is read and dropped. No
//! arbiter role: an observer sees the same list as the writer, as it sees
//! the same terminal. A slow socket skips what it missed, and a reload
//! brings the backlog.

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;

use crate::login::Admission;
use crate::state::AppState;
use crate::ws_feed::show;

pub async fn ws_tools(ws: WebSocketUpgrade, State(st): State<AppState>, Extension(admission): Extension<Admission>) -> Response {
    crate::ws::bounded(ws).on_upgrade(move |socket| async move {
        let (first, feed) = st.tools.subscribe();
        show(socket, admission, first, feed).await
    })
}
