//! Embedded frontend (Leptos/WASM `dist/`) + SPA fallback.
//!
//! `rust-embed` compiles the built `crates/embra-web-ui/dist` into the
//! binary, so the OS image build stays a pure cargo + Buildroot flow —
//! no Node or web assets in the rootfs. Release builds embed; host
//! debug builds read the folder live (rust-embed default), which is fine
//! for iteration.

use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

use crate::state::AppState;

// rust-embed resolves `folder` relative to CARGO_MANIFEST_DIR
// (crates/embra-web), so this points at crates/embra-web-ui/dist.
#[derive(RustEmbed)]
#[folder = "../embra-web-ui/dist"]
struct Assets;

/// The console is never framed by another page: a click on the real console
/// inside an attacker's page is a click on the console (#30). The CSP
/// directive is the current rule; `X-Frame-Options` is the one older
/// browsers read. Every embedded asset carries both.
pub(crate) const FRAME_ANCESTORS_NONE: &str = "frame-ancestors 'none'";

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        // The fonts the page bundles, and the licence beside each family.
        Some("ttf") => "font/ttf",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn serve(path: &str) -> Option<Response> {
    let file = Assets::get(path)?;
    Some(respond(path, Body::from(file.data)))
}

/// The app page with the machine's theme, font and size on its root
/// element, so that the first paint is in that theme, in that font and at
/// that size on every browser and on the display, and no script has to run
/// first. `theme` is a name of `embra_tools_core::theme::THEMES`. The theme
/// is written last, so it is the root's first attribute.
fn serve_app(theme: &str, look: &embra_tools_core::font::Look) -> Option<Response> {
    let file = Assets::get("index.html")?;
    let page = with_theme(&with_font(&String::from_utf8_lossy(&file.data), look), theme);
    Some(respond("index.html", Body::from(page)))
}

/// `page` with the font's attributes (`Look::root_attributes`) on its
/// `<html>` element. A page with no such element is returned as it is.
fn with_font(page: &str, look: &embra_tools_core::font::Look) -> String {
    const ROOT: &str = "<html";
    match page.find(ROOT) {
        Some(at) => {
            let (head, rest) = page.split_at(at + ROOT.len());
            format!("{head} {}{rest}", look.root_attributes())
        }
        None => page.to_string(),
    }
}

/// `page` with `data-theme="<theme>"` on its `<html>` element. A page with
/// no such element is returned as it is.
fn with_theme(page: &str, theme: &str) -> String {
    const ROOT: &str = "<html";
    match page.find(ROOT) {
        Some(at) => {
            let (head, rest) = page.split_at(at + ROOT.len());
            format!("{head} data-theme=\"{theme}\"{rest}")
        }
        None => page.to_string(),
    }
}

fn respond(path: &str, body: Body) -> Response {
        (
            [
                (header::CONTENT_TYPE, content_type(path)),
                // Bust browser caches between OS image rebuilds. The
                // index.html → SRI → wasm chain reloads correctly when
                // the HTML itself is fresh, but mobile Safari and
                // others will happily serve a cached HTML (and thus a
                // stale SRI → stale wasm) across iterations. `no-store`
                // is heavier than `no-cache` w/ revalidation, but the
                // page is served over the LAN: its code, under 1 MB, and
                // the fonts of the one pair a page uses (`/font`; at most
                // about 1.2 MB, none for the default), so the bandwidth
                // cost is negligible against the time spent debugging
                // stale-cache mysteries.
                (header::CACHE_CONTROL, "no-store"),
                (header::CONTENT_SECURITY_POLICY, FRAME_ANCESTORS_NONE),
                (header::X_FRAME_OPTIONS, "DENY"),
            ],
            body,
        )
            .into_response()
}

/// One of the web console's two doors (`server.rs`): the console's own,
/// and the swarm page's (embraOS-Epoch-Swarm, experimental). Each serves
/// one page of the same embedded app, at that page's one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Door {
    Console,
    Swarm,
}

impl Door {
    pub const fn page(self) -> embra_boot::web::Page {
        match self {
            Door::Console => embra_boot::web::Page::Console,
            Door::Swarm => embra_boot::web::Page::Swarm,
        }
    }

    const fn other(self) -> Door {
        match self {
            Door::Console => Door::Swarm,
            Door::Swarm => Door::Console,
        }
    }

    /// The page's name in a sentence.
    const fn what(self) -> &'static str {
        match self {
            Door::Console => "the console",
            Door::Swarm => "the swarm page",
        }
    }
}

/// Where a path goes on a door. The app lives at the door's one path
/// alone, `/embraOS` on the console's (William's choice, 2026-10-15) and
/// `/embraOS_Epoch_Swarm` on the swarm page's: `/` and the app's file name
/// answer 404, so each page has one address, the one the boot banner
/// prints. The assets keep their root paths (`/assets/…`, the
/// Trunk-emitted `.js`/`.wasm`), which `index.html` references absolutely.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// `index.html`.
    App,
    /// The other door's page: not served here, and said where it is.
    OtherDoor,
    /// An embedded file, if one exists at the path.
    Lookup,
    NotFound,
}

