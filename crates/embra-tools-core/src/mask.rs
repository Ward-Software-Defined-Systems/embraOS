//! Masking of a credential typed on a command line, shared by the console
//! and the mobile chat (#20). Some slash forms carry a secret as their last
//! argument — the rest of the line from where it starts, since a value may
//! hold spaces (`Authorization Bearer <token>`, quoted or not) — and one a
//! URL with a user and a password in it; a client shows the line with that
//! part replaced, so neither its input box nor its echoed row ever carries
//! the value. The brain sees the line as typed.

/// The character a masked secret is drawn with.
pub const MASK_CHAR: char = '•';

/// Request headers that carry a credential. The Guardian broker refuses a
/// request that sets one (`embra-guardian/src/caps.rs`: a credential comes
/// from `/guardian secret`, never from a tool's input), and every record of
/// a tool call masks their values ([`MASKED_HEADERS`]).
pub const CREDENTIAL_HEADERS: &[&str] = &["authorization", "proxy-authorization", "cookie"];

/// Header names whose value never reaches a record of a tool call (the
/// turn trace, the Tools tab, the `ToolExecution` frame): the credential
/// headers the broker refuses, and the API-key shapes it sends. A key the
/// model passes in a request is its own to pass; the record is not the
/// place for the value (Embra #23).
pub const MASKED_HEADERS: &[&str] = &[
    "authorization", "proxy-authorization", "cookie", "x-api-key", "api-key", "x-auth-token",
    "private-token",
];

/// What a masked header value becomes in a record.
pub const MASKED_VALUE: &str = "[masked]";

/// Replaces, in place, the value of every [`MASKED_HEADERS`] name inside any
/// object a `headers` key holds, wherever that key sits in `value`
/// (`guardian_call`'s `input.headers`, or a top-level `headers`), by
/// [`MASKED_VALUE`]; names compare ASCII case-insensitively, and a `headers`
/// that is not an object is left alone. Returns whether anything moved.
pub fn mask_credential_headers(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            let mut moved = false;
            for (key, child) in map.iter_mut() {
                if key.eq_ignore_ascii_case("headers")
                    && let serde_json::Value::Object(headers) = child
                {
                    for (name, v) in headers.iter_mut() {
                        if MASKED_HEADERS.iter().any(|m| m.eq_ignore_ascii_case(name)) && !v.is_null() {
                            *v = serde_json::Value::String(MASKED_VALUE.to_string());
                            moved = true;
                        }
                    }
                } else {
                    moved |= mask_credential_headers(child);
                }
            }
            moved
        }
        serde_json::Value::Array(items) => {
            let mut moved = false;
            for item in items.iter_mut() {
                moved |= mask_credential_headers(item);
            }
            moved
        }
        _ => false,
    }
}

/// A typed slash line as its command and what stands behind it. The command
/// ends at the first white space, a line break like a blank: cut at a blank
/// alone, a command on one line and its token on the next were one command,
/// which a console's log names and the brain says back.
pub fn split_command(line: &str) -> (&str, &str) {
    match line.char_indices().find(|(_, c)| c.is_whitespace()) {
        Some((at, c)) => (&line[..at], &line[at + c.len_utf8()..]),
        None => (line, ""),
    }
}

/// `command` as a log may name it: the word itself when it has the form of a
/// command's name (a slash, then small letters and dashes), nothing
/// otherwise. A client sends what it likes there.
pub fn command_word(command: &str) -> Option<&str> {
    let name = command.strip_prefix('/')?;
    let of_a_name = |c: char| c.is_ascii_lowercase() || c == '-';
    (!name.is_empty() && name.len() <= 24 && name.chars().all(of_a_name)).then_some(command)
}

