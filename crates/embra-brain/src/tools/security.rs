use std::sync::OnceLock;
use std::time::Duration;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use futures::StreamExt;

use crate::db::WardsonDbClient;

// SSH paths on the writable DATA partition (rootfs is read-only SquashFS)
pub(crate) const SSH_KEY_PATH: &str = "/embra/workspace/.ssh/id_ed25519";
pub(crate) const SSH_KNOWN_HOSTS: &str = "/embra/workspace/.ssh/known_hosts";

/// The storage mounts and the flags the boot gives each one: the rootfs a
/// read-only SquashFS; STATE and DATA `nosuid,nodev,noexec` (embra-init);
/// the workspace bind remounted with the same flags and the ephemeral
/// tmpfs `nosuid,nodev,noexec` (embrad's `mount.rs`). `security_check`
/// reads `/proc/mounts` and prints each mount's options against this
/// table: the storage integrity flags its description promises.
const STORAGE_MOUNTS: [(&str, &[&str]); 5] = [
    ("/", &["ro"]),
    ("/embra/state", &["nosuid", "nodev", "noexec"]),
    ("/embra/data", &["nosuid", "nodev", "noexec"]),
    ("/embra/workspace", &["nosuid", "nodev", "noexec"]),
    ("/embra/ephemeral", &["nosuid", "nodev", "noexec"]),
];

/// The `Storage:` block of `security_check` from the text of
/// `/proc/mounts`: one line per mount of `STORAGE_MOUNTS` with its
/// filesystem type, its options as the kernel reports them and a verdict,
/// `ok` or `MISSING` with the expected flags the options lack. A mount
/// point listed more than once is read from its last line, the one in
/// effect; a mount point not listed is `not mounted`.
fn storage_report(mounts: &str) -> String {
    let mut out = String::from("Storage:\n");
    for (point, expected) in STORAGE_MOUNTS {
        let Some(line) = mounts.lines().rfind(|l| l.split_whitespace().nth(1) == Some(point)) else {
            out.push_str(&format!("  {point:<17} not mounted\n"));
            continue;
        };
        let mut fields = line.split_whitespace().skip(2);
        let fstype = fields.next().unwrap_or("?");
        let options = fields.next().unwrap_or("");
        let missing: Vec<&str> = expected
            .iter()
            .copied()
            .filter(|flag| !options.split(',').any(|o| o == *flag))
            .collect();
        let verdict = if missing.is_empty() {
            "ok".to_string()
        } else {
            format!("MISSING {}", missing.join(","))
        };
        out.push_str(&format!("  {point:<17} {fstype:<9} {options}  [{verdict}]\n"));
    }
    out
}

/// The `Encryption:` block of `security_check`: STATE and DATA, each as a
/// LUKS2 crypt mapping or not, from the kernel's mount table and sysfs.
fn encryption_report(mounts: &str, sysfs: &std::path::Path) -> String {
    let mut out = String::from("Encryption:\n");
    for (name, point) in [("STATE", "/embra/state"), ("DATA", "/embra/data")] {
        let source = mounts.lines().rev().find(|l| l.split_whitespace().nth(1) == Some(point)).and_then(|l| l.split_whitespace().next()).unwrap_or("");
        let said = match embra_boot::luks::mount_is_encrypted(mounts, sysfs, point) {
            Some(true) => format!("encrypted (LUKS2, {source})"),
            Some(false) => format!("not encrypted ({source})"),
            None => "not mounted".to_string(),
        };
        out.push_str(&format!("  {name:<6} {said}\n"));
    }
    out
}

/// The system overview the tool's description promises, and nothing it
/// does not. A block that joins is named there too.
pub async fn security_check(db: &WardsonDbClient) -> String {
    let mut output = String::from("=== Security Check ===\n");

    // Process count
    match super::subprocess("sh")
        .arg("-c")
        .arg("ls /proc/*/status 2>/dev/null | wc -l")
        .output()
        .await
    {
        Ok(out) => {
            let count = String::from_utf8_lossy(&out.stdout).trim().to_string();
            output.push_str(&format!("Processes: {}\n", count));
        }
        Err(_) => output.push_str("Processes: unavailable\n"),
    }

    // Load average
    match tokio::fs::read_to_string("/proc/loadavg").await {
        Ok(loadavg) => {
            output.push_str(&format!("Load average: {}\n", loadavg.trim()));
        }
        Err(_) => output.push_str("Load average: unavailable\n"),
    }

    // The TCP ports something listens on, from the kernel's two tables: a
    // socket bound on `::` (the web console's two ports, the swarm's link
    // port) is in `/proc/net/tcp6` alone.
    let mut tables = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = tokio::fs::read_to_string(table).await {
            tables.push(text);
        }
    }
    if tables.is_empty() {
        output.push_str("Listening ports: /proc/net/tcp unavailable\n");
    } else {
        let listening: Vec<String> = listening_tcp_ports(&tables).iter().map(u16::to_string).collect();
        if listening.is_empty() {
            output.push_str("Listening ports: none detected\n");
        } else {
            output.push_str(&format!("Listening ports: {}\n", listening.join(", ")));
        }
    }

    // The seal as the other status surfaces print it (`system_status`,
    // `GetMode`): re-verified now against the stored hash.
    output.push_str(&format!(
        "Soul: {}\n",
        crate::learning::seal_state(db).await.status_word()
    ));

    // The console login, as `/login` says it: never the hash.
    output.push_str(&format!("Console login: {}\n", crate::login::summary(&crate::login::Login::machine().standing())));

    // The storage mounts and their flags, from the kernel's own table.
    match tokio::fs::read_to_string("/proc/mounts").await {
        Ok(mounts) => {
            output.push_str(&storage_report(&mounts));
            output.push_str(&encryption_report(&mounts, std::path::Path::new("/sys")));
        }
        Err(_) => output.push_str("Storage: /proc/mounts unavailable\n"),
    }

    output
}

/// Check if an IP address is in a private/loopback range (RFC 1918 + loopback).
///
/// The gate of every SSH tool: they connect to these addresses and to no
/// other, and `/ssh-copy-id` refuses a host none of them would reach. A name is not resolved — only `localhost`
/// passes — so nothing can point a name at a public address after the check.
pub fn is_private_address(host: &str) -> bool {
    let ip: std::net::IpAddr = match host.parse() {
        Ok(ip) => ip,
        Err(_) => {
            // A name. It is never resolved: a resolved name could be pointed
            // at a public address between this check and ssh's own lookup.
            // `localhost` is the one name that passes; `not_private_denial`
            // tells the operator to give the address.
            return host == "localhost";
        }
    };

    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            // 127.0.0.0/8 (loopback)
            if octets[0] == 127 {
                return true;
            }
            // 10.0.0.0/8
            if octets[0] == 10 {
                return true;
            }
            // 172.16.0.0/12
            if octets[0] == 172 && (16..=31).contains(&octets[1]) {
                return true;
            }
            // 192.168.0.0/16
            if octets[0] == 192 && octets[1] == 168 {
                return true;
            }
            false
        }
        std::net::IpAddr::V6(v6) => {
            // ::1 loopback
            v6.is_loopback()
        }
    }
}

/// The denial every gate prints when `is_private_address` refuses `host`:
/// the ranges, and that a name is not resolved, so the operator gives the
/// address. One text for `ssh_remote_admin`, `ssh_session_start`,
/// `port_scan` and `/ssh-copy-id` (as "an ssh tool"); the tests pin its
/// first sentence.
pub fn not_private_denial(host: &str, tool: &str) -> String {
    format!(
        "Denied: '{host}' is not a private address. {tool} connects to RFC 1918 private ranges \
         (10.x.x.x, 172.16-31.x.x, 192.168.x.x) and loopback (127.x.x.x), given as addresses: \
         a name is not resolved, so give the host's IP address; `localhost` is the one name that passes."
    )
}

/// Default common ports list.
const COMMON_PORTS: &[(u16, &str)] = &[
    (21, "FTP"),
    (22, "SSH"),
    (23, "Telnet"),
    (25, "SMTP"),
    (53, "DNS"),
    (80, "HTTP"),
    (110, "POP3"),
    (143, "IMAP"),
    (443, "HTTPS"),
    (993, "IMAPS"),
    (995, "POP3S"),
    (3306, "MySQL"),
    (5432, "PostgreSQL"),
    (6379, "Redis"),
    (8080, "HTTP-Alt"),
    (8443, "HTTPS-Alt"),
    (27017, "MongoDB"),
];

/// Look up a COMMON_PORTS label or synthesize one.
fn port_label(p: u16) -> String {
    COMMON_PORTS
        .iter()
        .find(|&&(cp, _)| cp == p)
        .map(|&(_, s)| s.to_string())
        .unwrap_or_else(|| format!("port-{}", p))
}

/// Max number of ports selected from a user-supplied spec (comma/range mix).
/// Presets (`low`, `all`) are exempt — the operator has explicitly asked for them.
/// The ports of the listening sockets in the kernel's TCP tables
/// (`/proc/net/tcp`, `/proc/net/tcp6`), each once, in order. A line is a
/// socket: its second field the local address and port in hex, with the
/// port after the last colon, its fourth the state, `0A` for one that
/// listens. A socket bound on `::` takes both families and is listed in
/// the second table alone, which is why both are read.
fn listening_tcp_ports(tables: &[String]) -> Vec<u16> {
    let mut ports = std::collections::BTreeSet::new();
    for table in tables {
        for line in table.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() > 3
                && fields[3] == "0A"
                && let Some((_, port_hex)) = fields[1].rsplit_once(':')
                && let Ok(port) = u16::from_str_radix(port_hex, 16)
            {
                ports.insert(port);
            }
        }
    }
    ports.into_iter().collect()
}