pub fn route(door: Door, path: &str) -> Route {
    // A page's path, or anything under it. `embraOS_Epoch_Swarm` begins as
    // `embraOS` does and is no path under it.
    let at = |page: embra_boot::web::Page| {
        let app = page.path().trim_start_matches('/');
        path == app || path.strip_prefix(app).is_some_and(|rest| rest.starts_with('/'))
    };
    if at(door.page()) {
        Route::App
    } else if at(door.other().page()) {
        Route::OtherDoor
    } else if path.is_empty() || path == "index.html" {
        Route::NotFound
    } else {
        Route::Lookup
    }
}

/// What a door answers for the other door's page: where that page is. No
/// token is in it, and no host: a browser that came here knows both.
pub(crate) fn other_door(door: Door, doors: &crate::state::Doors) -> String {
    let other = door.other();
    let port = match other {
        Door::Console => doors.console,
        Door::Swarm => doors.swarm,
    };
    format!("not found: {} is served on port {port} of this machine, at {}", other.what(), other.page().path())
}

/// A door's fallback: its page at the page's path, a real embedded asset
/// at its own path, 404 for everything else.
async fn page(door: Door, st: &AppState, uri: &Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let served = match route(door, path) {
        Route::App => serve_app(embra_tools_core::theme::read(&st.theme_file).name, &embra_tools_core::font::read(&st.font_file)),
        Route::OtherDoor => return (StatusCode::NOT_FOUND, other_door(door, &st.doors)).into_response(),
        Route::Lookup => serve(path),
        Route::NotFound => None,
    };
    served.unwrap_or_else(|| (StatusCode::NOT_FOUND, "not found").into_response())
}

/// The console door's fallback.
pub async fn static_handler(State(st): State<AppState>, uri: Uri) -> Response {
    page(Door::Console, &st, &uri).await
}

