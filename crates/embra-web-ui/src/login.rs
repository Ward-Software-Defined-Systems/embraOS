//! The console login on the page (embra-web's `login.rs`).
//!
//! `Root` asks `GET /api/login` once and mounts the login view or the shell,
//! never both: the shell's sockets open only for a browser the console is
//! open to. Every change of view is a reload: after a login, when a socket
//! is closed with the lock's code, when a socket closes otherwise and the
//! login says locked (`embra-term.js`, `chat.rs`), and when the status poll
//! meets the 423 (`status.rs`). The display console keeps its cookies across
//! a reload (B0 of the plan of 2026-12-05).
//!
//! While a passphrase is set the page pings `POST /api/activity` on the
//! operator's keys, pointer, wheel and touch and on an upload's progress, at
//! most once a minute: an observer types nothing, and a page that is used
//! is not locked by the idle time. The Lock control posts `/api/lock`.

use std::cell::Cell;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use serde::Deserialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

/// How the login stands, as `GET /api/login` says it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct LoginState {
    /// `none`, `off`, `set` or `unreadable`.
    pub login: String,
    /// Whether this browser may see the console.
    pub open: bool,
    #[serde(default)]
    pub idle_minutes: Option<u32>,
}

/// What the page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Before `GET /api/login` has answered.
    Asking,
    /// The shell; `set` when a passphrase is set (the Lock control, the
    /// ping).
    Open { set: bool },
    /// The login view; `unreadable` when the record cannot be read.
    Locked { unreadable: bool },
}

/// The gate for an answer of `GET /api/login`. No answer (an older web
/// console has no such route, or it could not be read) is the shell, as
/// before the login: the routes that want a session say 423 themselves.
pub(crate) fn gate_of(state: Option<&LoginState>) -> Gate {
    match state {
        None => Gate::Open { set: false },
        Some(s) if s.open => Gate::Open { set: s.login == "set" },
        Some(s) => Gate::Locked { unreadable: s.login == "unreadable" },
    }
}

/// Whether a passphrase is set, for the shell: the Lock control and the
/// ping. Provided by `Root`.
#[derive(Clone, Copy)]
pub(crate) struct LoginSet(pub bool);

pub(crate) async fn fetch_state() -> Option<LoginState> {
    let resp = gloo_net::http::Request::get("/api/login").send().await.ok()?;
    if !resp.ok() {
        return None;
    }
    resp.json::<LoginState>().await.ok()
}

/// A global function of the page script, called when it is there.
fn call_global(name: &str) {
    let Some(win) = web_sys::window() else { return };
    if let Ok(f) = js_sys::Reflect::get(&win, &JsValue::from_str(name))
        && let Some(f) = f.dyn_ref::<js_sys::Function>()
    {
        let _ = f.call0(&win);
    }
}

/// Everything the page script runs stops: no socket reconnects, an upload
/// ends without the browser asking first.
pub(crate) fn quiet() {
    call_global("embraQuiet");
}

/// The display console's pointer and fences, for the login's page.
pub(crate) fn kiosk_init() {
    call_global("embraKioskInit");
}

/// The display console goes to its other page (`console` or `swarm`):
/// the page script asks the web console for that page's URL on this
/// machine and replaces this page with it. `extra` is what the other
/// page is told in the URL (`embra_tools_core::swarm_page::display_extra`).
pub(crate) fn kiosk_go(page: &str, extra: &str) {
    let Some(win) = web_sys::window() else { return };
    if let Ok(f) = js_sys::Reflect::get(&win, &JsValue::from_str("embraKioskGo"))
        && let Some(f) = f.dyn_ref::<js_sys::Function>()
    {
        let _ = f.call2(&win, &JsValue::from_str(page), &JsValue::from_str(extra));
    }
}

pub(crate) fn reload() {
    quiet();
    if let Some(win) = web_sys::window() {
        let _ = win.location().reload();
    }
}

/// The close code of a socket the console login ended.
pub(crate) const LOCK_CLOSE_CODE: u16 = 4423;

/// Lock every console, this one included: it shows the login.
pub(crate) fn lock_now() {
    spawn_local(async {
        let _ = gloo_net::http::Request::post("/api/lock").send().await;
        reload();
    });
}

/// What the login view says while the record cannot be read.
pub(crate) const UNREADABLE: &str = "The console login's record cannot be read, and every console stays locked. Restart the machine and choose \"Forget the console passphrase at this boot\" under Diagnostics in the boot menu.";

/// Whether a ping is due: none yet, or the last a minute ago or more.
pub(crate) fn ping_due(last: Option<f64>, now: f64) -> bool {
    last.is_none_or(|last| now - last >= 60_000.0)
}

thread_local! {
    static LAST_PING: Cell<Option<f64>> = const { Cell::new(None) };
}

/// The operator's input: `POST /api/activity`, at most once a minute.
pub(crate) fn activity() {
    let now = js_sys::Date::now();
    if !ping_due(LAST_PING.with(Cell::get), now) {
        return;
    }
    LAST_PING.with(|last| last.set(Some(now)));
    spawn_local(async {
        if let Ok(resp) = gloo_net::http::Request::post("/api/activity").send().await
            && resp.status() == 423
        {
            reload();
        }
    });
}