const MAX_USER_PORTS: usize = 2048;

/// The scan's own budget. An `all` scan is 65,535 connects at two seconds
/// each under [`PORT_SCAN_IN_FLIGHT`], far past what the dispatcher allows;
/// the scan reports what it found by this point, with the count checked.
const PORT_SCAN_MAX: Duration = Duration::from_secs(120);
/// Connections in flight at once.
const PORT_SCAN_IN_FLIGHT: usize = 50;

/// Parse a port specification into a list of (port, label) pairs. Accepts:
/// - empty → default 17 common ports
/// - `web` / `db` → named presets
/// - `low` → 1–1024 (all well-known ports)
/// - `all` → 1–65535 (exhaustive; may take many minutes)
/// - otherwise comma-separated list, each token either `N` or `A-B`.
///   Duplicates are de-duplicated; total capped at `MAX_USER_PORTS`.
fn parse_port_spec(spec: &str) -> PortSpec {
    let spec = spec.trim();
    let preset = |ports: Vec<(u16, String)>| PortSpec { ports, ..Default::default() };
    if spec.is_empty() {
        return preset(COMMON_PORTS.iter().map(|&(p, s)| (p, s.to_string())).collect());
    }

    match spec {
        "web" => return preset(vec![
            (80, "HTTP".into()),
            (443, "HTTPS".into()),
            (8080, "HTTP-Alt".into()),
            (8443, "HTTPS-Alt".into()),
        ]),
        "db" => return preset(vec![
            (3306, "MySQL".into()),
            (5432, "PostgreSQL".into()),
            (6379, "Redis".into()),
            (27017, "MongoDB".into()),
            (5984, "CouchDB".into()),
        ]),
        "low" => return preset((1u16..=1024).map(|p| (p, port_label(p))).collect()),
        "all" => return preset((1u16..=65535).map(|p| (p, port_label(p))).collect()),
        _ => {}
    }

    // Generic parse: comma-separated tokens, each either "N" or "A-B".
    let mut out = PortSpec::default();
    let mut seen = std::collections::HashSet::<u16>::new();
    for tok in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (from, to) = tok.split_once('-').unwrap_or((tok, tok));
        let (Ok(start), Ok(end)) = (from.trim().parse::<u16>(), to.trim().parse::<u16>()) else {
            out.not_read.push(tok.to_string());
            continue;
        };
        if start > end {
            out.not_read.push(tok.to_string());
            continue;
        }
        for p in start..=end {
            if !seen.insert(p) {
                continue;
            }
            if out.ports.len() < MAX_USER_PORTS {
                out.ports.push((p, port_label(p)));
            } else {
                out.left_out += 1;
            }
        }
    }
    out
}

/// A port specification as it was read.
#[derive(Debug, Default)]
struct PortSpec {
    ports: Vec<(u16, String)>,
    /// How many ports of a list are past `MAX_USER_PORTS`.
    left_out: usize,
    /// The parts of a list that are neither a port nor a range.
    not_read: Vec<String>,
}

impl PortSpec {
    /// What a scan of this leaves out, a line each: without them "no open
    /// ports" was said of ports that no connection had gone to.
    fn not_scanned(&self) -> String {
        let mut out = String::new();
        if self.left_out > 0 {
            out.push_str(&format!("Not scanned: {} more ports of the list. A scan takes {MAX_USER_PORTS} ports of a list; the preset all takes every port.\n", self.left_out));
        }
        if !self.not_read.is_empty() {
            out.push_str(&format!("Not read in the port list, and not scanned: {}\n", self.not_read.join(", ")));
        }
        out
    }
}

/// Attempt banner grabbing on an open TCP connection.
async fn grab_banner(host: &str, port: u16) -> Option<String> {
    let addr = format!("{}:{}", host, port);
    let result = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&addr)).await;

    let mut stream = match result {
        Ok(Ok(s)) => s,
        _ => return None,
    };

    let mut buf = [0u8; 256];
    match tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => {
            let data = &buf[..n];
            let text = String::from_utf8_lossy(data);
            let banner = if text.starts_with("SSH-") {
                format!("SSH: {}", text.trim())
            } else if text.starts_with("HTTP/") {
                format!("HTTP: {}", text.lines().next().unwrap_or("").trim())
            } else if text.starts_with("220 ") {
                format!("SMTP/FTP: {}", text.trim())
            } else if text.starts_with("+OK") {
                format!("POP3: {}", text.trim())
            } else if text.starts_with("* OK") {
                format!("IMAP: {}", text.trim())
            } else {
                let preview: String = text.chars().take(64).collect();
                format!("Banner: {}", preview.trim())
            };
            Some(banner)
        }
        _ => None,
    }
}

/// TCP connect scan with port specs, banner grabbing, and concurrency.
/// Restricted to private/loopback addresses only (RFC 1918 + 127.0.0.0/8).
///
/// Param format: `<host> [ports]`
/// Port specs: empty (default 17 common), `80,443,8080`, `8000-8100`,
/// `8000-8100,443` (mixed), `web`, `db`, `low`, `all`.
/// The `port_scan` tool: its two fields as the model sent them, never
/// joined into one string and split again (Embra #25: a space inside
/// `host` was read as the start of the port spec). A host with a space in
/// it is not a private address and is refused as such.
pub async fn port_scan(host: &str, port_spec: &str) -> String {
    let host = host.trim();
    let port_spec = port_spec.trim();
    if host.is_empty() {
        return "Usage: port_scan <host> [ports]\n\
                Examples:\n  \
                  port_scan localhost              — default 17 common ports\n  \
                  port_scan 192.168.1.1 80,443     — specific ports\n  \
                  port_scan localhost 8000-8100    — port range\n  \
                  port_scan localhost 8000-8100,443 — mixed range and list\n  \
                  port_scan localhost web          — preset: 80, 443, 8080, 8443\n  \
                  port_scan localhost db           — preset: 3306, 5432, 6379, 27017, 5984\n  \
                  port_scan localhost low          — well-known 1-1024\n  \
                  port_scan localhost all          — exhaustive 1-65535 (cut at 120 s with what was found)\n\
                Custom ranges/lists are capped at 2048 distinct ports; presets are exempt.\n\
                Restricted to private/loopback addresses only."
            .into();
    }

    if !is_private_address(host) {
        return not_private_denial(host, "port_scan");
    }

    let spec = parse_port_spec(port_spec);
    if spec.ports.is_empty() {
        return format!("Could not parse port spec: '{}'", port_spec);
    }
    let not_scanned = spec.not_scanned();
    let ports = spec.ports;

    let total = ports.len();
    let mut output = format!("=== Port Scan: {} ({} ports) ===\n", host, total);

    let deadline = tokio::time::Instant::now() + PORT_SCAN_MAX;
    let Scanned { mut open_ports, checked, cut } = scan_ports(host, ports, deadline).await;

    // Sort by port number (extracted from the formatted string)
    open_ports.sort();

    if open_ports.is_empty() {
        output.push_str("No open ports found.\n");
    } else {
        output.push_str(&format!("{} open port(s) found:\n", open_ports.len()));
        for p in &open_ports {
            output.push_str(p);
            output.push('\n');
        }
    }
    if cut {
        output.push_str(&cut_note(checked, total));
    }
    output.push_str(&not_scanned);

    output
}

/// What a scan found by its deadline.
struct Scanned {
    /// One formatted line per open port, unsorted.
    open_ports: Vec<String>,
    /// How many ports were probed before the scan ended or was cut.
    checked: usize,
    /// Whether the deadline ended the scan with ports unchecked.
    cut: bool,
}

/// The ports, probed at most [`PORT_SCAN_IN_FLIGHT`] at once as a stream
/// rather than one task per port (an `all` scan is 65,535 of them), until
/// the last answers or `deadline` passes. Guard
/// `a_scan_past_its_deadline_is_cut_with_the_count_checked`.
async fn scan_ports(host: &str, ports: Vec<(u16, String)>, deadline: tokio::time::Instant) -> Scanned {
    let host_str = host.to_string();
    let mut probes = futures::stream::iter(ports)
        .map(|(port, label)| {
            let h = host_str.clone();
            async move { probe_port(&h, port, &label).await }
        })
        .buffer_unordered(PORT_SCAN_IN_FLIGHT);
    let mut open_ports = Vec::new();
    let mut checked = 0usize;
    let cut = loop {
        match tokio::time::timeout_at(deadline, probes.next()).await {
            Ok(Some(found)) => {
                checked += 1;
                if let Some(line) = found {
                    open_ports.push(line);
                }
            }
            Ok(None) => break false,
            Err(_) => break true,
        }
    };
    Scanned { open_ports, checked, cut }
}

/// One port: a connect under a two-second timeout, then a banner grab on
/// an open one. `Some(line)` for an open port.
async fn probe_port(host: &str, port: u16, label: &str) -> Option<String> {
    let addr = format!("{}:{}", host, port);
    let result = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&addr)).await;
    match result {
        Ok(Ok(stream)) => {
            drop(stream);
            let banner = grab_banner(host, port).await;
            let banner_str = banner.map(|b| format!(" [{}]", b)).unwrap_or_default();
            Some(format!("  {:>5} ({}) — OPEN{}", port, label, banner_str))
        }
        _ => None,
    }
}

