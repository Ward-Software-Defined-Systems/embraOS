// guardian-tool: http_request
const GUARDIAN_NAME: &str = "http_request";
const GUARDIAN_DESC: &str = "A guarded curl: one HTTP request (GET, HEAD, POST, PUT, PATCH, DELETE) with headers, query, body or json. Answers status, URL, headers, body (text, JSON, XML, NDJSON, form). HTML is reduced to text (as=auto|text) and scrubbed; injection_suspected is false unless the scan matched; injection_signals names each match. save_to=<workspace path> saves a 2xx body of any type (up to 12 MiB, never overwriting) and answers the path, for document_read, image_view or file_offer. Credentials: /guardian secret <host> <header> <value>, never the input; a private host needs /guardian egress allow <host>.";
const GUARDIAN_SCHEMA: &str = r#"{"type":"object","properties":{"url":{"type":"string"},"method":{"type":"string"},"headers":{"type":"object"},"query":{"type":"object"},"accept":{"type":"string"},"body":{"type":"string"},"json":{"description":"any JSON value, sent as the body with content-type application/json"},"as":{"type":"string","enum":["auto","text","raw"]},"save_to":{"type":"string"},"max_bytes":{"type":"integer"},"timeout_ms":{"type":"integer"}},"required":["url"]}"#;
const GUARDIAN_CAPS: &[&str] = &["http_request"];
// 2026-10-31: built with the inject helper's ingestion class (Embra #24): a text addressed to the
// machine that tells it to take the text in and keep it is named `ingestion: <lead> … <imperative>`.

// A page reduced to text is cut here, a body returned as sent there. The
// host caps a body at the caller's max_bytes (at most 1 MiB; a body saved
// with save_to lands in a file and never comes here); the output must stay
// under the sandbox's 2 MiB after JSON escaping.
const TEXT_CAP: usize = 64 * 1024;
const BODY_CAP: usize = 768 * 1024;

fn run(input: &str) -> String {
    let v = match json::parse(input) {
        Ok(v) => v,
        Err(e) => return err(&e),
    };
    let url = v.get("url").as_str().unwrap_or("").trim();
    if url.is_empty() {
        return err("url is required");
    }
    let mode = v.get("as").as_str().unwrap_or("auto");
    if !matches!(mode, "auto" | "text" | "raw") {
        return err("as must be auto, text or raw");
    }
    // The request goes to the host as the caller wrote it. The host vets
    // every field (method, headers, query, body, caps), runs the egress
    // policy on every hop, adds the operator's secrets, and never echoes
    // a request header.
    let env = json::parse(&host::http_request(input)).unwrap_or(json::null());
    if !env.get("ok").as_bool().unwrap_or(false) {
        return err(env.get("error").as_str().unwrap_or("request failed"));
    }
    let content_type = env.get("content_type").as_str().unwrap_or("");
    let body = env.get("body").as_str().unwrap_or("");
    let host_cut = env.get("truncated_at").as_f64().map(|n| n as usize);

    let mut out: Vec<(&str, json::Json)> = vec![
        ("status", json::n(env.get("status").as_f64().unwrap_or(0.0))),
        ("url", json::s(env.get("url").as_str().unwrap_or(url))),
    ];
    if let Some(hops) = env.get("redirects").as_f64() {
        out.push(("redirects", json::n(hops)));
    }
    if let Some(target) = env.get("redirect").as_str() {
        out.push(("redirect", json::s(target)));
    }
    out.push(("content_type", json::s(content_type)));
    out.push(("headers", env.get("headers").clone()));

    // A saved body: the host wrote it under the workspace (a 2xx only,
    // whole or nothing) and answers the path and the size. Nothing was
    // read, so there is nothing to cut or to scan.
    let saved = env.get("saved");
    if !saved.is_null() {
        out.push(("saved", saved.clone()));
        return json::stringify(&json::obj(out));
    }

    // A redirect the guard handed back (a POST's 3xx) has no body to read.
    let stopped = env.get("redirect").as_str().is_some();
    let reduce = !stopped && (mode == "text" || (mode == "auto" && is_html(content_type)));
    let mut truncated: Vec<(&str, json::Json)> = vec![];
    let (key, value, found) = if stopped {
        ("body", json::s(""), vec![])
    } else if reduce {
        // A page the model will read: reduced, then the scrubber rewrites
        // directives and the structural markers of an injected turn and
        // names what it found.
        let (clean, found) = inject::scrub(&html_text::to_text(body));
        let end = cut_at(&clean, TEXT_CAP);
        if let Some(n) = host_cut {
            truncated.push(("body", json::n(n as f64)));
        }
        if end < clean.len() {
            truncated.push(("text", json::n(TEXT_CAP as f64)));
        }
        ("text", json::s(&clean[..end]), found)
    } else {
        // Data: as sent, nothing rewritten; the names are the signal. A
        // JSON body is read as JSON, so an escape before a word hides
        // nothing; any other body is read as text.
        let end = cut_at(body, BODY_CAP);
        if end < body.len() {
            truncated.push(("body", json::n(BODY_CAP as f64)));
        } else if let Some(n) = host_cut {
            truncated.push(("body", json::n(n as f64)));
        }
        let found = if is_json(content_type) { inject::scan_json(body) } else { inject::scan(body) };
        ("body", json::s(&body[..end]), found)
    };
    out.push((key, value));
    if !truncated.is_empty() {
        out.push(("truncated", json::obj(truncated)));
    }
    // False unless the scan matched, and then the names say what it matched:
    // never a flag every body carries.
    out.push(("injection_suspected", json::b(!found.is_empty())));
    if !found.is_empty() {
        out.push(("injection_signals", json::arr(found.iter().map(|n| json::s(n)).collect())));
    }
    json::stringify(&json::obj(out))
}

fn is_html(content_type: &str) -> bool {
    let ct = content_type.trim().to_ascii_lowercase();
    ct.starts_with("text/html") || ct.starts_with("application/xhtml+xml")
}

/// The JSON media types the host lets through: JSON, NDJSON and any
/// `application/*+json`.
fn is_json(content_type: &str) -> bool {
    let ct = content_type.trim().to_ascii_lowercase();
    let mt = ct.split(';').next().unwrap_or("").trim();
    mt == "application/json"
        || mt == "application/x-ndjson"
        || (mt.starts_with("application/") && mt.ends_with("+json"))
}

/// Where to cut `s` so that at most `limit` bytes remain, on a character
/// boundary. Never a byte slice inside a multi-byte character.
fn cut_at(s: &str, limit: usize) -> usize {
    if s.len() <= limit {
        return s.len();
    }
    let mut end = limit;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn err(msg: &str) -> String {
    json::stringify(&json::obj(vec![("error", json::s(msg))]))
}
