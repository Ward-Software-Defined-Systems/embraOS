//! Tools that ship with embraOS, defined at boot by the brain.
//!
//! A shipped tool is project-reviewed: its module passes the validator
//! like any paste and is installed without the replicant check (at boot
//! there is no config and no provider to judge with). The brain installs
//! one that is absent, updates one it installed and the operator never
//! edited when the shipped source moves, adopts an operator's copy of a
//! version that was shipped, and leaves an edited or unrelated tool of the
//! same name alone; `/guardian delete` of a shipped name records a
//! decline (`embra-brain/src/guardian/mod.rs::ensure_shipped_tools`).
//! Each source is its doc example, byte for byte: the tests here pin it.

/// A tool the image carries, by name and module source.
pub struct ShippedTool {
    pub name: &'static str,
    pub source: &'static str,
}

impl ShippedTool {
    /// The hash a stored document carries for this source: the module as
    /// an operator paste is stored, trimmed (`store::sha256_hex`).
    pub fn source_sha256(&self) -> String {
        crate::store::sha256_hex(self.source.trim())
    }

    /// The source as the brain stores it.
    pub fn stored_source(&self) -> &'static str {
        self.source.trim()
    }
}

/// The flagship: prompt-injection-hardened web search over the Brave guard
/// (`docs/GUARDIAN/GUARDIAN-ADVANCED-EXAMPLE.md`). Inert until the operator sets a
/// key with `/guardian key brave`.
pub const WEB_SEARCH: ShippedTool = ShippedTool {
    name: "web_search",
    source: include_str!("shipped/web_search.rs"),
};

/// A guarded curl: one HTTP request with headers, query pairs and a body,
/// for pages, resources and API work (`docs/GUARDIAN/GUARDIAN-HTTP-REQUEST-EXAMPLE.md`).
/// Needs no key: credentials come from `/guardian secret`, private hosts
/// from `/guardian egress allow`.
pub const HTTP_REQUEST: ShippedTool = ShippedTool {
    name: "http_request",
    source: include_str!("shipped/http_request.rs"),
};

/// A WebSocket client whose connections the host keeps open between calls,
/// for a service that speaks over a socket, a browser's CDP endpoint among
/// them (`docs/GUARDIAN/GUARDIAN-WEBSOCKET-EXAMPLE.md`). Needs no key:
/// credentials come from `/guardian secret`, private hosts from `/guardian
/// egress allow`.
pub const WEBSOCKET: ShippedTool = ShippedTool {
    name: "websocket",
    source: include_str!("shipped/websocket.rs"),
};

/// Every shipped tool, in install order.
pub const SHIPPED: &[ShippedTool] = &[WEB_SEARCH, HTTP_REQUEST, WEBSOCKET];

/// Every version of the `web_search` module the project has shipped as
/// the doc example, oldest first; the last is the current source. A stored
/// tool whose source hash is one of these is a copy of a shipped version:
/// the brain adopts it and brings it to the current source.
pub const KNOWN_WEB_SEARCH_SHA256: &[&str] = &[
    // 6e25103 (2026-05-17), the first example
    "d05121c55b8a977e9dd4d274a8b5626e50c4a14990988506b219b484d987e787",
    // 3da1387 (2026-05-17), the real Brave-backed capability
    "1c201d4d802bed7a19971ff331034babe6e1883d383be75b5b83757cea952fab",
    // 50bd020 (2026-05-17) through 2026-10-09: JSON request, age, html_text, fetch_top
    "8736930de5de53de04f64bcbd9315a6a65b200a86a9e6072aca253cd2df44b72",
    // 2026-10-09 (Embra#17): the widened redactor, flag-only "system prompt", min_score
    "e5ea961920f40dbeef580df521a8903f91cea1b64de2299db7962faa3f1a5958",
    // 2026-10-09 (Embra#17, the rerun): weak objects need a qualifier; fetch_status, fetch_error
    "dca702dfcdd5a789e960b1068bd583c22eac75670eb6ee650833202ce4f3bf8f",
    // 2026-10-09 (Embra#17, the second rerun): score before redaction, the snippets marker, fetch_url and fetch_redirect
    "37b205bde4f9f1f1c3754ce7fcf347cab4a799393a061dfd32fdaa4ae35a0131",
    // 2026-10-09 (Embra#17, the third rerun): a possessive rides the directive; query words trimmed of punctuation
    "7d9bec236041453bff992ef00e7bf57190a7bb78a61bb79053bd70d8aa74fedc",
    // 2026-10-09: the scrubber moved to the vendored `inject` helper, shared with http_request
    "efa59644ff899c5d5e6f3c702e3e31b946a0e5f56c8ca17d617254799cc63299",
    // 2026-10-11: injection_signals name what the scan found; the flag is false unless it matched
    "e1a54d65d20ca9954987f2d00fbc0b55ff6d4cccbbf8e2350a2630bc26e91ad0",
    // 2026-10-31 (Embra #24): the inject helper's ingestion class; the source names the build
    "9bb9214731e28f71f65f017874f38257585e5cd468ba0be7823ea61425a01305",
    // 2026-12-31: a result's address is scrubbed and capped like every other field
    "1f41dd967c12608270ff15d9eb5a55ef4926c2dae2f26a86569cf0dd2f9da413",
];

/// The hashes of every version ever shipped under `name`, oldest first.
pub fn known_sha256s(name: &str) -> &'static [&'static str] {
    match name {
        "web_search" => KNOWN_WEB_SEARCH_SHA256,
        "http_request" => KNOWN_HTTP_REQUEST_SHA256,
        "websocket" => KNOWN_WEBSOCKET_SHA256,
        _ => &[],
    }
}