/// The line a scan that ran out of its budget ends with.
fn cut_note(checked: usize, total: usize) -> String {
    format!(
        "Scan cut at {} s: {checked} of {total} ports checked. Narrow the port list to finish.\n",
        PORT_SCAN_MAX.as_secs()
    )
}

// ── SSH Remote Admin (EXPERIMENTAL) ──

/// Every ssh a tool runs: the child dies with its future (`subprocess`), so
/// a timed-out connection does not linger, and no client configuration file is read (`-F /dev/null`): the one under
/// the workspace would be the model's, and a configuration can name a
/// command for ssh to run. The callers name the key, the known-hosts file
/// and the host-key policy explicitly. Git's ssh is pinned the same way
/// (`engineering/git.rs::git_ssh_command`).
fn ssh_command() -> tokio::process::Command {
    let mut cmd = super::subprocess("ssh");
    cmd.arg("-F").arg("/dev/null");
    cmd
}

/// The comment `/ssh-keygen` writes into the key, which is what the
/// operator reads beside it in an `authorized_keys` file: the
/// intelligence's name (`SystemConfig.name`) as a slug — lowercased, ASCII
/// letters, digits and hyphens, a run of anything else one hyphen — at
/// `embraos`, so two instances' keys read apart. No name reads `embra`.
/// The comment is a label with no part in authentication, and a key
/// generated earlier keeps the comment it was made with.
pub(crate) fn ssh_key_comment(name: &str) -> String {
    let mut slug = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    let who = if slug.is_empty() { "embra" } else { slug };
    format!("{who}@embraos")
}

/// The line an operator runs on a host, as the user the ssh tools are to
/// log in as, to let this instance in: `pubkey` is the text of its public
/// key's file. The brain cannot do it: the key is the one it would log in
/// with, and it has no terminal to be asked a password on. The key stands
/// between two line breaks, since a file may end without one and an empty
/// line means nothing in it, and what the line makes is that user's alone.
pub(crate) fn authorize_line(pubkey: &str) -> Option<String> {
    let key = pubkey.lines().map(str::trim).find(|line| !line.is_empty())?.replace('\'', r"'\''");
    Some(format!(r"(umask 077; mkdir -p ~/.ssh; printf '\n%s\n' '{key}' >> ~/.ssh/authorized_keys)"))
}

/// What `/ssh-copy-id` answers for `target`, `user@host` or a host, or
/// nothing: the line, and where it is run.
pub(crate) fn authorize_words(target: &str, pubkey: &str) -> String {
    let target = target.trim();
    if target.contains(char::is_whitespace) {
        return "Usage: /ssh-copy-id [<user@host>]\nShows the line to run on a host that adds this instance's public key to the authorized_keys of the user who runs it.".to_string();
    }
    let (user, host) = target.rsplit_once('@').unwrap_or(("", target));
    if !host.is_empty() && !is_private_address(host) {
        return not_private_denial(host, "An ssh tool");
    }
    let Some(line) = authorize_line(pubkey) else {
        return "The public key's file is empty. /ssh-keygen rotate replaces the pair.".to_string();
    };
    let on = if host.is_empty() { "the host".to_string() } else { host.to_string() };
    let user = if user.is_empty() { "the user the ssh tools are to log in as".to_string() } else { user.to_string() };
    format!(
        "Run this on {on}, as {user}:\n\n{line}\n\nIt adds this instance's public key to that user's ~/.ssh/authorized_keys, and the ssh tools log in with the key. It is one line: where a narrow terminal broke it, join it again."
    )
}

/// What `/ssh-keygen` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SshKeygenAction {
    /// Generate the pair, or show the public key when one exists.
    ShowOrGenerate,
    /// Delete the pair and show the public key and fingerprint it had.
    Remove,
    /// Remove, then generate a new pair.
    Rotate,
}

/// `/ssh-keygen`'s usage: the answer to an argument that is neither of its
/// two words.
pub(crate) const SSH_KEYGEN_USAGE: &str = "Usage: /ssh-keygen [remove|rotate]\n  \
    (nothing)  generate the ed25519 key pair, or show the public key when one exists\n  \
    remove     delete the key pair and show the public key and fingerprint it had\n  \
    rotate     remove the pair, then generate a new one";

/// `/ssh-keygen`'s argument: nothing generates or shows; `remove` and
/// `rotate`, in any case, are themselves; anything else is the usage.
pub(crate) fn ssh_keygen_action(args: &str) -> Result<SshKeygenAction, String> {
    match args.trim().to_ascii_lowercase().as_str() {
        "" => Ok(SshKeygenAction::ShowOrGenerate),
        "remove" => Ok(SshKeygenAction::Remove),
        "rotate" => Ok(SshKeygenAction::Rotate),
        _ => Err(SSH_KEYGEN_USAGE.to_string()),
    }
}

/// The fingerprint of a public key line (`ssh-ed25519 <base64 blob>
/// [comment]`) as `ssh-keygen -lf` prints it: `SHA256:` and the digest of
/// the blob, base64 without padding. `None` when the line carries no blob
/// that decodes.
pub(crate) fn ssh_pub_key_fingerprint(pub_line: &str) -> Option<String> {
    use base64::Engine as _;
    use sha2::Digest as _;
    let blob = pub_line.split_whitespace().nth(1)?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(blob).ok()?;
    let digest = sha2::Sha256::digest(&bytes);
    Some(format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest)
    ))
}

/// Removes the key pair at `key_path`: the private key and its `.pub`.
/// `Ok(Some(line))` when there was a pair, with the public key line for the
/// operator to find in the hosts' `authorized_keys` (empty when the `.pub`
/// was already gone or unreadable); `Ok(None)` when neither file exists;
/// `Err` when a file that exists could not be removed. The handler is the
/// one writer under the workspace `.ssh` directory, which the write jail
/// fences for every tool (`jail::fence_owned_dirs`).
pub(crate) fn remove_ssh_key_pair(key_path: &Path) -> Result<Option<String>, String> {
    let pub_path = PathBuf::from(format!("{}.pub", key_path.display()));
    if !key_path.exists() && !pub_path.exists() {
        return Ok(None);
    }
    let pub_line = std::fs::read_to_string(&pub_path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    for path in [key_path, pub_path.as_path()] {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not remove {}: {e}", path.display())),
        }
    }
    Ok(Some(pub_line))
}

/// Ends the open SSH session when there is one, so no connection outlives a
/// key `/ssh-keygen remove` or `rotate` deletes: a ControlMaster that
/// authenticated with the key keeps serving without it. The message of
/// [`ssh_session_end`] when a session was open.
pub(crate) async fn close_ssh_session_if_open() -> Option<String> {
    let open = ssh_session_lock().lock().await.is_some();
    if open {
        Some(ssh_session_end().await)
    } else {
        None
    }
}

#[cfg(test)]
mod ssh_keygen_tests {
    use super::*;

    #[test]
    fn the_argument_is_nothing_remove_or_rotate() {
        assert_eq!(ssh_keygen_action("").unwrap(), SshKeygenAction::ShowOrGenerate);
        assert_eq!(ssh_keygen_action("   ").unwrap(), SshKeygenAction::ShowOrGenerate);
        assert_eq!(ssh_keygen_action("remove").unwrap(), SshKeygenAction::Remove);
        assert_eq!(ssh_keygen_action(" ROTATE ").unwrap(), SshKeygenAction::Rotate);
        let err = ssh_keygen_action("revoke").unwrap_err();
        assert!(err.starts_with("Usage: /ssh-keygen [remove|rotate]"), "{err}");
        assert!(err.contains("rotate     remove the pair"), "{err}");
    }

    /// `ssh-keygen -lf` on this key printed
    /// `256 SHA256:BmTa18YlPJLOiGisKsRc+NSXkMOuA42qNZef+qdopn0 fixture@test (ED25519)`.
    #[test]
    fn the_fingerprint_is_the_one_ssh_keygen_prints() {
        const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJfyshnM/h6A/wSUJTXbZvbs1qwSehyRqvVWlec5p7qI";
        const PRINT: &str = "SHA256:BmTa18YlPJLOiGisKsRc+NSXkMOuA42qNZef+qdopn0";
        assert_eq!(
            ssh_pub_key_fingerprint(&format!("ssh-ed25519 {BLOB} fixture@test")).unwrap(),
            PRINT
        );
        assert_eq!(ssh_pub_key_fingerprint(&format!("ssh-ed25519 {BLOB}")).unwrap(), PRINT);
        assert!(ssh_pub_key_fingerprint("ssh-ed25519").is_none());
        assert!(ssh_pub_key_fingerprint("ssh-ed25519 not*base64 c").is_none());
        assert!(ssh_pub_key_fingerprint("").is_none());
    }

