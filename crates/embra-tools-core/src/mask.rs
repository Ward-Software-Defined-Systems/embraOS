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
/// [`MASKED_VALUE`], and that of any other name that ends as one of them does
/// ([`is_a_credentials`]). A `headers` of another shape (JSON text, header
/// lines, a list, a name beside a value) is masked whole where it names one.
/// An `input` that came as JSON text is masked inside the text
/// ([`masked_text_input`]). Returns whether anything moved.
pub fn mask_credential_headers(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            let mut moved = false;
            for (key, child) in map.iter_mut() {
                if key.eq_ignore_ascii_case("headers") {
                    moved |= mask_headers(child);
                } else if key == "input"
                    && let serde_json::Value::String(text) = child
                {
                    if let Some(masked) = masked_text_input(text, INPUT_TEXT_LAYERS) {
                        *text = masked;
                        moved = true;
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

/// The value of a `headers` key.
fn mask_headers(headers: &mut serde_json::Value) -> bool {
    use serde_json::Value;
    let masked = || Value::String(MASKED_VALUE.to_string());
    let whole = match &*headers {
        Value::Object(map) => is_a_credentials_pair(headers) || map.values().any(|v| v.as_str().is_some_and(reads_as_a_credentials)),
        Value::Array(items) => is_a_credentials_pair(headers) || items.iter().any(is_a_credentials_pair) || names_a_credential(&headers.to_string()),
        other => names_a_credential(&other.to_string()),
    };
    if whole {
        *headers = masked();
        return true;
    }
    let mut moved = false;
    if let Value::Object(headers) = headers {
        for (name, v) in headers.iter_mut() {
            if is_a_credentials(name) && !v.is_null() {
                *v = masked();
                moved = true;
            }
        }
    }
    moved
}

/// Whether a header is written as a pair whose name is such a one:
/// `{"name": …, "value": …}`, or `[name, value]`. The name stands in a name's
/// place, so it is held to the names and not to the words of a text.
fn is_a_credentials_pair(header: &serde_json::Value) -> bool {
    let name = match header {
        serde_json::Value::Object(pair) => ["name", "key", "header"].iter().find_map(|field| pair.get(*field)),
        serde_json::Value::Array(pair) if pair.len() == 2 => pair.first(),
        _ => None,
    };
    name.and_then(|name| name.as_str()).is_some_and(|name| is_a_credentials(name.trim()))
}

/// Whether a header's name is one of [`MASKED_HEADERS`], or of a kind with
/// them: `x-goog-api-key`, `x-gitlab-token`, `X-Auth-Key`, `x-client-secret`.
fn is_a_credentials(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    MASKED_HEADERS.contains(&name.as_str())
        || ["apikey", "-key", "-token", "-authorization", "-secret"].iter().any(|end| name.ends_with(end)) && !KEYS_THAT_OPEN_NOTHING.iter().any(|end| name.ends_with(end))
}

/// The headers whose name ends in `-key` and whose value is no credential:
/// what a request is told apart by, or a cache or a socket goes by.
const KEYS_THAT_OPEN_NOTHING: [&str; 4] = ["idempotency-key", "cache-key", "surrogate-key", "websocket-key"];

/// Whether a word that stands in a text, or in a value, is such a name. Of
/// the words that only end as one does (`primary-key`), those alone that
/// begin as a header of somebody's own: a text that holds one is masked
/// whole.
fn reads_as_a_credentials(word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    let sure = MASKED_HEADERS.contains(&word.as_str()) || ["apikey", "-api-key", "-token", "-authorization"].iter().any(|end| word.ends_with(end));
    sure || word.starts_with("x-") && is_a_credentials(&word)
}

/// Whether one of a text's words is such a name.
fn names_a_credential(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').any(reads_as_a_credentials)
}

/// How many layers of JSON text a call's `input` may carry: an object sent
/// as a string, or as a string of that string (a model that quoted its JSON
/// inside an XML tool-call tag).
pub const INPUT_TEXT_LAYERS: usize = 2;

/// An `input` that a model server kept as text, with its credential headers
/// masked; `None` where there is none. The tool decodes it later, so a record
/// made of the call as it came would hold the value. A text that is cut or
/// broken JSON is no input a tool takes: one that names such a header is
/// masked whole.
fn masked_text_input(text: &str, layers: usize) -> Option<String> {
    let text = text.trim();
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::String(inner)) if layers > 1 => {
            masked_text_input(&inner, layers - 1).map(|masked| serde_json::Value::String(masked).to_string())
        }
        Ok(mut inner) => mask_credential_headers(&mut inner).then(|| inner.to_string()),
        Err(_) => (text.starts_with(['{', '"']) && names_a_credential(text)).then(|| MASKED_VALUE.to_string()),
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
        // A `headers` of another shape is masked whole where it names one.
        for headers in [
            serde_json::json!(r#"{"Authorization": "Bearer made-up-key", "Accept": "text/plain"}"#),
            serde_json::json!("Authorization: Bearer made-up-key"),
            serde_json::json!([{"name": "x-api-key", "value": "made-up-key"}]),
            serde_json::json!({"name": "Authorization", "value": "Bearer made-up-key"}),
            serde_json::json!("X-Auth-Key: made-up-value"),
            serde_json::json!({"name": "apikey", "value": "made-up-value"}),
            // A name that only ends as such a one does is no word of a text, and is one in a name's place.
            serde_json::json!({"name": "Ocp-Apim-Subscription-Key", "value": "made-up-value"}),
            serde_json::json!([{"name": "Accept", "value": "text/plain"}, {"key": "Client-Secret", "value": "made-up-value"}]),
            serde_json::json!([["Accept", "text/plain"], ["Ocp-Apim-Subscription-Key", "made-up-value"]]),
            serde_json::json!(["Ocp-Apim-Subscription-Key", "made-up-value"]),
        ] {
            let mut call = serde_json::json!({"input": {"headers": headers}});
            assert!(mask_credential_headers(&mut call));
            assert_eq!(call["input"]["headers"], MASKED_VALUE);
        }
        // A name that ends as one of them does.
        let mut call = serde_json::json!({"headers": {"x-goog-api-key": "made-up-key", "X-Gitlab-Token": "made-up-key", "X-Token-Kind": "bearer"}});
        assert!(mask_credential_headers(&mut call));
        assert_eq!(call["headers"], serde_json::json!({"x-goog-api-key": MASKED_VALUE, "X-Gitlab-Token": MASKED_VALUE, "X-Token-Kind": "bearer"}));
        // A key by another name, and the keys that open nothing.
        let mut call = serde_json::json!({"headers": {"apikey": "made-up-key", "X-Auth-Key": "made-up-key", "Ocp-Apim-Subscription-Key": "made-up-key", "X-Client-Secret": "made-up-key", "Idempotency-Key": "order-7", "Surrogate-Key": "page", "Keep-Alive": "5"}});
        assert!(mask_credential_headers(&mut call));
        assert_eq!(
            call["headers"],
            serde_json::json!({"apikey": MASKED_VALUE, "X-Auth-Key": MASKED_VALUE, "Ocp-Apim-Subscription-Key": MASKED_VALUE, "X-Client-Secret": MASKED_VALUE, "Idempotency-Key": "order-7", "Surrogate-Key": "page", "Keep-Alive": "5"})
        );
        // A header value in prose is no header, nor is a `headers` that
        // names none: nothing moves and the text is as it was.
        let pairs = serde_json::json!([["Accept", "text/plain"], ["Idempotency-Key", "order-7"]]);
        for headers in [serde_json::json!("{\"Accept\": \"text/plain\"}"), serde_json::json!(["Recipe", "Cookies", "Tokens"]), serde_json::json!("a table's primary-key"), pairs] {
            let plain = serde_json::json!({"path": "/x", "headers": headers, "content": "cookie: a=b"});
            let mut copy = plain.clone();
            assert!(!mask_credential_headers(&mut copy));
            assert_eq!(copy, plain);
        }
    }

    /// Some of Ollama's parsers send `guardian_call`'s input as JSON text,
    /// one layer or two. The header is masked in there, and the rest of the
    /// text says what it said; one without such a header stays byte for byte.
    #[test]
    fn a_header_is_masked_in_an_input_that_came_as_text() {
        use serde_json::json;
        let object = json!({"url": "https://api.example.com/v1", "headers": {"X-API-Key": "made-up-key", "Accept": "application/json"}});
        let one = object.to_string();
        let two = serde_json::Value::String(one.clone()).to_string();
        for (text, layers) in [(&one, 1), (&two, 2)] {
            let mut call = json!({"action": "invoke", "tool": "http_request", "input": text});
            assert!(mask_credential_headers(&mut call));
            assert!(!call.to_string().contains("made-up-key"), "{call}");
            let mut read = call["input"].clone();
            for _ in 0..layers {
                read = serde_json::from_str(read.as_str().expect("still a text")).expect("still JSON");
            }
            assert_eq!(read["headers"], json!({"X-API-Key": MASKED_VALUE, "Accept": "application/json"}));
            assert_eq!(read["url"], object["url"]);
        }
        // Cut in the middle: no tool takes it, and its value is not kept.
        let mut cut = json!({"input": &one[..one.len() - 9]});
        assert!(mask_credential_headers(&mut cut));
        assert_eq!(cut["input"], MASKED_VALUE);
        for untouched in [r#"{ "url" : "https://api.example.com" }"#, "a note on the Authorization header", "{ cut", ""] {
            let mut call = json!({"input": untouched});
            assert!(!mask_credential_headers(&mut call), "{untouched}");
            assert_eq!(call["input"], untouched);
        }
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
