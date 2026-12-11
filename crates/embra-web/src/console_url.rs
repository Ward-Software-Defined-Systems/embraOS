//! `GET /api/console-url`: the console's URLs with the access token, for
//! the display console's menu.
//!
//! The boot banner prints the URLs once, on the serial line and on the
//! display, and the display console then covers its copy: an operator at
//! the machine's own screen has no way back to them, and a browser on
//! another machine cannot be pointed at the console without them. This
//! route gives them to the display console's own browser and to nobody
//! else. Its caller has passed the token gate like every other (`access.rs`),
//! and the console login where a passphrase is set (`login.rs`), so it holds
//! the token it is shown; and its connection comes from this
//! machine itself, a loopback peer, as cog's does (`https://127.0.0.1:3345`).
//! A browser elsewhere is refused: it has the URL it came by, and a script
//! on its page gets no way to read the token the HttpOnly cookie keeps from
//! it. Nothing here is logged.
//!
//! The URLs are the banner's (`embra_boot::net_lease::console_urls`), read
//! from the cards' records as they stand at the request: a lease that came
//! after the banner was printed is in the menu all the same.
//!
//! The swarm page (embraOS-Epoch-Swarm, experimental) has its rows too, and
//! the display has two URLs of its own (`display`): the console and the
//! swarm page on loopback, with the token and the display's flag
//! (`embra_boot::web::display_url`, which embrad starts the display on).
//! The two pages are two origins and the display follows no link to
//! another: it asks here and replaces its page (`embraKioskGo`).

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use embra_boot::net_lease::{self, Lease, Source};
use serde_json::{Value, json};

use crate::server::Peer;
use crate::state::AppState;

/// What a caller that is not on this machine is told. Never the token.
pub const ELSEWHERE: &str = "embraOS web console: the console's URL is shown on the machine's own display only.\n";

/// The banner's URLs, each with where it works, in the banner's order: the
/// console's, the swarm page's, and the display's own two. `local` is the
/// machine's name under `.local` while mDNS answers to it.
fn named_urls(token: &str, leases: &[Lease], local: Option<&str>) -> Value {
    let rows = |page: embra_boot::web::Page| -> Vec<Value> {
        embra_boot::web::page_urls(page, token, leases, local)
            .iter()
            .map(|u| {
                let place = match u.lease {
                    None if u.local => "on the network, at this machine's name under .local, from a system that resolves such names (mDNS, experimental)".to_string(),
                    None => "from the host of a QEMU VM, through its port forward".to_string(),
                    Some(l) if l.source == Source::Static => format!("on the network, at the address set for {} ({}/{})", l.interface, l.ip, l.prefix),
                    Some(l) => format!("on the network, at the address DHCP leased to this machine ({}/{})", l.ip, l.prefix),
                };
                json!({ "url": u.url, "where": place })
            })
            .collect()
    };
    json!({
        "urls": rows(embra_boot::web::Page::Console),
        "swarm_urls": rows(embra_boot::web::Page::Swarm),
        "display": {
            "console": embra_boot::web::display_url(embra_boot::web::Page::Console, token),
            "swarm": embra_boot::web::display_url(embra_boot::web::Page::Swarm, token),
        },
    })
}