    #[test]
    fn removing_the_pair_returns_the_public_line_and_a_missing_pair_is_none() {
        let dir = std::env::temp_dir().join(format!("brain-ssh-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("id_ed25519");
        let pub_path = dir.join("id_ed25519.pub");
        assert_eq!(remove_ssh_key_pair(&key).unwrap(), None, "nothing to remove");

        std::fs::write(&key, "private").unwrap();
        std::fs::write(&pub_path, "ssh-ed25519 AAAA fixture@test\n").unwrap();
        assert_eq!(
            remove_ssh_key_pair(&key).unwrap(),
            Some("ssh-ed25519 AAAA fixture@test".to_string())
        );
        assert!(!key.exists() && !pub_path.exists(), "both files gone");

        std::fs::write(&key, "private").unwrap();
        assert_eq!(remove_ssh_key_pair(&key).unwrap(), Some(String::new()), "no .pub to show");
        assert!(!key.exists());

        std::fs::write(&pub_path, "ssh-ed25519 BBBB fixture@test").unwrap();
        assert_eq!(
            remove_ssh_key_pair(&key).unwrap(),
            Some("ssh-ed25519 BBBB fixture@test".to_string()),
            "a stray .pub is removed too"
        );
        assert!(!pub_path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod ssh_key_comment_tests {
    use super::ssh_key_comment;

    #[test]
    fn the_key_comment_is_the_instances_name_as_a_slug() {
        assert_eq!(ssh_key_comment("Meridian"), "meridian@embraos");
        assert_eq!(ssh_key_comment("Pathfinder Prime"), "pathfinder-prime@embraos");
        assert_eq!(ssh_key_comment("  Ode_7!  "), "ode-7@embraos");
        assert_eq!(ssh_key_comment("Émile"), "mile@embraos", "ASCII only, by design");
        for empty in ["", "   ", "!!!", "_-_"] {
            assert_eq!(ssh_key_comment(empty), "embra@embraos", "{empty:?}");
        }
    }
}

struct SshSession {
    user_host: String,      // "user@host"
    control_path: String,   // "/tmp/embra-ssh-{uuid}"
}

/// Ends the master of a session: it put itself into the background, so no
/// child of ours reaches it, and a socket that is left opens nothing.
async fn end_master(session: &SshSession) -> bool {
    let told = tokio::time::timeout(
        Duration::from_secs(5),
        ssh_command()
            .arg("-O").arg("exit")
            .arg("-o").arg(format!("ControlPath={}", session.control_path))
            .arg("--")
            .arg(&session.user_host)
            .output(),
    )
    .await;
    let _ = std::fs::remove_file(&session.control_path);
    matches!(told, Ok(Ok(_)))
}

/// A session that is being opened. One that is not taken over by the record
/// of the open session is ended, however the opening ended: by a failure, by
/// the operator's stop or by the end of the call's time, both of which drop
/// it. A stopped start left the connection open, and on no record that
/// `ssh_session_end` goes by.
struct Opening(Option<SshSession>);

impl Opening {
    fn on_record(mut self) -> Option<SshSession> {
        self.0.take()
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            tokio::spawn(async move { end_master(&session).await });
        }
    }
}

fn ssh_session_lock() -> &'static tokio::sync::Mutex<Option<SshSession>> {
    static SSH_SESSION: OnceLock<tokio::sync::Mutex<Option<SshSession>>> = OnceLock::new();
    SSH_SESSION.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// Parse an SSH target string into (user, host, port). Supported forms:
/// - `user@host`       → (user, host, 22)
/// - `host`            → (root, host, 22)
/// - `user@host:port`  → (user, host, port)
/// - `host:port`       → (root, host, port)
///
/// If `port` is present but unparseable, it is silently ignored and 22 is
/// used (keeps the caller's `is_private_address` path robust; bad input still
/// fails the RFC 1918 check or the subsequent SSH connection, not this parser).
/// IPv6 bracketed hosts (`[::1]:22`) are deliberately not supported in this
/// pass — the existing `is_private_address` check only handles v4/v6 without
/// brackets, and adding full IPv6 URI parsing is out of scope here.
///
/// A user or host that begins with `-` is refused: ssh would read it as an
/// option (`-oProxyCommand=…` runs a command locally before any
/// connection). The user reaches ssh as `-l user` and the host alone, never
/// as one `user@host` argument.
fn parse_ssh_target(target: &str) -> Result<(String, String, u16), String> {
    if target.chars().any(char::is_whitespace) {
        return Err(
            "Denied: ssh target contains whitespace; give it as user@host or host[:port] with no spaces"
                .to_string(),
        );
    }
    let (user_part, host_port) = if let Some(at_pos) = target.find('@') {
        (target[..at_pos].to_string(), &target[at_pos + 1..])
    } else {
        ("root".to_string(), target)
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(pnum) if pnum > 0 => (h.to_string(), pnum),
            _ => (host_port.to_string(), 22),
        },
        None => (host_port.to_string(), 22),
    };
    for (what, value) in [("user", user_part.as_str()), ("host", host.as_str())] {
        if value.starts_with('-') {
            return Err(format!(
                "Denied: ssh {what} '{value}' begins with '-', which ssh would read as an option"
            ));
        }
    }
    Ok((user_part, host, port))
}

#[cfg(test)]
mod storage_report_tests {
    use super::{encryption_report, storage_report};

    /// `/proc/mounts` as the OS shows it once embra-init and embrad have
    /// mounted: the rootfs read-only, the four writable mounts with the
    /// three flags, the workspace a bind of DATA.
    const BOOTED: &str = "\
/dev/vda2 / squashfs ro,relatime,errors=continue 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
devtmpfs /dev devtmpfs rw,nosuid,relatime,size=1986104k,nr_inodes=496526,mode=755 0 0
/dev/vda3 /embra/state ext4 rw,nosuid,nodev,noexec,relatime 0 0
/dev/vda4 /embra/data ext4 rw,nosuid,nodev,noexec,relatime 0 0
tmpfs /embra/ephemeral tmpfs rw,nosuid,nodev,noexec,relatime,size=524288k 0 0
/dev/vda4 /embra/workspace ext4 rw,nosuid,nodev,noexec,relatime 0 0
";

    fn words(report: &str, point: &str) -> Vec<String> {
        report
            .lines()
            .find(|l| l.split_whitespace().next() == Some(point))
            .unwrap_or_else(|| panic!("no line for {point} in {report}"))
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_boot_mount_reads_ok_and_a_flag_that_is_lacking_is_named() {
        let report = storage_report(BOOTED);
        assert_eq!(report.lines().next(), Some("Storage:"));
        assert_eq!(report.lines().count(), 6, "{report}");
        for line in report.lines().skip(1) {
            assert!(line.ends_with("  [ok]"), "{line}");
        }
        assert_eq!(words(&report, "/"), ["/", "squashfs", "ro,relatime,errors=continue", "[ok]"]);
        assert_eq!(
            words(&report, "/embra/ephemeral"),
            ["/embra/ephemeral", "tmpfs", "rw,nosuid,nodev,noexec,relatime,size=524288k", "[ok]"]
        );

        let relaxed = BOOTED
            .replace("/embra/data ext4 rw,nosuid,nodev,noexec,relatime", "/embra/data ext4 rw,nosuid,nodev,relatime")
            .replace("/ squashfs ro,", "/ squashfs rw,");
        let report = storage_report(&relaxed);
        assert_eq!(words(&report, "/"), ["/", "squashfs", "rw,relatime,errors=continue", "[MISSING", "ro]"]);
        assert_eq!(
            words(&report, "/embra/data"),
            ["/embra/data", "ext4", "rw,nosuid,nodev,relatime", "[MISSING", "noexec]"]
        );
        assert_eq!(
            words(&report, "/embra/state"),
            ["/embra/state", "ext4", "rw,nosuid,nodev,noexec,relatime", "[ok]"]
        );
    }

    #[test]
    fn an_absent_mount_is_said_and_an_over_mount_is_read_from_its_last_line() {
        let without_workspace: String = BOOTED
            .lines()
            .filter(|l| !l.contains("/embra/workspace"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(
            words(&storage_report(&without_workspace), "/embra/workspace"),
            ["/embra/workspace", "not", "mounted"]
        );

        // A plain bind over the hardened one is what is in effect ...
        let relaxed_last = format!("{BOOTED}/dev/vda4 /embra/workspace ext4 rw,relatime 0 0\n");
        assert_eq!(
            words(&storage_report(&relaxed_last), "/embra/workspace"),
            ["/embra/workspace", "ext4", "rw,relatime", "[MISSING", "nosuid,nodev,noexec]"]
        );
        // ... and the remount's line after it is, again.
        let hardened_last =
            format!("{relaxed_last}/dev/vda4 /embra/workspace ext4 rw,nosuid,nodev,noexec,relatime 0 0\n");
        assert_eq!(
            words(&storage_report(&hardened_last), "/embra/workspace"),
            ["/embra/workspace", "ext4", "rw,nosuid,nodev,noexec,relatime", "[ok]"]
        );

        // A mount point is matched whole, and an empty table names every mount.
        assert_eq!(
            words(&storage_report("/dev/vda4 /embra/data2 ext4 rw,nosuid,nodev,noexec 0 0\n"), "/embra/data"),
            ["/embra/data", "not", "mounted"]
        );
        let empty = storage_report("");
        assert_eq!(empty.lines().count(), 6, "{empty}");
        assert!(empty.lines().skip(1).all(|l| l.ends_with(" not mounted")), "{empty}");
    }

    /// `/proc/mounts` of an encrypted machine: STATE and DATA from their
    /// crypt mappings, the workspace a bind of DATA's.
    const ENCRYPTED: &str = "\
/dev/vda2 / squashfs ro,relatime,errors=continue 0 0
/dev/mapper/embra-state /embra/state ext4 rw,nosuid,nodev,noexec,relatime 0 0
/dev/mapper/embra-data /embra/data ext4 rw,nosuid,nodev,noexec,relatime 0 0
tmpfs /embra/ephemeral tmpfs rw,nosuid,nodev,noexec,relatime,size=524288k 0 0
/dev/mapper/embra-data /embra/workspace ext4 rw,nosuid,nodev,noexec,relatime 0 0
";

    fn sysfs_with_mappings(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("embra-brain-security-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dev, name) in [("dm-0", "embra-state"), ("dm-1", "embra-data")] {
            let dm = root.join("class/block").join(dev).join("dm");
            std::fs::create_dir_all(&dm).unwrap();
            std::fs::write(dm.join("name"), format!("{name}\n")).unwrap();
            std::fs::write(dm.join("uuid"), format!("CRYPT-LUKS2-0011-{name}\n")).unwrap();
        }
        root
    }

    #[test]
    fn the_encryption_block_names_each_volume_as_encrypted_or_not() {
        let sysfs = sysfs_with_mappings("block");
        let report = encryption_report(ENCRYPTED, &sysfs);
        assert_eq!(report, "Encryption:\n  STATE  encrypted (LUKS2, /dev/mapper/embra-state)\n  DATA   encrypted (LUKS2, /dev/mapper/embra-data)\n");
        let report = encryption_report(BOOTED, &sysfs);
        assert_eq!(report, "Encryption:\n  STATE  not encrypted (/dev/vda3)\n  DATA   not encrypted (/dev/vda4)\n");
        let report = encryption_report("tmpfs /embra/state tmpfs rw 0 0\n", &sysfs);
        assert!(report.contains("STATE  not encrypted (tmpfs)") && report.contains("DATA   not mounted"), "{report}");
        std::fs::remove_dir_all(&sysfs).unwrap();
    }

    #[test]
    fn every_boot_mount_reads_ok_on_a_mapping_too() {
        let report = storage_report(ENCRYPTED);
        for point in ["/", "/embra/state", "/embra/data", "/embra/workspace", "/embra/ephemeral"] {
            assert_eq!(words(&report, point).last().map(String::as_str), Some("[ok]"), "{point} in {report}");
        }
    }
}

#[cfg(test)]
mod private_address_tests {
    use super::{
        is_private_address, parse_ssh_target, port_scan, ssh_remote_admin, ssh_remote_admin_argv,
        ssh_session_start,
    };

    #[test]
    fn a_target_with_whitespace_is_refused() {
        // The bypassing shape from the Part 3 log: a space splits off a
        // second token. The parser refuses any whitespace outright. Every
        // row reaches it whole through `ssh_session_start` and, since the
        // typed fields stopped being joined and split (Embra #25), through
        // `ssh_remote_admin` as well; the one-shot path's own guard is
        // `a_spaced_target_on_the_one_shot_path_is_refused_before_ssh_runs`.
        for t in [
            "root@192.168.1.10 -oProxyCommand=id",
            "192.168.1.10\t-oProxyCommand=id",
            "192.168.1.10\n-oProxyCommand=id",
            " 192.168.1.10",
        ] {
            let e = parse_ssh_target(t).unwrap_err();
            assert!(e.contains("whitespace"), "{t}: {e}");
        }
        assert_eq!(
            parse_ssh_target("root@192.168.1.10").unwrap(),
            ("root".to_string(), "192.168.1.10".to_string(), 22)
        );
    }

    #[test]
    fn ssh_remote_admin_puts_a_double_dash_before_the_destination() {
        // An option-shaped remote command sits after `--`, where ssh reads
        // it as the command and never permutes it ahead of the destination.
        let argv = ssh_remote_admin_argv("root", "192.168.1.10", 22, "-oProxyCommand=id true");
        let dd = argv.iter().position(|a| a == "--").expect("-- present");
        assert_eq!(
            &argv[dd + 1..],
            &[
                "192.168.1.10".to_string(),
                "-oProxyCommand=id true".to_string()
            ]
        );
        assert!(argv[..dd].iter().any(|a| a == "-l"), "options precede --");
    }

    #[test]
    fn the_private_ranges_and_loopback_pass() {
        for host in [
            "10.0.0.1",
            "10.255.255.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.20",
            "127.0.0.1",
            "127.8.9.10",
            "::1",
            "localhost",
        ] {
            assert!(is_private_address(host), "{host}");
        }
    }

    #[test]
    fn every_other_address_is_refused() {
        for host in [
            "8.8.8.8",
            // One step outside each range.
            "9.255.255.255",
            "11.0.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.167.255.255",
            "192.169.0.1",
            "126.255.255.255",
            "128.0.0.1",
            // Link-local, carrier-grade NAT, unspecified.
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            // IPv6 other than loopback, a private IPv4 address mapped into it too.
            "fc00::1",
            "2001:db8::1",
            "::ffff:10.0.0.1",
            // A name is not resolved, whatever it looks like.
            "example.com",
            "gitlab.ops.example",
            "10.0.0.1.example.com",
            "localhost.example.com",
            // Not an address.
            "",
            "10.0.0",
            "010.0.0.1",
            "10.0.0.1:22",
        ] {
            assert!(!is_private_address(host), "{host}");
        }
    }

    #[tokio::test]
    async fn the_ssh_tools_refuse_a_public_address_before_they_connect() {
        let out = ssh_remote_admin("root@8.8.8.8", "uptime").await;
        assert!(out.starts_with("Denied:"), "{out}");
        let out = ssh_session_start("root@8.8.8.8").await;
        assert!(out.starts_with("Denied:"), "{out}");
    }

    /// An option-shaped user is refused before ssh runs: as one `user@host`
    /// argument it would reach ssh's option parser, and `-oProxyCommand=…`
    /// runs a command locally before any connection (#8, #56).
    #[tokio::test]
    async fn an_option_shaped_ssh_user_is_refused_before_ssh_runs() {
        let out = ssh_session_start("-oProxyCommand=id@192.168.1.10").await;
        assert!(out.starts_with("Denied: ssh user"), "{out}");
        let out = ssh_remote_admin("-oProxyCommand=id@192.168.1.10", "uptime").await;
        assert!(out.starts_with("Denied: ssh user"), "{out}");
    }

    /// `port_scan` refuses a public host at its call site, before any
    /// connect; loopback is the positive control (#56).
    #[tokio::test]
    async fn port_scan_refuses_a_public_host_before_it_connects() {
        assert!(port_scan("8.8.8.8", "80").await.starts_with("Denied:"));
        assert!(!port_scan("127.0.0.1", "1-2").await.starts_with("Denied:"));
    }
}

#[cfg(test)]
mod parse_ssh_target_tests {
    use super::parse_ssh_target;

    #[test]
    fn bare_host_defaults_user_and_port() {
        assert_eq!(
            parse_ssh_target("192.168.1.10").unwrap(),
            ("root".into(), "192.168.1.10".into(), 22)
        );
    }

    #[test]
    fn user_at_host_keeps_port_default() {
        assert_eq!(
            parse_ssh_target("will@192.168.1.10").unwrap(),
            ("will".into(), "192.168.1.10".into(), 22)
        );
    }

    #[test]
    fn host_with_port_defaults_user() {
        assert_eq!(
            parse_ssh_target("192.168.1.10:2222").unwrap(),
            ("root".into(), "192.168.1.10".into(), 2222)
        );
    }

    #[test]
    fn user_at_host_with_port() {
        assert_eq!(
            parse_ssh_target("will@192.168.1.10:2222").unwrap(),
            ("will".into(), "192.168.1.10".into(), 2222)
        );
    }

    #[test]
    fn unparseable_port_falls_back_to_22() {
        // "abc" is not a valid port; the whole host_port is treated as the host.
        let (u, h, p) = parse_ssh_target("192.168.1.10:abc").unwrap();
        assert_eq!(u, "root");
        assert_eq!(p, 22);
        assert_eq!(h, "192.168.1.10:abc");
    }

    #[test]
    fn port_zero_falls_back_to_22() {
        let (_u, _h, p) = parse_ssh_target("host:0").unwrap();
        assert_eq!(p, 22);
    }

    /// An option-shaped user or host is refused, in the words the tools
    /// print; a plain target still parses (#8).
    #[test]
    fn an_option_shaped_user_or_host_is_refused() {
        let err = parse_ssh_target("-oProxyCommand=id@192.168.1.10").unwrap_err();
        assert!(err.starts_with("Denied: ssh user '-oProxyCommand=id'"), "{err}");
        let err = parse_ssh_target("-h").unwrap_err();
        assert!(err.starts_with("Denied: ssh host '-h'"), "{err}");
        let err = parse_ssh_target("will@-x:22").unwrap_err();
        assert!(err.starts_with("Denied: ssh host '-x'"), "{err}");
        assert!(parse_ssh_target("will@192.168.1.10:22").is_ok());
    }
}

/// The per-call arguments for the one-shot ssh, after `ssh_command`'s
/// `-F /dev/null`. `--` ends option parsing before the destination, so a
/// host or a remote command that begins with `-` is a positional and is
/// never permuted ahead of the destination to be read as a local option.
/// The destination and the command are the only positionals, in that order.
/// Guard `ssh_remote_admin_puts_a_double_dash_before_the_destination`.
fn ssh_remote_admin_argv(user: &str, host: &str, port: u16, command: &str) -> Vec<String> {
    vec![
        "-p".into(),
        port.to_string(),
        "-i".into(),
        SSH_KEY_PATH.into(),
        "-o".into(),
        format!("UserKnownHostsFile={SSH_KNOWN_HOSTS}"),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "PasswordAuthentication=no".into(),
        "-l".into(),
        user.into(),
        "--".into(),
        host.into(),
        command.into(),
    ]
}

/// Execute a single command on a remote host via SSH (EXPERIMENTAL). The
/// two fields as the model sent them: `target` is `host`, `user@host` or
/// `user@host:port`, and reaches `parse_ssh_target` whole, so a space in it
/// is refused there (Embra #25: the fields used to be joined with a space
/// and split again on the first one, which moved the rest of a spaced
/// target into the remote command). `ssh_remote_admin_argv`'s `--` keeps
/// the remote command a positional either way.
pub async fn ssh_remote_admin(target: &str, command: &str) -> String {
    let target = target.trim();
    if target.is_empty() || command.trim().is_empty() {
        return "Usage: ssh_remote_admin target=<host | user@host | user@host:port> command=<remote command>".into();
    }

    let (user, host, port) = match parse_ssh_target(target) {
        Ok(t) => t,
        Err(e) => return e,
    };

    if !is_private_address(&host) {
        return not_private_denial(&host, "ssh_remote_admin");
    }

    let host_display = if port == 22 {
        format!("{}@{}", user, host)
    } else {
        format!("{}@{}:{}", user, host, port)
    };

    let result = ssh_command()
        .args(ssh_remote_admin_argv(&user, &host, port, command))
        .output()
        .await;

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let code = output.status.code().unwrap_or(-1);

            format!(
                "[EXPERIMENTAL] SSH Remote Admin — use at your own risk\n\
                 Host: {}\n\
                 Command: {}\n\
                 Exit code: {}\n\n\
                 --- stdout ---\n{}\n\
                 --- stderr ---\n{}",
                host_display, command, code, stdout.trim(), stderr.trim()
            )
        }
        Err(e) => format!(
            "[EXPERIMENTAL] SSH Remote Admin — use at your own risk\n\
             Host: {}\n\
             Command: {}\n\
             Error: {}",
            host_display, command, e
        ),
    }
}

/// Open a persistent SSH session via ControlMaster (EXPERIMENTAL).
/// Param: `<user@host[:port]>` or `<host[:port]>` (default user: root, default port: 22)
pub async fn ssh_session_start(param: &str) -> String {
    if param.is_empty() {
        return "Usage: ssh_session_start <user@host> or ssh_session_start <user@host:port> or ssh_session_start <host>".into();
    }

    let (user, host, port) = match parse_ssh_target(param.trim()) {
        Ok(t) => t,
        Err(e) => return e,
    };

    if !is_private_address(&host) {
        return not_private_denial(&host, "ssh_session_start");
    }

    let mut lock = ssh_session_lock().lock().await;
    if lock.is_some() {
        return "An SSH session is already open. Use ssh_session_end first.".into();
    }

    let user_host = format!("{}@{}", user, host);
    let user_host_port_display = if port == 22 {
        user_host.clone()
    } else {
        format!("{}:{}", user_host, port)
    };
    let control_path = format!("/tmp/embra-ssh-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    let opening = Opening(Some(SshSession { user_host: user_host.clone(), control_path: control_path.clone() }));

    // Start ControlMaster in background (-MNf): authenticates, then backgrounds itself
    let master_result = tokio::time::timeout(
        Duration::from_secs(15),
        ssh_command()
            .arg("-MNf")
            .arg("-p").arg(port.to_string())
            .arg("-i").arg(SSH_KEY_PATH)
            .arg("-o").arg(format!("UserKnownHostsFile={}", SSH_KNOWN_HOSTS))
            .arg("-o").arg(format!("ControlPath={}", control_path))
            .arg("-o").arg("ControlPersist=no")
            .arg("-o").arg("StrictHostKeyChecking=accept-new")
            .arg("-o").arg("ConnectTimeout=10")
            .arg("-o").arg("BatchMode=yes")
            .arg("-o").arg("ServerAliveInterval=15")
            .arg("-o").arg("ServerAliveCountMax=3")
            .arg("-l").arg(&user)
            .arg("--")
            .arg(&host)
            .output(),
    )
    .await;

    match master_result {
        Ok(Ok(output)) if output.status.success() => {
            // ControlMaster backgrounded successfully — validate with a probe command.
            // Subsequent connections via the ControlPath socket inherit the
            // master's port, so `-p` is not needed here.
            let probe_result = tokio::time::timeout(
                Duration::from_secs(10),
                ssh_command()
                    .arg("-o").arg(format!("ControlPath={}", control_path))
                    .arg("--")
                    .arg(&user_host)
                    .arg("echo embra_probe_ok")
                    .output(),
            )
            .await;

            match probe_result {
                Ok(Ok(probe_out)) => {
                    let stdout = String::from_utf8_lossy(&probe_out.stdout);
                    if stdout.contains("embra_probe_ok") {
                        *lock = opening.on_record();
                        format!(
                            "[EXPERIMENTAL] SSH session opened to {}. Use ssh_session_exec to run commands, ssh_session_end to close.",
                            user_host_port_display
                        )
                    } else {
                        let stderr = String::from_utf8_lossy(&probe_out.stderr);
                        format!(
                            "[EXPERIMENTAL] SSH connection to {} failed: probe returned unexpected output. {}",
                            user_host_port_display, stderr.trim()
                        )
                    }
                }
                Ok(Err(e)) => format!("[EXPERIMENTAL] SSH connection to {} failed: {}", user_host_port_display, e),
                Err(_) => format!("[EXPERIMENTAL] SSH connection to {} failed: probe timed out", user_host_port_display),
            }
        }
        Ok(Ok(output)) => {
            // ControlMaster exited with non-zero — connection failed
            let stderr = String::from_utf8_lossy(&output.stderr);
            format!("[EXPERIMENTAL] SSH connection to {} failed: {}", user_host_port_display, stderr.trim())
        }
        Ok(Err(e)) => {
            format!("[EXPERIMENTAL] Failed to start SSH session: {}", e)
        }
        Err(_) => format!("[EXPERIMENTAL] SSH connection to {} failed: connection timed out", user_host_port_display),
    }
}

/// Run a command in the open SSH session (EXPERIMENTAL).
/// Each command runs as a discrete SSH process through the ControlMaster socket.
/// Param: command to execute
pub async fn ssh_session_exec(param: &str) -> String {
    if param.is_empty() {
        return "Usage: ssh_session_exec <command>".into();
    }

    let lock = ssh_session_lock().lock().await;
    let session = match lock.as_ref() {
        Some(s) => s,
        None => return "No SSH session open. Use ssh_session_start first.".into(),
    };

    // Check that the ControlMaster socket still exists
    if !std::path::Path::new(&session.control_path).exists() {
        return format!(
            "[EXPERIMENTAL] SSH session to {} lost — control socket missing. \
             Use ssh_session_end and start a new session.",
            session.user_host
        );
    }

    // Run command as a discrete SSH process through the ControlMaster socket
    let result = ssh_command()
        .arg("-o").arg(format!("ControlPath={}", session.control_path))
        .arg("-o").arg("ConnectTimeout=10")
        .arg("--")
        .arg(&session.user_host)
        .arg(param)
        .output()
        .await;

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let code = output.status.code().unwrap_or(-1);

            let mut combined = stdout.to_string();

            if !stderr.trim().is_empty() {
                combined.push_str(&format!("\n[stderr]:\n{}", stderr.trim()));
            }

            if code != 0 {
                combined.push_str(&format!("\n[exit code: {}]", code));
            }

            format!(
                "[EXPERIMENTAL] SSH session exec on {}\n\
                 Command: {}\n\n\
                 --- output ---\n{}",
                session.user_host, param, combined.trim()
            )
        }
        Err(e) => format!(
            "[EXPERIMENTAL] SSH session exec on {}\n\
             Command: {}\n\
             Error: {}",
            session.user_host, param, e
        ),
    }
}

/// Close the open SSH session (EXPERIMENTAL).
/// Tears down the ControlMaster connection and cleans up the socket file.
pub async fn ssh_session_end() -> String {
    let mut lock = ssh_session_lock().lock().await;
    match lock.take() {
        Some(session) => {
            let user_host = session.user_host.clone();
            // In a task of its own: the session is on no record any more, and
            // the operator's stop, which drops this call, would leave it open.
            let ended = tokio::spawn(async move { end_master(&session).await }).await.unwrap_or(false);
            let how = if ended { "" } else { " (forced cleanup)" };
            format!("[EXPERIMENTAL] SSH session to {user_host} closed{how}.")
        }
        None => "No SSH session is open.".into(),
    }
}

#[cfg(test)]
mod parse_port_spec_tests {
    use super::parse_port_spec;

    #[test]
    fn empty_returns_common_ports() {
        let out = parse_port_spec("").ports;
        assert_eq!(out.len(), 17); // matches COMMON_PORTS
        assert!(out.iter().any(|(p, _)| *p == 22));
    }

    /// The web console's two ports are bound on `::`, and the kernel lists
    /// such a socket in its second table alone: the overview read the first,
    /// and left out the ports that are open to the network.
    #[test]
    fn a_listener_on_both_families_is_listed_from_the_second_table() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:C352 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1234 1 0000000000000000 100 0 0 10 0\n\
   1: 0100007F:C352 0100007F:9C40 01 00000000:00000000 00:00000000 00000000     0        0 1235 1 0000000000000000 20 4 30 10 -1\n"
            .to_string();
        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 00000000000000000000000000000000:0D12 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 5678 1 0000000000000000 100 0 0 10 0\n\
   1: 00000000000000000000000000000000:0D11 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 5679 1 0000000000000000 100 0 0 10 0\n\
   2: 00000000000000000000000001000000:C352 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 5680 1 0000000000000000 100 0 0 10 0\n"
            .to_string();
        assert_eq!(super::listening_tcp_ports(std::slice::from_ref(&tcp)), [50002], "the first table has neither door");
        assert_eq!(super::listening_tcp_ports(&[tcp, tcp6]), [3345, 3346, 50002], "each port once, in order");
        assert!(super::listening_tcp_ports(&[]).is_empty());
    }

    #[test]
    fn preset_low_is_1024_ports() {
        assert_eq!(parse_port_spec("low").ports.len(), 1024);
    }

    #[test]
    fn preset_all_is_65535_ports() {
        assert_eq!(parse_port_spec("all").ports.len(), 65535);
    }

    #[test]
    fn range_plus_commas_with_dedup() {
        let out = parse_port_spec("80,443,8000-8002,443").ports;
        let nums: Vec<u16> = out.iter().map(|(p, _)| *p).collect();
        assert_eq!(nums, vec![80, 443, 8000, 8001, 8002]);
    }

    #[test]
    fn cap_applies_only_to_user_ranges() {
        // 3000-port request clamps to MAX_USER_PORTS (2048)
        assert_eq!(parse_port_spec("1-3000").ports.len(), 2048);
    }

    /// What a scan leaves out is in its answer: "no open ports" was said of
    /// ports that no connection had gone to.
    #[test]
    fn the_ports_a_scan_leaves_out_are_named() {
        let cut = parse_port_spec("1-3000,2990-3010");
        assert_eq!((cut.ports.len(), cut.left_out), (2048, 962), "each port once");
        assert_eq!(cut.not_scanned(), "Not scanned: 962 more ports of the list. A scan takes 2048 ports of a list; the preset all takes every port.\n");
        let odd = parse_port_spec("80, http ,90-80,70000,443");
        assert_eq!(odd.ports.iter().map(|(port, _)| *port).collect::<Vec<_>>(), [80, 443]);
        assert_eq!(odd.not_scanned(), "Not read in the port list, and not scanned: http, 90-80, 70000\n");
        for whole in ["", "web", "all", "80,443"] {
            assert_eq!(parse_port_spec(whole).not_scanned(), "", "{whole}");
        }
    }

    /// A session whose opening did not come to its end is closed again: it
    /// stood on no record, and nothing could end it.
    #[tokio::test]
    async fn an_opening_that_is_dropped_leaves_no_session_behind() {
        let socket = |name: &str| std::env::temp_dir().join(format!("embra-opening-{name}-{}", std::process::id()));
        let opened = |socket: &std::path::Path| {
            std::fs::write(socket, "").unwrap();
            super::Opening(Some(super::SshSession { user_host: "root@127.0.0.1".to_string(), control_path: socket.display().to_string() }))
        };
        let (dropped, kept) = (socket("dropped"), socket("kept"));
        drop(opened(&dropped));
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while dropped.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("it is ended");
        assert!(opened(&kept).on_record().is_some_and(|session| session.control_path == kept.display().to_string()));
        assert!(kept.exists(), "one that is on record stays");

        // Nor is one left whose end the operator stopped: a session on record, ended by a call that is dropped at its first wait.
        *super::ssh_session_lock().lock().await = opened(&kept).on_record();
        {
            let ends = super::ssh_session_end();
            tokio::pin!(ends);
            assert!(futures::poll!(&mut ends).is_pending());
        }
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while kept.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("it is ended");
        assert!(super::ssh_session_lock().lock().await.is_none());
    }

    #[test]
    fn mixed_range_comma_reproducer_finding8() {
        // Finding 8 repro: "50000-50002,8090" used to scan only 8090.
        let nums: Vec<u16> = parse_port_spec("50000-50002,8090")
            .ports
            .iter()
            .map(|(p, _)| *p)
            .collect();
        assert_eq!(nums, vec![50000, 50001, 50002, 8090]);
    }

    #[test]
    fn web_and_db_presets() {
        assert_eq!(parse_port_spec("web").ports.len(), 4);
        assert_eq!(parse_port_spec("db").ports.len(), 5);
    }
}

// ── Native tool-use registrations (NATIVE-TOOLS-01) ──

use embra_tool_macro::embra_tool;
use embra_tools_core::DispatchError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::registry::DispatchContext;

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "security_check",
    description = "System security overview: the number of processes, the load, the TCP ports something listens on, the soul's seal, the console login, the storage mounts with their flags, and whether STATE and DATA are encrypted."
)]
pub struct SecurityCheckArgs {}