/// Every version of the `http_request` module the project has shipped,
/// oldest first; the last is the current source.
pub const KNOWN_HTTP_REQUEST_SHA256: &[&str] = &[
    // 2026-10-09: the first version
    "178c62efb322d2a85cccd82a0c5d9b2689748e5dcfe85ec2f56d1983a00d5568",
    // 2026-10-11: injection_signals name what the scan found; the flag is false unless it matched
    "dc9a2f43013f7f5612f5d1bb0738949c54a4174f6b4c34b548363163d63c6c47",
    // 2026-10-11: a JSON body is read as JSON (scan_json), any other body as text
    "82d0bdbfa997356cf598cd3ed8b3d91c99d688ba4f82e5a93ae79ae13f184b67",
    // 2026-10-17: save_to — the body saved to the workspace by the host, any type, whole or nothing
    "68df41916507b6b8e82837ac4ca3350ab7884edd28f710d63da30b469f9b96f2",
    // 2026-10-31 (Embra #24): the inject helper's ingestion class; the source names the build
    "3d4814a3b865fae984f0d6f32fdcc806f0e2218c7011f6072682be1cbc674de0",
    // 2026-12-01: save_to's file named for document_read beside image_view and file_offer
    "d69322f64bf5115b0f6aa464ba54948496c433f9acf9b500b3cc4cda2964e250",
];

/// Every version of the `websocket` module the project has shipped,
/// oldest first; the last is the current source.
pub const KNOWN_WEBSOCKET_SHA256: &[&str] = &[
    // 2026-11-14: the first version
    "c2237ff71ac826248a72ab4532c3a655984b5fa28553534d7be40d13c4b642af",
];

/// The doc page a shipped tool's module is mirrored on, byte for byte.
#[cfg(test)]
fn doc_of(name: &str) -> &'static str {
    match name {
        "web_search" => include_str!("../../../docs/GUARDIAN/GUARDIAN-ADVANCED-EXAMPLE.md"),
        "http_request" => include_str!("../../../docs/GUARDIAN/GUARDIAN-HTTP-REQUEST-EXAMPLE.md"),
        "websocket" => include_str!("../../../docs/GUARDIAN/GUARDIAN-WEBSOCKET-EXAMPLE.md"),
        other => panic!("no doc for the shipped tool {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The doc's module block, extracted the way `tests/doc_examples_validate.rs` does.
    fn doc_module(doc: &str, name: &str) -> String {
        let marker = format!("// guardian-tool: {name}");
        let mut in_rust = false;
        let mut buf = String::new();
        for line in doc.lines() {
            let trimmed = line.trim();
            if !in_rust {
                if trimmed == "```rust" {
                    in_rust = true;
                    buf.clear();
                }
                continue;
            }
            if trimmed == "```" {
                in_rust = false;
                if buf.contains(&marker) {
                    return buf.trim().to_string();
                }
                buf.clear();
            } else {
                buf.push_str(line);
                buf.push('\n');
            }
        }
        panic!("no `{marker}` block in the doc");
    }

    #[test]
    fn every_shipped_source_is_its_doc_example() {
        for t in SHIPPED {
            assert_eq!(doc_module(doc_of(t.name), t.name), t.stored_source(), "{}", t.name);
        }
    }

    #[test]
    fn every_shipped_source_passes_the_validator() {
        for t in SHIPPED {
            let m = crate::validate(t.source, &[]).unwrap_or_else(|e| panic!("{}: {e}", t.name));
            assert_eq!(m.name, t.name);
        }
        let m = crate::validate(WEB_SEARCH.source, &[]).unwrap();
        assert_eq!(m.caps, vec!["http_get".to_string(), "web_search".to_string()]);
        assert!(m.description.contains("/guardian key brave"), "the description names the key");
        let m = crate::validate(HTTP_REQUEST.source, &[]).unwrap();
        assert_eq!(m.caps, vec!["http_request".to_string()]);
        assert!(
            m.description.contains("/guardian secret") && m.description.contains("/guardian egress allow"),
            "the description names the two commands"
        );
        assert!(m.input_schema["properties"]["json"].is_object(), "{}", m.input_schema);
        assert!(m.input_schema["properties"]["save_to"].is_object(), "{}", m.input_schema);
        assert!(m.description.contains("save_to"), "the description names the save");
        let m = crate::validate(WEBSOCKET.source, &[]).unwrap();
        assert_eq!(m.caps, vec!["websocket".to_string()]);
        assert!(
            m.description.contains("/guardian secret") && m.description.contains("/guardian egress allow"),
            "the description names the two commands"
        );
        assert!(m.description.len() <= 600, "{} bytes", m.description.len());
        assert_eq!(
            m.input_schema["properties"]["op"]["enum"],
            serde_json::json!(["open", "send", "receive", "close", "list"])
        );
        for field in ["reply_id", "until", "wait_ms", "json", "binary"] {
            assert!(m.input_schema["properties"][field].is_object(), "{field}: {}", m.input_schema);
        }
    }

    #[test]
    fn every_known_hash_list_ends_with_its_current_source() {
        for t in SHIPPED {
            let known = known_sha256s(t.name);
            assert_eq!(known.last().copied(), Some(t.source_sha256().as_str()), "{}", t.name);
            assert!(known.iter().all(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())));
            let mut uniq = known.to_vec();
            uniq.sort_unstable();
            uniq.dedup();
            assert_eq!(uniq.len(), known.len(), "a hash repeats for {}", t.name);
        }
        assert!(known_sha256s("other").is_empty());
        let names: Vec<&str> = SHIPPED.iter().map(|t| t.name).collect();
        assert_eq!(names, ["web_search", "http_request", "websocket"]);
    }
}
