//! The web console's two pages: the console itself, and the swarm page
//! (experimental) on a port of its own. Where each is served, and the URLs
//! the boot banner prints for it: the one through QEMU's port forward
//! always, then one for every address this machine holds on a network.
//!
//! embrad prints them and starts the display console on one of them,
//! embra-web serves them, and the launchers forward both ports.

use crate::net_lease::{ConsoleUrl, Lease, QEMU_USER_IP};

/// The console's port, on every interface.
pub const CONSOLE_PORT: u16 = 3345;
/// The one path the console is served at.
pub const CONSOLE_PATH: &str = "/embraOS";

/// The swarm page's port, on every interface. The swarm's bus has the same
/// number on UDP (`swarm::BUS_PORT`).
pub const SWARM_PORT: u16 = 3346;
/// The one path the swarm page is served at.
pub const SWARM_PATH: &str = "/embraOS_Epoch_Swarm";

/// The flags embrad hands the web console its two doors with: each takes
/// the number of a descriptor, a socket that listens on the page's port.
/// embrad opens both before any service runs and holds them for as long as
/// the machine is up, so the ports are taken at every moment, also while
/// the web console is started again. A port that was free in that moment
/// could be bound by any program of the machine, and the display console,
/// which verifies no certificate on loopback, opened its page there with
/// the access token in its URL.
pub const CONSOLE_DOOR_FLAG: &str = "--console-door";
pub const SWARM_DOOR_FLAG: &str = "--swarm-door";

/// One of the web console's pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Console,
    Swarm,
}

impl Page {
    pub const fn port(self) -> u16 {
        match self {
            Page::Console => CONSOLE_PORT,
            Page::Swarm => SWARM_PORT,
        }
    }

    pub const fn path(self) -> &'static str {
        match self {
            Page::Console => CONSOLE_PATH,
            Page::Swarm => SWARM_PATH,
        }
    }
}

/// A page's URL at `host`, with the access token.
fn url(page: Page, host: &str, token: &str) -> String {
    format!("https://{host}:{}{}?token={token}", page.port(), page.path())
}

/// The URLs of a page: the one through QEMU's port forward first, then one
/// for every address this machine holds on a network (a lease on a bridged
/// network or a real host, an address the operator set), then one at its
/// name under `.local` while mDNS answers to it (`local`, from
/// `crate::mdns::name_in_use`; experimental). QEMU's user-network address
/// gets no line: it is unreachable from outside the VM.
pub fn page_urls<'a>(page: Page, token: &str, leases: &'a [Lease], local: Option<&str>) -> Vec<ConsoleUrl<'a>> {
    let mut urls = vec![ConsoleUrl { url: url(page, "localhost", token), lease: None, local: false }];
    for lease in leases.iter().filter(|l| l.ip != QEMU_USER_IP) {
        urls.push(ConsoleUrl { url: url(page, &lease.ip, token), lease: Some(lease), local: false });
    }
    if let Some(name) = local.filter(|name| crate::names::local_name_ok(name)) {
        urls.push(ConsoleUrl { url: url(page, name, token), lease: None, local: true });
    }
    urls
}

/// The swarm page's URLs: the console's addresses, on its own port and
/// path.
pub fn swarm_urls<'a>(token: &str, leases: &'a [Lease], local: Option<&str>) -> Vec<ConsoleUrl<'a>> {
    page_urls(Page::Swarm, token, leases, local)
}