impl SecurityCheckArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(security_check(ctx.db).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "port_scan",
    description = "TCP scan with banner grabbing. Restricted to RFC 1918 private ranges and loopback. Default (no ports) scans 17 common ports. Accepts port specs: \"80,443,8080\" (list), \"8000-8100\" (range), mixed, or presets \"web\" (80,443,8080,8443), \"db\" (3306,5432,6379,27017,5984), \"low\" (1-1024), \"all\" (1-65535)."
)]
pub struct PortScanArgs {
    /// Host/IP (private/loopback only).
    pub host: String,
    /// Port spec. Empty = 17 common ports.
    #[serde(default)]
    pub ports: String,
}

impl PortScanArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(port_scan(&self.host, &self.ports).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "ssh_remote_admin",
    is_side_effectful = true,
    description = "Execute a single command on a remote host via SSH (EXPERIMENTAL). Restricted to RFC 1918 private ranges and loopback. target format: host OR user@host OR user@host:port."
)]
pub struct SshRemoteAdminArgs {
    /// SSH target: host OR user@host OR user@host:port.
    pub target: String,
    /// Command to execute on the remote host.
    pub command: String,
}

impl SshRemoteAdminArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(ssh_remote_admin(&self.target, &self.command).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "ssh_session_start",
    is_side_effectful = true,
    description = "Open a persistent SSH session (EXPERIMENTAL; private/loopback only). target format: user@host or user@host:port or host. At most one session open at a time."
)]
pub struct SshSessionStartArgs {
    /// SSH target. Required.
    pub target: String,
}