/// The swarm page's door's fallback.
pub async fn swarm_static_handler(State(st): State<AppState>, uri: Uri) -> Response {
    page(Door::Swarm, &st, &uri).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get_at(door: Door, path: &'static str) -> (StatusCode, header::HeaderMap, Vec<u8>) {
        let state = State(AppState::stub().0);
        let resp = match door {
            Door::Console => static_handler(state, Uri::from_static(path)).await,
            Door::Swarm => swarm_static_handler(state, Uri::from_static(path)).await,
        };
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, headers, body)
    }

    async fn get(path: &'static str) -> (StatusCode, header::HeaderMap, Vec<u8>) {
        get_at(Door::Console, path).await
    }

    #[test]
    fn the_theme_goes_onto_the_pages_root_and_a_page_without_one_is_left_alone() {
        assert_eq!(
            with_theme("<!doctype html>\n<html lang=\"en\">\n<head></head></html>", "nebula"),
            "<!doctype html>\n<html data-theme=\"nebula\" lang=\"en\">\n<head></head></html>"
        );
        assert_eq!(with_theme("<html>", "ember"), "<html data-theme=\"ember\">");
        assert_eq!(with_theme("no page here", "ember"), "no page here");
    }

    #[test]
    fn the_font_goes_onto_the_pages_root_after_the_theme_and_a_page_without_one_is_left_alone() {
        use embra_tools_core::font::{Look, find};
        let look = Look { font: find("source").unwrap(), size: 32 };
        assert_eq!(
            with_theme(&with_font("<!doctype html>\n<html lang=\"en\">\n<head></head></html>", &look), "nebula"),
            "<!doctype html>\n<html data-theme=\"nebula\" data-font=\"source\" data-font-size=\"32\" style=\"--term-fs:32px;--font-scale:2.1333\" lang=\"en\">\n<head></head></html>"
        );
        assert_eq!(with_font("no page here", &look), "no page here");
    }

    /// The handler over the embedded `dist/`: the app page at `/embraOS` and
    /// under it, with the headers that keep it fresh and out of a frame; a
    /// path that climbs out of the folder, encoded or not, finds nothing;
    /// an unknown path is 404, never the app (#30, #54).
    #[tokio::test]
    async fn the_app_page_is_fresh_and_unframed_and_a_path_out_of_the_folder_finds_nothing() {
        let (status, headers, body) = get("/embraOS").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers[header::CONTENT_SECURITY_POLICY], "frame-ancestors 'none'");
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
        assert!(std::str::from_utf8(&body).unwrap().contains("<html"), "the app page");
        let (status, _, under) = get("/embraOS/sessions").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(under, body, "every path under the app is the one page");

        for climb in [
            "/../../etc/passwd",
            "/%2e%2e/%2e%2e/etc/passwd",
            "/assets/../../Cargo.toml",
            "/embra-web-ui_bg.wasm/../../Cargo.toml",
        ] {
            let (status, _, body) = get(climb).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{climb}");
            assert_eq!(body, b"not found", "{climb}");
        }
        let (status, _, _) = get("/nonexistent/route").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unknown path is not the app");
        let (status, _, _) = get("/").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "nor is the root");
    }

    /// The swarm page's door serves the same app at the swarm page's own
    /// path, with the same headers, and the same embedded files at their
    /// root paths. Each door answers the other's page with where it is:
    /// its port and its path, and nothing a visitor without the token
    /// could use.
    #[tokio::test]
    async fn the_swarm_page_is_served_at_its_path_on_its_door_alone() {
        let (status, headers, body) = get_at(Door::Swarm, "/embraOS_Epoch_Swarm").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers[header::CONTENT_SECURITY_POLICY], "frame-ancestors 'none'");
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
        let console = get("/embraOS").await.2;
        assert_eq!(body, console, "one app, two pages of it");
        assert_eq!(get_at(Door::Swarm, "/embraOS_Epoch_Swarm/wire").await.2, body);

        let (status, _, said) = get_at(Door::Swarm, "/embraOS").await;
        assert_eq!((status, String::from_utf8(said).unwrap().as_str()), (StatusCode::NOT_FOUND, "not found: the console is served on port 3345 of this machine, at /embraOS"));
        let (status, _, said) = get_at(Door::Swarm, "/embraOS/sessions").await;
        assert_eq!((status, said.starts_with(b"not found: the console is served on port 3345")), (StatusCode::NOT_FOUND, true));
        let (status, _, said) = get("/embraOS_Epoch_Swarm").await;
        assert_eq!((status, String::from_utf8(said).unwrap().as_str()), (StatusCode::NOT_FOUND, "not found: the swarm page is served on port 3346 of this machine, at /embraOS_Epoch_Swarm"));

        for path in ["/", "/index.html", "/nonexistent/route", "/assets/../../Cargo.toml"] {
            let (status, _, body) = get_at(Door::Swarm, path).await;
            assert_eq!((status, body.as_slice()), (StatusCode::NOT_FOUND, &b"not found"[..]), "{path}");
        }
        // An embedded file is the same file on both doors.
        let (status, _, on_swarm) = get_at(Door::Swarm, "/assets/app.css").await;
        assert_eq!((status, on_swarm), (StatusCode::OK, get("/assets/app.css").await.2));
    }

    #[test]
    fn the_content_type_follows_the_extension_and_the_rest_is_a_download() {
        for (path, ct) in [
            ("index.html", "text/html; charset=utf-8"),
            ("embra-web-ui.js", "text/javascript; charset=utf-8"),
            ("embra-web-ui_bg.wasm", "application/wasm"),
            ("assets/app.css", "text/css; charset=utf-8"),
            ("manifest.json", "application/json"),
            ("assets/logo.svg", "image/svg+xml"),
            ("assets/icon.png", "image/png"),
            ("favicon.ico", "image/x-icon"),
            ("assets/fonts/inter/inter.ttf", "font/ttf"),
            ("assets/fonts/inter/OFL.txt", "text/plain; charset=utf-8"),
            ("README", "application/octet-stream"),
            ("archive.tar.gz", "application/octet-stream"),
        ] {
            assert_eq!(content_type(path), ct, "{path}");
        }
    }

    #[test]
    fn the_app_is_served_under_embraos_and_the_assets_at_their_root_paths() {
        let route = |path| route(Door::Console, path);
        assert_eq!(route("embraOS"), Route::App);
        assert_eq!(route("embraOS/"), Route::App);
        assert_eq!(route("embraOS/anything"), Route::App);
        assert_eq!(route(""), Route::NotFound, "the root is not the app");
        assert_eq!(route("index.html"), Route::NotFound, "nor is the app's file name");
        assert_eq!(route("assets/app.css"), Route::Lookup);
        assert_eq!(route("embra-web-ui_bg.wasm"), Route::Lookup);
        assert_eq!(route("nope"), Route::Lookup, "an unknown path is looked up and found missing");
        // The other door's page is neither this door's app nor a file.
        assert_eq!(route("embraOS_Epoch_Swarm"), Route::OtherDoor);
        assert_eq!(route("embraOS_Epoch_Swarm/x"), Route::OtherDoor);
        assert_eq!(route("embraOS_Epoch"), Route::Lookup, "a path that only begins like a page's is a file's");
    }

    #[test]
    fn the_swarm_door_routes_its_own_page_and_names_the_consoles() {
        let route = |path| route(Door::Swarm, path);
        assert_eq!(route("embraOS_Epoch_Swarm"), Route::App);
        assert_eq!(route("embraOS_Epoch_Swarm/"), Route::App);
        assert_eq!(route("embraOS_Epoch_Swarm/wire"), Route::App);
        assert_eq!(route("embraOS"), Route::OtherDoor);
        assert_eq!(route("embraOS/sessions"), Route::OtherDoor);
        assert_eq!(route("embraOS_Epoch_Swarmx"), Route::Lookup);
        assert_eq!(route(""), Route::NotFound);
        assert_eq!(route("index.html"), Route::NotFound);
        assert_eq!(route("assets/app.css"), Route::Lookup);
    }
}
