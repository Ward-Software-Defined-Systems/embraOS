mod activity;
mod app;
mod chat;
mod font;
mod json_view;
mod login;
mod status;
mod swarm;
mod term;
mod theme;
mod tools;

use leptos::prelude::*;

/// Mode-switch root: chat UI on narrow viewports (or when the operator
/// explicitly pinned the mobile mode via the in-app toggle), desktop
/// shell otherwise. The choice is one-shot at mount — the toggle UI in
/// each mode flips the localStorage flag and reloads.
fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(Root);
}

/// The console login first (`login.rs`): `GET /api/login` once, then the
/// login view or the shell, never both, so that the shell's sockets open
/// only for a browser the console is open to.
#[component]
fn Root() -> impl IntoView {
    let (mode, kiosk) = current_mode();
    let gate = RwSignal::new(login::Gate::Asking);
    leptos::task::spawn_local(async move {
        let state = login::fetch_state().await;
        gate.set(login::gate_of(state.as_ref()));
    });
    move || match gate.get() {
        login::Gate::Asking => view! { <div class="login-wait"></div> }.into_any(),
        login::Gate::Locked { unreadable } => {
            if kiosk {
                login::kiosk_init();
            }
            view! { <login::LoginView unreadable /> }.into_any()
        }
        login::Gate::Open { set } => {
            provide_context(login::LoginSet(set));
            if set {
                login::install_activity();
            }
            match mode {
                Mode::Swarm => {
                    // The swarm page has no terminal to set the display
                    // console's pointer, fences and menu up: it asks.
                    if kiosk {
                        login::kiosk_init();
                    }
                    view! { <swarm::SwarmApp /> }.into_any()
                }
                Mode::Chat => view! { <chat::ChatApp /> }.into_any(),
                Mode::Kiosk | Mode::Desktop => view! { <app::App /> }.into_any(),
            }
        }
    }
}

/// Which shell the page mounts. The swarm page (embraOS-Epoch-Swarm,
/// experimental) is its path, on its own port, whatever else is so. The
/// kiosk (the display console: cog on the machine's own display,
/// `?kiosk=1` in the query) is the desktop shell whatever the width or the
/// stored choice; otherwise localStorage "embra-mode" wins over the
/// auto-detect (`"chat"` / `"desktop"`), and anything else auto-detects by
/// viewport width (≤ 768 px → chat).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Swarm,
    Kiosk,
    Chat,
    Desktop,
}

/// Whether the page is the display console's: the query's flag, on either
/// page. The stylesheet and the page script follow the flag, not the mode.
fn is_kiosk(search: &str) -> bool {
    search.split(['?', '&']).any(|kv| kv == "kiosk=1")
}

/// Whether this page is the display console's.
pub(crate) fn kiosk() -> bool {
    web_sys::window().and_then(|win| win.location().search().ok()).is_some_and(|search| is_kiosk(&search))
}

/// The page's query, for what the display's other page told this one.
pub(crate) fn search() -> String {
    web_sys::window().and_then(|win| win.location().search().ok()).unwrap_or_default()
}

/// Whether a path is the swarm page's: the path itself, or something
/// under it.
fn is_swarm_path(path: &str) -> bool {
    path == swarm::PATH || path.strip_prefix(swarm::PATH).is_some_and(|rest| rest.starts_with('/'))
}

fn pick_mode(path: &str, search: &str, stored: Option<&str>, width: Option<f64>) -> Mode {
    if is_swarm_path(path) {
        return Mode::Swarm;
    }
    if is_kiosk(search) {
        return Mode::Kiosk;
    }
    match stored {
        Some("chat") => return Mode::Chat,
        Some("desktop") => return Mode::Desktop,
        _ => {}
    }
    if width.is_some_and(|w| w <= 768.0) { Mode::Chat } else { Mode::Desktop }
}

/// `pick_mode` over this window, and whether it is the display console's;
/// the kiosk marks `<body class="kiosk">` for the stylesheet and the page
/// script.
fn current_mode() -> (Mode, bool) {
    let Some(win) = web_sys::window() else { return (Mode::Desktop, false) };
    let path = win.location().pathname().unwrap_or_default();
    let search = win.location().search().unwrap_or_default();
    let stored = win
        .local_storage()
        .ok()
        .flatten()
        .and_then(|ls| ls.get_item("embra-mode").ok().flatten());
    let width = win.inner_width().ok().and_then(|v| v.as_f64());
    let mode = pick_mode(&path, &search, stored.as_deref(), width);
    let kiosk = is_kiosk(&search);
    if kiosk && let Some(body) = win.document().and_then(|d| d.body()) {
        let _ = body.class_list().add_1("kiosk");
    }
    (mode, kiosk)
}

#[cfg(test)]
mod mode_tests {
    use super::*;

    #[test]
    fn kiosk_mode_is_the_query_flag_and_never_the_chat_view() {
        let console = "/embraOS";
        assert_eq!(pick_mode(console, "?token=abc&kiosk=1", Some("chat"), Some(400.0)), Mode::Kiosk);
        assert_eq!(pick_mode(console, "?kiosk=1", None, None), Mode::Kiosk);
        assert_eq!(pick_mode(console, "?kiosk=0", None, Some(400.0)), Mode::Chat);
        assert_eq!(pick_mode(console, "?kioskx=1", None, Some(1024.0)), Mode::Desktop);
        assert_eq!(pick_mode(console, "", Some("chat"), Some(1920.0)), Mode::Chat);
        assert_eq!(pick_mode(console, "", Some("desktop"), Some(400.0)), Mode::Desktop);
        assert_eq!(pick_mode(console, "", None, Some(768.0)), Mode::Chat);
        assert_eq!(pick_mode(console, "", None, Some(769.0)), Mode::Desktop);
        assert!(is_kiosk("?token=abc&kiosk=1") && is_kiosk("?kiosk=1") && !is_kiosk("?kiosk=0") && !is_kiosk("?kioskx=1") && !is_kiosk(""));
    }

    /// The swarm page is its path: the display console's flag, a mode
    /// stored for the console's page and a narrow window change nothing
    /// of that, and the page is still the display console's where the
    /// flag says so.
    #[test]
    fn the_swarm_page_is_its_path_whatever_the_flag_the_stored_mode_or_the_width() {
        for search in ["", "?kiosk=1", "?token=abc&kiosk=1"] {
            for stored in [None, Some("chat"), Some("desktop")] {
                for width in [None, Some(390.0), Some(1920.0)] {
                    assert_eq!(pick_mode("/embraOS_Epoch_Swarm", search, stored, width), Mode::Swarm, "{search:?} {stored:?} {width:?}");
                }
            }
        }
        assert_eq!(pick_mode("/embraOS_Epoch_Swarm/", "", None, None), Mode::Swarm);
        // A path that only begins like it is no page of the swarm's, and the console's is the console's.
        for other in ["/embraOS", "/embraOS_Epoch_SwarmX", "/embraOS_Epoch", "/", ""] {
            assert_ne!(pick_mode(other, "", None, Some(1920.0)), Mode::Swarm, "{other:?}");
        }
        assert_eq!(swarm::PATH, "/embraOS_Epoch_Swarm");
    }
}