impl SshSessionStartArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(ssh_session_start(&self.target).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "ssh_session_exec",
    is_side_effectful = true,
    description = "Run a command in the open SSH session. Each command runs in a fresh process; state between commands is not preserved by the shell."
)]
pub struct SshSessionExecArgs {
    /// Command to run on the remote host.
    pub command: String,
}

impl SshSessionExecArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(ssh_session_exec(&self.command).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "ssh_session_end",
    description = "Close the currently open SSH session and tear down the ControlMaster connection."
)]
pub struct SshSessionEndArgs {}

impl SshSessionEndArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(ssh_session_end().await)
    }
}

#[cfg(test)]
mod native_args_tests {
    use super::*;

    /// Every ssh the tools run ignores the client configuration files; the
    /// callers' options follow.
    #[test]
    fn every_ssh_the_tools_run_reads_no_client_configuration() {
        let cmd = ssh_command();
        assert_eq!(cmd.as_std().get_program(), std::ffi::OsStr::new("ssh"));
        let args: Vec<_> = cmd.as_std().get_args().collect();
        assert_eq!(args, [std::ffi::OsStr::new("-F"), std::ffi::OsStr::new("/dev/null")]);
    }

    #[test]
    fn port_scan_host_required_ports_optional() {
        let a: PortScanArgs =
            serde_json::from_value(serde_json::json!({"host": "127.0.0.1"})).unwrap();
        assert_eq!(a.host, "127.0.0.1");
        assert_eq!(a.ports, "");

        let b: PortScanArgs =
            serde_json::from_value(serde_json::json!({"host": "127.0.0.1", "ports": "web"}))
                .unwrap();
        assert_eq!(b.ports, "web");

        let err =
            serde_json::from_value::<PortScanArgs>(serde_json::json!({"ports": "web"})).unwrap_err();
        assert!(err.to_string().contains("host"));
    }