/// The ping on the operator's keys, pointer, wheel and touch, and the page
/// script's `embraActivity` for an upload's progress. Installed once, where
/// a passphrase is set.
pub(crate) fn install_activity() {
    let Some(win) = web_sys::window() else { return };
    let ping = Closure::<dyn Fn()>::new(activity);
    for event in ["keydown", "pointerdown", "wheel", "touchstart"] {
        let _ = win.add_event_listener_with_callback_and_bool(event, ping.as_ref().unchecked_ref(), true);
    }
    let _ = js_sys::Reflect::set(&win, &JsValue::from_str("embraActivity"), ping.as_ref());
    ping.forget();
}

async fn post_login(passphrase: &str) -> Result<(), String> {
    let request = gloo_net::http::Request::post("/api/login")
        .json(&serde_json::json!({ "passphrase": passphrase }))
        .map_err(|e| format!("the request could not be built: {e}"))?;
    let response = request.send().await.map_err(|e| format!("the web console did not answer: {e}"))?;
    if response.ok() {
        return Ok(());
    }
    let status = response.status();
    let said = response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| body.get("error").and_then(|e| e.as_str()).map(str::to_string));
    Err(said.unwrap_or_else(|| if status == 423 { UNREADABLE.to_string() } else { format!("The web console answered {status}.") }))
}

/// The login: one field, one button, one line. The field has the focus at
/// once (nobody clicks first on the display). The page looks at the login
/// now and then, and opens when it was turned off or reset.
#[component]
pub(crate) fn LoginView(unreadable: bool) -> impl IntoView {
    let typed = RwSignal::new(String::new());
    let said = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let field = NodeRef::<leptos::html::Input>::new();
    field.on_load(|el| {
        let _ = el.focus();
    });
    spawn_local(async move {
        loop {
            TimeoutFuture::new(10_000).await;
            if fetch_state().await.is_some_and(|s| s.open) {
                reload();
                break;
            }
        }
    });
    let submit = move || {
        if busy.get_untracked() {
            return;
        }
        let text = typed.get_untracked();
        if text.trim().is_empty() {
            return;
        }
        busy.set(true);
        said.set("Checking\u{2026}".to_string());
        spawn_local(async move {
            match post_login(&text).await {
                Ok(()) => reload(),
                Err(why) => {
                    typed.set(String::new());
                    said.set(why);
                    busy.set(false);
                    if let Some(el) = field.get_untracked() {
                        let _ = el.focus();
                    }
                }
            }
        });
    };
    view! {
        <div class="login-view">
            <form class="modal login-box" on:submit=move |e: leptos::ev::SubmitEvent| {
                e.prevent_default();
                submit();
            }>
                <div class="m-head">
                    <b>"embraOS"</b>
                    <code>"console login"</code>
                </div>
                {if unreadable {
                    view! { <div class="m-note login-said" role="status">{UNREADABLE}</div> }.into_any()
                } else {
                    view! {
                        <div class="m-note">"This console is locked. Type the console passphrase."</div>
                        <div class="m-body">
                            <label class="field">
                                <span>"Console passphrase"</span>
                                <input type="password" autocomplete="current-password" node_ref=field
                                    prop:value=move || typed.get()
                                    prop:disabled=move || busy.get()
                                    on:input=move |e| typed.set(event_target_value(&e)) />
                            </label>
                        </div>
                        <div class="m-note login-said" role="status" aria-live="polite">{move || said.get()}</div>
                        <div class="m-actions">
                            <button class="btn" type="submit" prop:disabled=move || busy.get()>"Log in"</button>
                        </div>
                    }.into_any()
                }}
            </form>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The page's gate follows `GET /api/login`, whose JSON is embra-web's
    /// (`login::api_login_get`): no answer is the shell, as before.
    #[test]
    fn the_page_shows_the_login_only_where_the_console_is_not_open() {
        let parse = |json: &str| serde_json::from_str::<LoginState>(json).unwrap();
        assert_eq!(gate_of(None), Gate::Open { set: false });
        assert_eq!(gate_of(Some(&parse(r#"{"login":"none","open":true,"idle_minutes":null}"#))), Gate::Open { set: false });
        assert_eq!(gate_of(Some(&parse(r#"{"login":"off","open":true,"idle_minutes":null}"#))), Gate::Open { set: false });
        assert_eq!(gate_of(Some(&parse(r#"{"login":"set","open":true,"idle_minutes":30}"#))), Gate::Open { set: true });
        assert_eq!(gate_of(Some(&parse(r#"{"login":"set","open":false,"idle_minutes":30}"#))), Gate::Locked { unreadable: false });
        assert_eq!(gate_of(Some(&parse(r#"{"login":"unreadable","open":false,"idle_minutes":null}"#))), Gate::Locked { unreadable: true });
    }

    #[test]
    fn the_activity_ping_goes_at_most_once_a_minute() {
        assert!(ping_due(None, 0.0));
        assert!(!ping_due(Some(1_000.0), 60_999.0));
        assert!(ping_due(Some(1_000.0), 61_000.0));
    }
}