/// The forms: the leading tokens that identify one, then the index of the
/// token where the secret starts; it runs to the last token of the line.
/// `remove` in that place is a command word, not a value, and is left as it
/// is.
const SECRET_FORMS: &[(&[&str], usize)] = &[
    (&["/github-token"], 1),             // /github-token <token>
    (&["/git-token"], 2),                // /git-token <host> <token>
    (&["/image-provider", "key"], 2),    // /image-provider key <token>
    (&["/guardian", "secret"], 4),       // /guardian secret <host> <header> <value>
    (&["/guardian", "key", "brave"], 3), // /guardian key brave <token>
];

/// The forms whose secret follows a marker word instead of standing at a
/// fixed place: the leading tokens, then the marker. The secret is what
/// follows the first marker after the leading tokens, to the last token of
/// the line. A Wi-Fi network's name may hold spaces, so its passphrase is
/// found by the word before it: `/network wifi join <name> --key <passphrase>`.
const MARKED_SECRET_FORMS: &[(&[&str], &str)] = &[(&["/network", "wifi", "join"], "--key")];

/// The forms whose argument is a URL that may carry a user and a password in
/// front of its host: the leading tokens. The secret is what stands behind
/// the `://`, or behind the leading tokens where there is none, up to the
/// last at sign of the line: a password typed with a slash or a blank in it
/// is refused by the brain, and was typed all the same.
const URL_FORMS: &[&[&str]] = &[&["/update", "source"]];

/// The byte range of the secret on `line`, from its first token to the end
/// of the last one, when the line is one of the forms and carries a value in
/// that place. Trailing whitespace stays outside it.
fn secret_span(line: &str) -> Option<(usize, usize)> {
    let tokens = token_spans(line);
    let word = |i: usize| tokens.get(i).map(|&(s, e)| &line[s..e]);
    for lead in URL_FORMS {
        if !lead.iter().enumerate().all(|(i, w)| word(i) == Some(w)) {
            continue;
        }
        let &(from, _) = tokens.get(lead.len())?;
        let start = line[from..].find("://").map_or(from, |at| from + at + 3);
        let end = line.rfind('@').filter(|at| *at > start)?;
        return Some((start, end));
    }
    for (lead, marker) in MARKED_SECRET_FORMS {
        if !lead.iter().enumerate().all(|(i, w)| word(i) == Some(w)) {
            continue;
        }
        let at = (lead.len()..tokens.len()).find(|&i| word(i) == Some(marker))?;
        let &(start, _) = tokens.get(at + 1)?;
        let &(_, last) = tokens.last()?;
        return Some((start, last));
    }
    for (lead, at) in SECRET_FORMS {
        let leads = lead.iter().enumerate().all(|(i, w)| word(i) == Some(w));
        if !leads {
            continue;
        }
        let &(start, end) = tokens.get(*at)?;
        if &line[start..end] == "remove" {
            return None;
        }
        let &(_, last) = tokens.last()?;
        return Some((start, last));
    }
    None
}

/// Whitespace-separated tokens as byte ranges, in order.
fn token_spans(line: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in line.char_indices() {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(s)) => {
                spans.push((s, i));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        spans.push((s, line.len()));
    }
    spans
}

fn mask_with(line: &str, mask: impl FnOnce(&str) -> String) -> String {
    match secret_span(line) {
        Some((start, end)) => {
            let mut out = String::with_capacity(line.len());
            out.push_str(&line[..start]);
            out.push_str(&mask(&line[start..end]));
            out.push_str(&line[end..]);
            out
        }
        None => line.to_string(),
    }
}

/// Whether `line` is a command that takes a secret, with a value in the
/// secret's place.
pub fn holds_a_secret(line: &str) -> bool {
    secret_span(line).is_some()
}

/// `line` with its secret replaced by four mask characters, spaces of the
/// value included; a line that is none of the forms, or carries no value yet,
/// comes back as it is. For an echoed row, where the value's length is
/// nobody's business.
pub fn mask_secret_argument(line: &str) -> String {
    mask_with(line, |_| MASK_CHAR.to_string().repeat(4))
}