    /// Embra #25 (2026-10-31): the two fields used to be joined with a
    /// space and split again on the first one, so a space inside `target`
    /// moved the rest of it into the remote command and `parse_ssh_target`
    /// never saw it. The typed fields reach the parser unjoined: a spaced
    /// target is refused before ssh runs, the ends are trimmed like
    /// `ssh_session_start`'s, and a remote command with spaces stays one
    /// positional after `--`.
    #[tokio::test]
    async fn a_spaced_target_on_the_one_shot_path_is_refused_before_ssh_runs() {
        let db = crate::db::WardsonDbClient::from_url("http://127.0.0.1:1");
        let cfg = crate::config::tests_support::minimal_cfg();
        let trace = embra_tools_core::new_turn_trace_handle();
        let ctx = || DispatchContext {
            db: &db,
            config: &cfg,
            session_name: "main",
            config_tz: "UTC",
            trace: &trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: None,
        };
        let out = SshRemoteAdminArgs {
            target: "root@192.168.1.10 -oProxyCommand=id".into(),
            command: "true".into(),
        }
        .run(ctx())
        .await
        .unwrap();
        assert!(out.starts_with("Denied: ssh target contains whitespace"), "{out}");
        let out = SshRemoteAdminArgs { target: " root@8.8.8.8 ".into(), command: "true".into() }
            .run(ctx())
            .await
            .unwrap();
        assert!(out.starts_with("Denied: '8.8.8.8' is not a private address"), "{out}");
        let argv = ssh_remote_admin_argv("root", "192.168.1.10", 22, "uname -a");
        assert_eq!(argv.last().map(String::as_str), Some("uname -a"));
        // `port_scan` had the same join: a space in `host` is a host that is
        // not a private address, never the start of a port spec.
        let out = PortScanArgs { host: "127.0.0.1 1-2".into(), ports: "80".into() }
            .run(ctx())
            .await
            .unwrap();
        assert!(out.starts_with("Denied: '127.0.0.1 1-2' is not a private address"), "{out}");
    }

