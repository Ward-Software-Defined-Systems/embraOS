//! The update source: the base URL the updater fetches a release's manifest,
//! its signature and its image from. The default is the GitHub releases of
//! the public mirror; the operator's own (`/update source`) is a file on
//! STATE that the brain writes and the updater reads. Which URL one may be is
//! decided here for both, from its parts as their HTTP client reads them, and
//! so is how one is named to anybody but the operator: it may carry a user
//! and a password in front of its host.

use std::net::Ipv4Addr;

/// The operator's own source, a file in the root of STATE that is root's
/// alone to read.
pub const NAME: &str = "update-source";
pub const PATH: &str = "/embra/state/update-source";

/// Whether a text is written so that its reader sees the URL the HTTP client
/// does: the scheme, `://`, the host or what stands before it, and no blank,
/// no control sign and no backslash. The client takes more (one slash for
/// two, a blank that it encodes, a backslash for a slash), and a user and a
/// password in such a text would not be found in it
/// ([`without_credentials`]).
pub fn written_plainly(text: &str) -> Result<(), String> {
    let behind = ["https://", "http://"].iter().find_map(|scheme| text.get(..scheme.len()).filter(|start| start.eq_ignore_ascii_case(scheme)).map(|_| &text[scheme.len()..]));
    let odd = |c: char| c.is_whitespace() || c.is_control() || c == '\\';
    if behind.is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/') && !rest.contains(odd)) {
        return Ok(());
    }
    Err("a source is written https://<host>/…, or http:// and a private address, without a blank or a backslash (in a user or a password a blank is written %20 and a backslash %5C)".to_string())
}

/// Whether the updater fetches from a URL of `scheme` at `host`, with a user
/// or a password in front of it or none (`credentials`): over `https` from
/// any host; over `http` from a private address or localhost alone (a mirror
/// on the operator's own network), and never with credentials, which would
/// be sent in clear. The three are the HTTP client's reading of the URL and
/// not the text's look: `http://10.0.2.100:x@mirror.example/` is a request to
/// `mirror.example`.
pub fn allowed(scheme: &str, host: &str, credentials: bool) -> Result<(), String> {
    match scheme {
        "https" => Ok(()),
        "http" if credentials => Err("an http:// source takes no user and no password: they would be sent in clear; use https://".to_string()),
        "http" if host == "localhost" || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_private() || ip.is_loopback()) => Ok(()),
        "http" => Err(format!("http:// is for a private address only, not {host}; use https://")),
        other => Err(format!("a source is an https:// URL, or an http:// one at a private address, not {other}://")),
    }
}

/// Why a text is refused in which the HTTP client finds no URL (`why`, the
/// parser's words). It repeats nothing of the text: the sign the parser
/// stops at may stand in the password.
pub fn no_url(why: &str) -> String {
    format!("this is no URL ({why}): a source is an https:// URL, or an http:// one at a private address. In a user or a password a / is written %2F, a ? %3F, a # %23 and an @ %40")
}

/// A text without the user and the password that a URL in it carries in
/// front of its host: what stands before the last at sign of the part that
/// ends at the first `/`, `?`, `#` or blank.
pub fn without_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail.find(|c: char| matches!(c, '/' | '?' | '#' | '\\') || c.is_whitespace()).unwrap_or(tail.len());
        let authority = &tail[..end];
        out.push_str(authority.rfind('@').map_or(authority, |i| &authority[i + 1..]));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_is_https_or_a_private_address_without_credentials() {
        for (scheme, host, credentials) in [("https", "mirror.example", false), ("https", "mirror.example", true), ("http", "10.0.2.100", false), ("http", "10.0.2.101", false), ("http", "127.0.0.1", false), ("http", "localhost", false)] {
            assert_eq!(allowed(scheme, host, credentials), Ok(()), "{scheme} {host} {credentials}");
        }
        for (scheme, host, credentials, why) in [
            ("http", "mirror.example", false, "not mirror.example"),
            ("http", "203.0.113.8", false, "not 203.0.113.8"),
            ("http", "0.0.0.0", false, "not 0.0.0.0"),
            ("http", "10.0.2.100", true, "no user and no password"),
            ("http", "", false, "private address"),
            ("ftp", "10.0.2.100", false, "not ftp://"),
        ] {
            let refused = allowed(scheme, host, credentials).unwrap_err();
            assert!(refused.contains(why), "{scheme} {host} {credentials}: {refused}");
        }
        assert_eq!(PATH, format!("/embra/state/{NAME}"));
    }

    /// A text that the client would read as a URL and [`without_credentials`]
    /// as something else is no source.
    #[test]
    fn a_source_is_written_as_its_client_reads_it() {
        for plain in ["https://mirror.example/embraos", "HTTPS://mirror.example", "http://10.0.2.100:8080/u", "https://deploy:s3cret%20x@mirror.example/u"] {
            assert_eq!(written_plainly(plain), Ok(()), "{plain}");
        }
        for odd in ["https:/deploy:s3cret@mirror.example/u", "https:deploy:s3cret@mirror.example", "https:///deploy:s3cret@mirror.example/u", "https:\\\\deploy:s3cret@mirror.example", "https://deploy:open s3cret@mirror.example/u", "https://deploy:s3cret\\@mirror.example/u", "https://deploy:s3\tcret@mirror.example", "https://", "mirror.example/u", ""] {
            let refused = written_plainly(odd).unwrap_err();
            assert!(refused.starts_with("a source is written https://<host>/") && !refused.contains("s3cret"), "{odd}: {refused}");
        }
    }

    #[test]
    fn a_text_is_shown_without_what_stands_before_a_urls_host() {
        for (text, shown) in [
            ("https://deploy:s3cret@mirror.example:8443/embraos", "https://mirror.example:8443/embraos"),
            ("GET http://token@127.0.0.1:8080/u and (https://u:p@h.example)", "GET http://127.0.0.1:8080/u and (https://h.example)"),
            ("https://u:p)a\"s's@mirror.example?x", "https://mirror.example?x"),
            ("https://u:p@s@mirror.example", "https://mirror.example"),
            // An at sign behind the host is no user's.
            ("https://mirror.example/a@b", "https://mirror.example/a@b"),
            ("https://mirror.example?mail=a@b", "https://mirror.example?mail=a@b"),
            ("https://mirror.example asks a@b", "https://mirror.example asks a@b"),
            ("no route to host", "no route to host"),
            ("a://", "a://"),
            ("", ""),
        ] {
            assert_eq!(without_credentials(text), shown, "{text}");
        }
    }
}