/// `line` with its secret replaced by one mask character per character of
/// the value, its spaces included, so the masked line has the character
/// count of the typed one: an input box keeps its rows and its cursor.
pub fn mask_secret_argument_keeping_length(line: &str) -> String {
    mask_with(line, |v| MASK_CHAR.to_string().repeat(v.chars().count()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_header_values_are_masked_wherever_a_headers_object_sits() {
        let mut v = serde_json::json!({
            "action": "invoke", "tool": "http_request",
            "input": {
                "url": "https://api.example/v1",
                "headers": {"X-API-Key": "k-0123456789", "Accept": "text/plain", "authorization": "Bearer t-0123456789"},
            },
            "headers": {"Cookie": "a=b"},
        });
        assert!(mask_credential_headers(&mut v));
        assert_eq!(v["input"]["headers"]["X-API-Key"], MASKED_VALUE);
        assert_eq!(v["input"]["headers"]["authorization"], MASKED_VALUE);
        assert_eq!(v["input"]["headers"]["Accept"], "text/plain");
        assert_eq!(v["headers"]["Cookie"], MASKED_VALUE);
        // A header value in prose, or a `headers` that is not an object, is
        // not a header: nothing moves and the text is as it was.
        let plain = serde_json::json!({"path": "/x", "headers": "Authorization: Bearer t", "content": "cookie: a=b"});
        let mut copy = plain.clone();
        assert!(!mask_credential_headers(&mut copy));
        assert_eq!(copy, plain);
    }

    /// A command ends at the first white space of any kind; what follows it
    /// is as it was typed. A line without another white space than a blank
    /// is cut as it always was.
    #[test]
    fn a_command_ends_at_the_first_white_space_of_any_kind() {
        assert_eq!(split_command("/github-token\nmade-up-value"), ("/github-token", "made-up-value"));
        assert_eq!(split_command("/git-token\tgit.example.org made-up-value"), ("/git-token", "git.example.org made-up-value"));
        assert_eq!(split_command("/git-token\ngit.example.org made-up-value"), ("/git-token", "git.example.org made-up-value"));
        assert_eq!(split_command("/guardian define\n// a module"), ("/guardian", "define\n// a module"));
        assert_eq!(split_command("/status"), ("/status", ""));
        for line in ["/switch  two blanks", "/new notes", "/guardian define\nfn run()\n", "/x ", "/"] {
            let old = line.split_once(' ').unwrap_or((line, ""));
            assert_eq!(split_command(line), old, "{line:?}");
        }
        // What a log may name.
        for named in ["/status", "/github-token", "/local-ai-gateway"] {
            assert_eq!(command_word(named), Some(named));
        }
        for not in ["/github-token\nmade-up-value", "/made_up_value_1", "/", "", "status", "/a-very-long-word-of-small-letters"] {
            assert_eq!(command_word(not), None, "{not:?}");
        }
        // The masks find the token on the next line as well.
        assert_eq!(mask_secret_argument("/github-token\nmade-up-value"), "/github-token\n••••");
    }

    #[test]
    fn every_credential_header_the_broker_refuses_is_masked() {
        for h in CREDENTIAL_HEADERS {
            assert!(MASKED_HEADERS.contains(h), "{h}");
        }
    }

    #[test]
    fn each_secret_form_is_masked_and_the_rest_of_the_line_kept() {
        for (line, masked) in [
            ("/github-token ghp_abc123", "/github-token ••••"),
            ("/git-token gitlab.example.com glpat-xyz", "/git-token gitlab.example.com ••••"),
            ("/image-provider key AIza-123", "/image-provider key ••••"),
            (
                "/guardian secret api.example.com Authorization Bearer-token-9",
                "/guardian secret api.example.com Authorization ••••",
            ),
            // A value with spaces is one secret to the end of the line, quoted
            // or not (the brain takes the rest of the line as the value).
            (
                "/guardian secret api.example.com Authorization Bearer token-9",
                "/guardian secret api.example.com Authorization ••••",
            ),
            (
                "/guardian secret api.example.com Authorization \"Bearer token-9\"",
                "/guardian secret api.example.com Authorization ••••",
            ),
            ("/github-token ghp_abc 123", "/github-token ••••"),
            ("/guardian key brave BSA-key", "/guardian key brave ••••"),
            // A Wi-Fi passphrase follows `--key`, after a name that may hold
            // spaces, and runs to the end of the line with its own spaces.
            ("/network wifi join Home Net --key correct horse battery", "/network wifi join Home Net --key ••••"),
            ("/network wifi join Home --hidden --key 12345678", "/network wifi join Home --hidden --key ••••"),
            // The first `--key` is the marker: one inside the passphrase is part of it.
            ("/network wifi join Home --key a --key b", "/network wifi join Home --key ••••"),
            // Extra spacing is kept as typed around the masked value.
            ("/github-token   ghp_abc123  ", "/github-token   ••••  "),
            // A mirror's user and password stand inside the URL: the rest of it is shown.
            ("/update source https://deploy:sesame@mirror.example/embraos", "/update source https://••••@mirror.example/embraos"),
            ("/update source https://deploy:se/s @me@mirror.example/embraos", "/update source https://••••@mirror.example/embraos"),
            ("/update source deploy:sesame@mirror.example", "/update source ••••@mirror.example"),
        ] {
            assert_eq!(mask_secret_argument(line), masked, "{line}");
            assert!(holds_a_secret(line), "{line}");
        }
    }

    #[test]
    fn the_remove_forms_a_missing_value_and_any_other_line_are_unchanged() {
        for line in [
            "/git-token gitlab.example.com remove",
            "/guardian secret api.example.com remove",
            "/image-provider key remove",
            "/github-token",
            "/github-token ",
            "/git-token gitlab.example.com",
            "/guardian secret api.example.com Authorization",
            "/guardian key",
            "/guardian secret",
            "/update source",
            "/update source https://mirror.example/embraos",
            "/update source reset",
            "/update apply",
            "/help",
            "hello there, the token is secret",
            "",
        ] {
            assert_eq!(mask_secret_argument(line), line, "{line}");
            assert_eq!(mask_secret_argument_keeping_length(line), line, "{line}");
            assert!(!holds_a_secret(line), "{line}");
        }
    }

    #[test]
    fn a_wifi_line_without_its_marker_or_its_value_is_unchanged() {
        for line in [
            "/network wifi join Home Net",
            "/network wifi join Home Net --open",
            "/network wifi join Home Net --key",
            "/network wifi join Home Net --key ",
            "/network wifi forget --key not-a-secret-here",
            "/network wifi",
            "/network static eth0 --key 10.0.0.9/8",
            "/other wifi join x --key y",
        ] {
            assert_eq!(mask_secret_argument(line), line, "{line}");
            assert_eq!(mask_secret_argument_keeping_length(line), line, "{line}");
        }
        // While it is typed, the mask has the passphrase's own length.
        assert_eq!(mask_secret_argument_keeping_length("/network wifi join Home Net --key pass word"), "/network wifi join Home Net --key •••••••••");
    }

    #[test]
    fn the_length_keeping_mask_has_the_typed_lines_character_count() {
        let line = "/guardian secret host X-Api-Key sk-live-ünïcode";
        let masked = mask_secret_argument_keeping_length(line);
        assert_eq!(masked.chars().count(), line.chars().count());
        assert_eq!(masked, "/guardian secret host X-Api-Key •••••••••••••••");
        // The spaces of a value are masked with it, and the count still holds.
        let line = "/guardian secret host Authorization Bearer abc-9 ";
        let masked = mask_secret_argument_keeping_length(line);
        assert_eq!(masked.chars().count(), line.chars().count());
        assert_eq!(masked, "/guardian secret host Authorization •••••••••••• ");
        // A value being typed is masked from its first character.
        assert_eq!(mask_secret_argument_keeping_length("/github-token g"), "/github-token •");
    }

    #[test]
    fn a_value_that_is_only_a_prefix_of_remove_is_still_masked() {
        assert_eq!(mask_secret_argument("/git-token host remov"), "/git-token host ••••");
    }
}