    /// A name other than `localhost` is refused by every gate, and the denial
    /// says why — a name is not resolved, the address is what passes — where
    /// it read as a verdict on the host.
    #[tokio::test]
    async fn a_name_is_refused_and_the_denial_says_a_name_is_not_resolved() {
        let db = crate::db::WardsonDbClient::from_url("http://127.0.0.1:1");
        let cfg = crate::config::tests_support::minimal_cfg();
        let trace = embra_tools_core::new_turn_trace_handle();
        let ctx = || DispatchContext {
            db: &db,
            config: &cfg,
            session_name: "main",
            config_tz: "UTC",
            trace: &trace,
            turn_index: 0,
            deleting_session: None,
            swarm_turn: None,
            swarm: None,
        };
        let out = SshRemoteAdminArgs { target: "root@gitlab.ops.example".into(), command: "true".into() }
            .run(ctx())
            .await
            .unwrap();
        assert!(
            out.starts_with("Denied: 'gitlab.ops.example' is not a private address. ssh_remote_admin connects to"),
            "{out}"
        );
        assert!(out.contains("a name is not resolved, so give the host's IP address"), "{out}");
        let out = PortScanArgs { host: "gitlab.ops.example".into(), ports: "80".into() }
            .run(ctx())
            .await
            .unwrap();
        assert!(out.contains("port_scan connects to") && out.contains("a name is not resolved"), "{out}");
        for tool in ["ssh_session_start", "An ssh tool"] {
            let text = super::not_private_denial("gitlab.ops.example", tool);
            assert!(text.starts_with("Denied: 'gitlab.ops.example' is not a private address. ") && text.contains(tool), "{text}");
            assert!(text.contains("`localhost` is the one name that passes"), "{text}");
        }
    }

    /// `/ssh-copy-id` shows the line that lets the instance's key in on a
    /// host, and the line does it: in a home without a `.ssh`, and in one
    /// whose `authorized_keys` ends without a line break, where a plain
    /// append would make the new key a part of the last one's comment.
    #[test]
    fn the_line_for_a_host_adds_the_key_on_a_line_of_its_own() {
        use std::os::unix::fs::PermissionsExt as _;
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMadeUpForATest atlas@embraos";
        let line = authorize_line(&format!("{key}\n")).unwrap();
        assert_eq!(line, format!(r"(umask 077; mkdir -p ~/.ssh; printf '\n%s\n' '{key}' >> ~/.ssh/authorized_keys)"));
        let dir = std::env::temp_dir().join(format!("embra-ssh-line-{}", std::process::id()));
        for (home, before) in [("new", None), ("used", Some("ssh-ed25519 AAAAOther other@host"))] {
            let home = dir.join(home);
            std::fs::create_dir_all(&home).unwrap();
            let file = home.join(".ssh/authorized_keys");
            if let Some(before) = before {
                std::fs::create_dir_all(home.join(".ssh")).unwrap();
                std::fs::write(&file, before).unwrap();
            }
            assert!(std::process::Command::new("sh").args(["-c", &line]).env("HOME", &home).status().unwrap().success());
            let held = std::fs::read_to_string(&file).unwrap();
            let lines: Vec<&str> = held.lines().filter(|line| !line.is_empty()).collect();
            assert_eq!(lines, before.into_iter().chain([key]).collect::<Vec<_>>());
            if before.is_none() {
                let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!((mode(&home.join(".ssh")), mode(&file)), (0o700, 0o600));
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
        // A comment of the operator's own making ends no quote.
        assert!(authorize_line("ssh-ed25519 AAAA it's mine").unwrap().contains(r"'ssh-ed25519 AAAA it'\''s mine'"));
        assert_eq!(authorize_line(" \n"), None);
    }

    #[test]
    fn the_line_for_a_host_names_where_it_is_run_and_refuses_a_host_no_tool_reaches() {
        let key = "ssh-ed25519 AAAA atlas@embraos";
        assert!(authorize_words("", key).starts_with("Run this on the host, as the user the ssh tools are to log in as:\n\n(umask 077; "));
        assert!(authorize_words("deploy@localhost", key).starts_with("Run this on localhost, as deploy:\n\n(umask 077; "));
        assert!(authorize_words("127.0.0.5", key).starts_with("Run this on 127.0.0.5, as the user the ssh tools are to log in as:"));
        assert!(authorize_words("deploy@gitlab.ops.example", key).starts_with("Denied: 'gitlab.ops.example' is not a private address. An ssh tool connects to "));
        assert!(authorize_words("deploy@localhost now", key).starts_with("Usage: /ssh-copy-id"));
        assert!(authorize_words("deploy@localhost", "\n").contains("/ssh-keygen rotate"));
    }

    #[test]
    fn ssh_remote_admin_requires_both_fields() {
        let a: SshRemoteAdminArgs = serde_json::from_value(serde_json::json!({
            "target": "user@192.168.1.10", "command": "uname -a"
        }))
        .unwrap();
        assert_eq!(a.target, "user@192.168.1.10");
        assert_eq!(a.command, "uname -a");

        let err = serde_json::from_value::<SshRemoteAdminArgs>(
            serde_json::json!({"target": "192.168.1.10"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("command"));
    }

    #[test]
    fn security_tools_register() {
        let names: Vec<&'static str> = inventory::iter::<crate::tools::registry::ToolDescriptor>()
            .map(|d| d.name)
            .filter(|n| {
                matches!(
                    *n,
                    "security_check"
                        | "port_scan"
                        | "ssh_remote_admin"
                        | "ssh_session_start"
                        | "ssh_session_exec"
                        | "ssh_session_end"
                )
            })
            .collect();
        assert_eq!(names.len(), 6, "all 6 security tools registered: {:?}", names);
    }
}

#[cfg(test)]
mod description_tests {
    /// The model calls a tool for what its description names: every block of
    /// the report is named there, and a new one is added to both.
    #[tokio::test]
    async fn the_description_of_security_check_names_every_block_of_its_report() {
        let report = super::security_check(&crate::db::WardsonDbClient::from_url("http://127.0.0.1:1")).await;
        let heads: Vec<&str> = report.lines().filter(|line| !line.starts_with([' ', '='])).filter_map(|line| Some(line.split_once(':')?.0)).collect();
        let named = [
            ("Processes", "the number of processes"),
            ("Load average", "the load"),
            ("Listening ports", "the TCP ports something listens on"),
            ("Soul", "the soul's seal"),
            ("Console login", "the console login"),
            ("Storage", "the storage mounts with their flags"),
            ("Encryption", "whether STATE and DATA are encrypted"),
        ];
        assert_eq!(heads, named.map(|(head, _)| head), "{report}");
        let description = crate::tools::registry::REGISTRY.get("security_check").expect("the tool").description;
        for (head, words) in named {
            assert!(description.contains(words), "{head}: {description}");
        }
    }
}

#[cfg(test)]
mod scan_budget_tests {
    use super::{cut_note, port_scan, scan_ports, PORT_SCAN_IN_FLIGHT, PORT_SCAN_MAX};

    /// The budget path itself, without a network that drops packets: a
    /// deadline already reached cuts the scan on its first poll, and the
    /// report counts what was checked; a deadline far away lets the same
    /// loopback ports finish.
    #[tokio::test]
    async fn a_scan_past_its_deadline_is_cut_with_the_count_checked() {
        let ports = |n: u16| (1..=n).map(|p| (p, format!("port-{p}"))).collect::<Vec<_>>();
        let cut = scan_ports("127.0.0.1", ports(300), tokio::time::Instant::now()).await;
        assert!(cut.cut, "a deadline already reached cuts the scan");
        assert!(cut.checked < 300, "ports were left unchecked: {}", cut.checked);
        let done = scan_ports(
            "127.0.0.1",
            ports(3),
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await;
        assert!(!done.cut);
        assert_eq!(done.checked, 3);
    }

    #[test]
    fn the_cut_note_names_the_budget_and_the_count() {
        assert_eq!(PORT_SCAN_MAX.as_secs(), 120);
        assert_eq!(PORT_SCAN_IN_FLIGHT, 50);
        let note = cut_note(3, 65535);
        assert!(note.starts_with("Scan cut at 120 s: 3 of 65535 ports checked."), "{note}");
    }

    /// The stream path end to end on a port that answers at once: the
    /// scan completes, counts its one port and is not cut.
    #[tokio::test]
    async fn a_scan_of_one_loopback_port_completes_within_its_budget() {
        let out = port_scan("127.0.0.1", "1").await;
        assert!(out.starts_with("=== Port Scan: 127.0.0.1 (1 ports) ==="), "{out}");
        assert!(out.contains("No open ports found.") || out.contains("open port(s) found"), "{out}");
        assert!(!out.contains("Scan cut"), "{out}");
    }

}