pub async fn api_console_url(State(st): State<AppState>, ConnectInfo(Peer(peer)): ConnectInfo<Peer>) -> Response {
    if !embra_common::on_this_machine(peer.ip()) {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
            ELSEWHERE,
        )
            .into_response();
    }
    let local = embra_boot::mdns::name_in_use(&st.mdns_status);
    ([(header::CACHE_CONTROL, "no-store")], Json(named_urls(&st.token, &net_lease::read(), local.as_deref()))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    const T: &str = "0123456789abcdef0123456789abcdef";

    async fn ask(peer: &str) -> (StatusCode, String, String) {
        let (state, _input) = AppState::stub();
        let peer: SocketAddr = peer.parse().unwrap();
        let resp = api_console_url(State(state), ConnectInfo(Peer(peer))).await;
        let status = resp.status();
        let cache = resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16).await.unwrap();
        (status, cache, String::from_utf8(body.to_vec()).unwrap())
    }

    /// The display console's own browser, a loopback peer, is shown the
    /// URL with the token; nothing of it is cached.
    #[tokio::test]
    async fn the_machines_own_browser_is_shown_the_url_with_the_token() {
        for peer in ["127.0.0.1:41000", "[::1]:41000", "[::ffff:127.0.0.1]:41000"] {
            let (status, cache, body) = ask(peer).await;
            assert_eq!(status, StatusCode::OK, "{peer}");
            assert_eq!(cache, "no-store", "{peer}");
            let v: Value = serde_json::from_str(&body).unwrap();
            let first = v["urls"][0]["url"].as_str().unwrap();
            assert_eq!(first, format!("https://localhost:3345/embraOS?token={T}"), "{peer}");
        }
    }

    /// While embrad's record says mDNS answers to the machine's name, the
    /// display's browser is shown the URL at that name too.
    #[tokio::test]
    async fn the_machines_name_under_local_is_shown_from_embrads_record() {
        let (state, _input) = AppState::stub();
        let running = embra_boot::mdns::Status { state: embra_boot::mdns::State::Running, name: Some("orrery.local".to_string()), reason: None };
        embra_boot::mdns::write_status(&state.mdns_status, &running).unwrap();
        let resp = api_console_url(State(state), ConnectInfo(Peer("127.0.0.1:41000".parse().unwrap()))).await;
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let urls: Vec<&str> = v["urls"].as_array().unwrap().iter().map(|r| r["url"].as_str().unwrap()).collect();
        assert_eq!(urls.last().copied(), Some(format!("https://orrery.local:3345/embraOS?token={T}").as_str()), "{urls:?}");
    }

    /// A caller elsewhere holds the token already (it passed the gate) and
    /// is told nothing more: no token in the answer, whatever its address.
    #[tokio::test]
    async fn a_browser_elsewhere_is_refused_and_told_no_token() {
        for peer in ["10.0.2.2:50112", "192.168.1.20:50112", "[2001:db8::7]:50112", "[::ffff:10.0.2.2]:50112"] {
            let (status, cache, body) = ask(peer).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{peer}");
            assert_eq!(cache, "no-store", "{peer}");
            assert_eq!(body, ELSEWHERE, "{peer}");
            assert!(!body.contains(T), "{peer}");
        }
    }

    /// The rows are the banner's URLs in the banner's order: QEMU's port
    /// forward always, the leased address when the machine has one of its
    /// own.
    #[test]
    fn the_urls_are_the_banners_each_with_where_it_works() {
        // No address on a network: the forwarded one alone.
        let alone = named_urls(T, &[], None);
        assert_eq!(alone["urls"].as_array().unwrap().len(), 1);
        assert_eq!(alone["urls"][0]["url"], format!("https://localhost:3345/embraOS?token={T}"));
        assert!(alone["urls"][0]["where"].as_str().unwrap().contains("port forward"));

        let leases = [
            net_lease::parse("interface=eth0\nip=10.20.0.5\nmask=24\nmetric=102\nsource=static\n").unwrap(),
            net_lease::parse("interface=eth1\nip=192.168.1.42\nmask=24\nrouter=192.168.1.1\ndns=192.168.1.1\nmetric=103\nsource=dhcp\n").unwrap(),
        ];
        let rows = named_urls(T, &leases, None);
        let urls: Vec<&str> = rows["urls"].as_array().unwrap().iter().map(|r| r["url"].as_str().unwrap()).collect();
        assert_eq!(urls, net_lease::console_urls(T, &leases, None).iter().map(|u| u.url.as_str()).collect::<Vec<_>>());
        assert_eq!(urls.len(), 3, "a row for every address");
        assert_eq!(rows["urls"][1]["where"], "on the network, at the address set for eth0 (10.20.0.5/24)");
        assert_eq!(rows["urls"][2]["where"], "on the network, at the address DHCP leased to this machine (192.168.1.42/24)");
        // The console's rows are the banner's own function's, as before the swarm page had rows.
        assert_eq!(urls, embra_boot::web::page_urls(embra_boot::web::Page::Console, T, &leases, None).iter().map(|u| u.url.as_str()).collect::<Vec<_>>());

        // While mDNS answers to the machine's name, a row at that name follows the addresses, for both pages.
        let named = named_urls(T, &leases, Some("orrery.local"));
        assert_eq!(named["urls"][3]["url"], format!("https://orrery.local:3345/embraOS?token={T}"));
        assert_eq!(named["urls"][3]["where"], "on the network, at this machine's name under .local, from a system that resolves such names (mDNS, experimental)");
        assert_eq!(named["swarm_urls"][3]["url"], format!("https://orrery.local:3346/embraOS_Epoch_Swarm?token={T}"));
    }

    /// The swarm page's rows are the console's addresses on its own port
    /// and path, and the display has its two pages on loopback, each with
    /// the token and the display's flag: what embrad starts the display on.
    #[test]
    fn the_swarm_pages_urls_and_the_displays_two_are_shown_with_the_consoles() {
        let leases = [net_lease::parse("interface=eth0\nip=10.20.0.5\nmask=24\nmetric=102\nsource=static\n").unwrap()];
        let shown = named_urls(T, &leases, None);
        let swarm: Vec<&str> = shown["swarm_urls"].as_array().unwrap().iter().map(|r| r["url"].as_str().unwrap()).collect();
        assert_eq!(swarm, [format!("https://localhost:3346/embraOS_Epoch_Swarm?token={T}"), format!("https://10.20.0.5:3346/embraOS_Epoch_Swarm?token={T}")]);
        assert_eq!(shown["swarm_urls"][1]["where"], shown["urls"][1]["where"], "an address works for both pages");
        assert_eq!(shown["display"]["console"], format!("https://127.0.0.1:3345/embraOS?token={T}&kiosk=1"));
        assert_eq!(shown["display"]["swarm"], format!("https://127.0.0.1:3346/embraOS_Epoch_Swarm?token={T}&kiosk=1"));
        assert_eq!(shown["display"]["console"], embra_boot::web::display_url(embra_boot::web::Page::Console, T));
        // The page script goes only to a URL of this shape, and the page's own path is the script's.
        let script = crate::theme_contract::TERMINAL_PAGE;
        assert!(script.contains("url.indexOf(\"https://127.0.0.1:\") !== 0"));
        assert!(script.contains(&format!("const KIOSK_SWARM_PATH = \"{}\";", embra_boot::web::SWARM_PATH)));
        assert!(script.contains("data.display && data.display[page]") && script.contains("(embraKioskOnSwarm() ? data.swarm_urls : data.urls)"));
    }
}