/// The URL the machine's own display opens a page at: on loopback, with the
/// token and the display console's flag.
pub fn display_url(page: Page, token: &str) -> String {
    format!("https://127.0.0.1:{}{}?token={token}&kiosk=1", page.port(), page.path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_lease::{console_urls, parse};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    /// The swarm page is reached where the console is, on its own port and
    /// at its own path: one URL through QEMU's forward, one for each
    /// address the machine holds, none for QEMU's user-network address.
    #[test]
    fn the_swarm_pages_urls_are_the_consoles_addresses_on_its_own_port_and_path() {
        let fixed = parse("interface=eth0\nip=10.20.0.5\nmask=24\nmetric=102\nsource=static\n").unwrap();
        let leased = parse("interface=eth1\nip=192.168.1.42\nmask=24\nrouter=192.168.1.1\nmetric=103\nsource=dhcp\n").unwrap();
        let qemu = parse("interface=eth2\nip=10.0.2.15\nmask=24\nrouter=10.0.2.2\nmetric=104\nsource=dhcp\n").unwrap();
        let leases = [fixed, leased.clone(), qemu];

        let swarm = swarm_urls(TOKEN, &leases, None);
        assert_eq!(
            swarm.iter().map(|u| u.url.as_str()).collect::<Vec<_>>(),
            [
                "https://localhost:3346/embraOS_Epoch_Swarm?token=0123456789abcdef0123456789abcdef",
                "https://10.20.0.5:3346/embraOS_Epoch_Swarm?token=0123456789abcdef0123456789abcdef",
                "https://192.168.1.42:3346/embraOS_Epoch_Swarm?token=0123456789abcdef0123456789abcdef",
            ]
        );
        assert_eq!(swarm[0].lease, None);
        assert_eq!(swarm[2].lease, Some(&leased));

        // Address for address the console's, which stay as they were.
        let console = console_urls(TOKEN, &leases, None);
        assert_eq!(console.len(), swarm.len());
        for (console, swarm) in console.iter().zip(&swarm) {
            assert_eq!(console.lease, swarm.lease);
            assert_eq!(swarm.url, console.url.replace(":3345/embraOS?", ":3346/embraOS_Epoch_Swarm?"));
        }
        assert_eq!(swarm_urls(TOKEN, &[], None).len(), 1, "no address at all: the forwarded one");
    }

    /// While mDNS answers to the machine's name, each page has a URL at
    /// that name, after its addresses: from the record, while the responder
    /// starts, asks or runs, and not on a conflict, when the name is
    /// another machine's, nor while it is off, held off or cannot run.
    #[test]
    fn the_local_name_gets_a_url_of_its_own_while_mdns_is_on() {
        let leased = parse("interface=eth1\nip=192.0.2.42\nmask=24\nmetric=103\nsource=dhcp\n").unwrap();
        let leases = [leased];
        let console = console_urls(TOKEN, &leases, Some("orrery.local"));
        assert_eq!(
            console.iter().map(|u| (u.url.as_str(), u.local)).collect::<Vec<_>>(),
            [
                ("https://localhost:3345/embraOS?token=0123456789abcdef0123456789abcdef", false),
                ("https://192.0.2.42:3345/embraOS?token=0123456789abcdef0123456789abcdef", false),
                ("https://orrery.local:3345/embraOS?token=0123456789abcdef0123456789abcdef", true),
            ]
        );
        assert_eq!(console[2].lease, None);
        assert_eq!(swarm_urls(TOKEN, &[], Some("orrery.local"))[1].url, "https://orrery.local:3346/embraOS_Epoch_Swarm?token=0123456789abcdef0123456789abcdef");
        assert_eq!(console_urls(TOKEN, &leases, Some("orrery.lan")).len(), 2, "no name under .local, no line");

        use crate::mdns::{State, Status};
        let named = |state: State| Status { state, name: Some("orrery.local".to_string()), reason: None };
        for state in [State::Starting, State::Probing, State::Running] {
            assert_eq!(named(state).name_in_use(), Some("orrery.local"), "{state:?}");
        }
        for state in [State::Off, State::Disabled, State::Conflict, State::Unavailable] {
            assert_eq!(named(state).name_in_use(), None, "{state:?}");
        }
        assert_eq!(Status::of(State::Running).name_in_use(), None, "no name in the record");
        let dir = std::env::temp_dir().join(format!("embra-boot-name-in-use-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("mdns-status");
        assert_eq!(crate::mdns::name_in_use(&record), None, "no record");
        crate::mdns::write_status(&record, &named(State::Running)).unwrap();
        assert_eq!(crate::mdns::name_in_use(&record).as_deref(), Some("orrery.local"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The display console is opened on loopback with the token and its
    /// flag, at the page it is to show.
    #[test]
    fn the_display_opens_each_page_on_loopback_with_the_token_and_its_flag() {
        assert_eq!(display_url(Page::Console, TOKEN), format!("https://127.0.0.1:3345/embraOS?token={TOKEN}&kiosk=1"));
        assert_eq!(
            display_url(Page::Swarm, TOKEN),
            format!("https://127.0.0.1:3346/embraOS_Epoch_Swarm?token={TOKEN}&kiosk=1")
        );
    }
}
