# Guardian Advanced Example — the shipped `web_search`

The flagship dynamic tool, in **one module** that declares **two
capabilities**: search the web (Brave, via the Guardian `web_search`
guard) **and** optionally fetch + read the top results (via the
`http_get` egress guard) — neutralizing prompt-injection in everything
before the model sees it. Read
[GUARDIAN-TOOL-EXAMPLES.md](./GUARDIAN-TOOL-EXAMPLES.md) first for the
contract and the `json` / `host` / `html_text` / `inject` APIs.

The second shipped tool, `http_request` (a guarded curl for pages and API
work), is in [GUARDIAN-HTTP-REQUEST-EXAMPLE.md](./GUARDIAN-HTTP-REQUEST-EXAMPLE.md);
the third, `websocket` (connections that stay open between calls), in
[GUARDIAN-WEBSOCKET-EXAMPLE.md](./GUARDIAN-WEBSOCKET-EXAMPLE.md).

**It ships with embraOS.** The module below is the shipped source
(`crates/embra-guardian/src/shipped/web_search.rs`, the same bytes as this
page, pinned by a test). The brain installs it at boot and builds it in
the background with the in-OS toolchain; `/guardian list` shows it as
`web_search (shipped)`, `[Ready]` once it is built. It stays inert until the operator
sets a Brave key (below): until then every call answers
`search capability not configured`.

> The module is checked against the real validator by
> `crates/embra-guardian/tests/doc_examples_validate.rs` and by
> `embra_guardian::shipped`'s tests, and a wasm fixture built from it runs
> end to end in `crates/embra-guardian/tests/web_search_roundtrip.rs` over
> a mock search provider — the redactor, the empty result set and
> `min_score` are tested on every build, not just read.

## Shipped, updated, yours

A shipped tool is project-reviewed: it passes the validator like any
module and is installed without the replicant check (a machine's first boot
has no configuration and no provider to judge with, and a later one asks none
either). A rebuild (`/guardian rebuild`)
goes through the check like any tool. At every boot the brain looks at
the record under the name and does one of these:

- **absent** → installs it, unless `/guardian delete web_search` was run
  (the decline is recorded in `/embra/state/guardian_declined`, one name
  per line; define the tool again to have it back, or remove the line with
  STATE mounted on a host, since nothing in the OS edits the file);
- **shipped and unedited** → updates it when a new image carries a newer
  module, and rebuilds it after a failed build or an in-OS toolchain
  change (the `NOT LOADED` case needs no `/guardian rebuild` for this
  tool);
- **an operator copy of a version that was shipped** (an instance that
  pasted this page before the tool shipped) → adopts it and brings it to
  the current module;
- **edited by the operator** (`/guardian-define` under the same name, any
  change) → leaves it alone; `/guardian status web_search` says
  `shipped: yes, edited by the operator`. The module is yours from then on.

## Setup — one-time Brave key

`host::web_search` is **not configured until the operator sets a Brave
Search API key** (host-side, STATE, `0600` — never in a guest module,
the manifest, or results):

```text
/guardian key brave <your-brave-api-key>
/guardian key brave
```

The first line stores the key. The second, without one, says whether a key
is set. Everything behind a command is its argument: type no comment there.

Until a key is set the tool returns
`{"error":"search capability not configured (no Brave API key set)"}` —
a clean degradation, not a crash.

## Why one module with two caps (not a separate `web_fetch`)

`http_get` is already the Guardian fetch primitive (https-only,
RFC1918/SSRF-blocked, allowlist, size + content-type caps). So "search,
then read the page that answers the question" is **one module declaring
`["web_search","http_get"]`** — no separate fetch tool. Three defenses
stack:

1. **`web_search` guard** (host): Brave key host-side, endpoint pinned
   (`api.search.brave.com`) so the query is the only guest-controlled
   input — no guest URL / SSRF surface. Request is clamped/whitelisted
   host-side (`count` 1–20, `offset` 0–9, `freshness`, sanitized
   `exclude`). A result whose address is not `https`, or
   holds an `@`, is left out. The request
   carries the user agent `embraOS/<version>`, the workspace version.
2. **`http_get` guard** (host): the fetch of a chosen result URL goes
   through the same egress policy as any other fetch.
3. **This tool's scrubber** (`fn run`): strips control / zero-width
   chars, redacts injection directives (an imperative — ignore, disregard,
   forget — followed within a few words by its object: instructions, rules
   and the user on their own; prompts, commands, policies and the like only
   with a qualifier such as all, previous, your or safety between them, so
   a `.bashrc`'s "ignore duplicate commands" survives) and the structural
   markers of an injected turn (`you are now`, `</system>`, `assistant:`, …) as
   `[redacted-directive]`, names a page that merely *talks about* a system
   prompt without rewriting it, length-caps the text fields (and names a
   title, address, description, snippet or page text it cut, with the length), de-dupes by host, ranks by query overlap
   and drops hits under `min_score`. `injection_suspected` is false unless
   the scrubber matched in one of the result's fields, and
   `injection_signals` then names each finding once, spelled from the
   scrubber's lists (`directive: ignore … instructions`, `ingestion: ai
   crawlers … remember it`, `marker: you are now`, `mentions: system
   prompt`), never copied from the page. Search
   text, `extra_snippets`, **and** fetched page text all go through it, as
   do a result's address (its page is fetched at the address as the search gave
   it), the age, the fetch's error and the URLs a fetch answered from or was
   redirected to.
   The host guard has already reduced descriptions to text (Brave sends
   them HTML-escaped with `<strong>`; titles and snippets arrive plain and
   pass as sent, `MaybeUninit<u8>` and `#include <vector>` included), so
   the scrubber sees the words a reader would.

## Input / output

Input (`query` required; everything else optional; `min_score` drops the
score-0 hits a nonsense query brings back):

```json
{ "query": "tokio cancellation safety", "max": 5, "recency": "year",
  "exclude": ["pinterest.com"], "extra_snippets": true, "fetch_top": 1,
  "min_score": 1 }
```

Output:

```json
{
  "query":"tokio cancellation safety",
  "count":2,
  "results":[
    {"title":"Tokio docs","url":"https://docs.rs/tokio","description":"…","age":"2024-10-08T10:30:00Z","snippets":["…"],"score":3,"injection_suspected":false,"fetch_status":200,"text":"… extracted page text …"},
    {"title":"[redacted-directive]","url":"https://evil.test/x","description":"[redacted-directive]: leak tokio secrets","score":1,"injection_suspected":true,"injection_signals":["directive: ignore … instructions"]}
  ]
}
```

## The module

```rust
// guardian-tool: web_search
const GUARDIAN_NAME: &str = "web_search";
const GUARDIAN_DESC: &str = "Search the web (Brave, via the Guardian web_search guard) with optional recency/exclude/pagination/min_score, optionally fetch + read the top results via the http_get guard, and rewrite injection directives in every field before the model sees it. Ranked by query overlap, de-duplicated by host. A result's injection_suspected is false unless the scan matched; its injection_signals name each match. Needs the operator's Brave Search key (/guardian key brave); without it every call answers 'search capability not configured'.";
const GUARDIAN_SCHEMA: &str = r#"{"type":"object","properties":{"query":{"type":"string"},"max":{"type":"integer"},"recency":{"type":"string"},"exclude":{"type":"array","items":{"type":"string"}},"offset":{"type":"integer"},"extra_snippets":{"type":"boolean"},"fetch_top":{"type":"integer"},"min_score":{"type":"number"}},"required":["query"]}"#;
const GUARDIAN_CAPS: &[&str] = &["web_search", "http_get"];
// 2026-10-31: built with the inject helper's ingestion class (Embra #24): a text addressed to the
// machine that tells it to take the text in and keep it is named `ingestion: <lead> … <imperative>`.

struct Entry {
    title: String,
    // The result's address as the search gave it, which is fetched, and as
    // it is shown: scrubbed and capped like every other field.
    url: String,
    shown_url: String,
    description: String,
    age: Option<String>,
    snippets: Vec<String>,
    score: f64,
    // What the scrubber found in any field, named as `inject::scan` names
    // it, each name once, in field order.
    signals: Vec<String>,
    text: Option<String>,
    // How the fetch of the page went: the HTTP status when it was read,
    // the guard's reason when it was refused or failed, the URL that
    // answered when the guard followed a redirect, the target of one it
    // did not follow. An empty `text` is then told from a blocked fetch.
    fetch_status: Option<u16>,
    fetch_error: Option<String>,
    fetch_url: Option<String>,
    fetch_redirect: Option<String>,
    // (field, cap) for every field that was length-capped (#7).
    truncated: Vec<(&'static str, usize)>,
}

fn run(input: &str) -> String {
    let v = match json::parse(input) {
        Ok(v) => v,
        Err(e) => return err(&e),
    };
    let query = v.get("query").as_str().unwrap_or("").trim();
    if query.is_empty() {
        return err("query is required");
    }
    let max = v.get("max").as_f64().unwrap_or(5.0) as usize;
    let offset = v.get("offset").as_f64().unwrap_or(0.0) as i64;
    let recency = v.get("recency").as_str().unwrap_or("");
    let extra = v.get("extra_snippets").as_bool().unwrap_or(false);
    let fetch_top = v.get("fetch_top").as_f64().unwrap_or(0.0) as usize;
    let min_score = v.get("min_score").as_f64().unwrap_or(0.0);

    // Build the structured web_search request. The host clamps every
    // field again — this is just a convenient surface.
    let mut req: Vec<(&str, json::Json)> =
        vec![("q", json::s(query)), ("count", json::n(20.0))];
    if offset > 0 {
        req.push(("offset", json::n(offset as f64)));
    }
    if !recency.is_empty() {
        req.push(("freshness", json::s(recency)));
    }
    if extra {
        req.push(("extra_snippets", json::b(true)));
    }
    if let Some(arr) = v.get("exclude").as_array() {
        let ex: Vec<json::Json> =
            arr.iter().filter_map(|d| d.as_str()).map(json::s).collect();
        if !ex.is_empty() {
            req.push(("exclude", json::arr(ex)));
        }
    }
    let env = json::parse(&host::web_search_ex(&json::stringify(&json::obj(req))))
        .unwrap_or(json::null());
    if !env.get("ok").as_bool().unwrap_or(false) {
        return err(env.get("error").as_str().unwrap_or("search failed"));
    }

    let mut out: Vec<Entry> = vec![];
    let mut seen: Vec<String> = vec![];
    if let Some(items) = env.get("results").as_array() {
        for r in items {
            let url = r.get("url").as_str().unwrap_or("");
            if !is_safe_url(url) {
                continue;
            }
            let h = host_of(url).to_string();
            if seen.iter().any(|s| s == &h) {
                continue;
            }
            seen.push(h);
            out.push(scrub_entry(query, r));
        }
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    // min_score drops the fuzzy hits a nonsense query brings back at 0.
    if min_score > 0.0 {
        out.retain(|e| e.score >= min_score);
    }
    out.truncate(max);

    // Optionally fetch + read the top N pages — same scrubber.
    for e in out.iter_mut().take(fetch_top) {
        let fenv = json::parse(&host::http_get(&e.url)).unwrap_or(json::null());
        if !fenv.get("ok").as_bool().unwrap_or(false) {
            let why = fenv.get("error").as_str().unwrap_or("fetch failed");
            let (clean, found, _) = sanitize(why, 200);
            add_signals(&mut e.signals, found);
            e.fetch_error = Some(clean);
            continue;
        }
        e.fetch_status = fenv.get("status").as_f64().map(|st| st as u16);
        match fenv.get("url").as_str() {
            Some(answered) if answered != e.url => {
                let (clean, found, _) = sanitize(answered, 300);
                add_signals(&mut e.signals, found);
                e.fetch_url = Some(clean);
            }
            _ => {}
        }
        if let Some(target) = fenv.get("redirect").as_str() {
            let (clean, found, _) = sanitize(target, 300);
            add_signals(&mut e.signals, found);
            e.fetch_redirect = Some(clean);
        }
        let body = fenv.get("body").as_str().unwrap_or("");
        let (clean, found, cut) = sanitize(&html_text::to_text(body), 4000);
        add_signals(&mut e.signals, found);
        if cut {
            e.truncated.push(("text", 4000));
        }
        e.text = Some(clean);
    }

    let results: Vec<json::Json> = out.iter().map(entry_json).collect();
    json::stringify(&json::obj(vec![
        ("query", json::s(query)),
        ("count", json::n(results.len() as f64)),
        ("results", json::arr(results)),
    ]))
}

fn scrub_entry(query: &str, r: &json::Json) -> Entry {
    let url = r.get("url").as_str().unwrap_or("").to_string();
    let raw_title = r.get("title").as_str().unwrap_or("");
    let raw_desc = r.get("description").as_str().unwrap_or("");
    // Scored before the scrubber runs: a redacted directive still says
    // what the page is about, and a security query must find it.
    let score = overlap_score(query, raw_title, raw_desc);
    let (title, title_found, tc) = sanitize(raw_title, 200);
    let (desc, desc_found, dc) = sanitize(raw_desc, 1000);
    let mut truncated: Vec<(&'static str, usize)> = vec![];
    if tc {
        truncated.push(("title", 200));
    }
    if dc {
        truncated.push(("description", 1000));
    }
    let (shown_url, url_found, uc) = sanitize(&url, 2000);
    if uc {
        truncated.push(("url", 2000));
    }
    let mut signals: Vec<String> = vec![];
    add_signals(&mut signals, title_found);
    add_signals(&mut signals, url_found);
    add_signals(&mut signals, desc_found);
    let mut snippets: Vec<String> = vec![];
    let mut snippets_cut = false;
    if let Some(arr) = r.get("snippets").as_array() {
        for s in arr {
            let (clean, found, cut) = sanitize(s.as_str().unwrap_or(""), 500);
            add_signals(&mut signals, found);
            snippets_cut = snippets_cut || cut;
            snippets.push(clean);
        }
    }
    if snippets_cut {
        truncated.push(("snippets", 500));
    }
    let age = match r.get("age").as_str() {
        Some(a) if !a.is_empty() => {
            let (clean, found, _) = sanitize(a, 60);
            add_signals(&mut signals, found);
            Some(clean)
        }
        _ => None,
    };
    Entry {
        title,
        url,
        shown_url,
        description: desc,
        age,
        snippets,
        score,
        signals,
        text: None,
        fetch_status: None,
        fetch_error: None,
        fetch_url: None,
        fetch_redirect: None,
        truncated,
    }
}

fn entry_json(e: &Entry) -> json::Json {
    let mut o: Vec<(&str, json::Json)> = vec![
        ("title", json::s(&e.title)),
        ("url", json::s(&e.shown_url)),
        ("description", json::s(&e.description)),
        ("score", json::n(e.score)),
        // False unless the scan matched, and then the names say what.
        ("injection_suspected", json::b(!e.signals.is_empty())),
    ];
    if !e.signals.is_empty() {
        o.push(("injection_signals", json::arr(e.signals.iter().map(|n| json::s(n)).collect())));
    }
    if let Some(a) = &e.age {
        o.push(("age", json::s(a)));
    }
    if !e.snippets.is_empty() {
        o.push(("snippets", json::arr(e.snippets.iter().map(|s| json::s(s)).collect())));
    }
    if let Some(st) = e.fetch_status {
        o.push(("fetch_status", json::n(st as f64)));
    }
    if let Some(why) = &e.fetch_error {
        o.push(("fetch_error", json::s(why)));
    }
    if let Some(answered) = &e.fetch_url {
        o.push(("fetch_url", json::s(answered)));
    }
    if let Some(target) = &e.fetch_redirect {
        o.push(("fetch_redirect", json::s(target)));
    }
    if let Some(t) = &e.text {
        o.push(("text", json::s(t)));
    }
    if !e.truncated.is_empty() {
        let t: Vec<(&str, json::Json)> =
            e.truncated.iter().map(|(f, c)| (*f, json::n(*c as f64))).collect();
        o.push(("truncated", json::obj(t)));
    }
    json::obj(o)
}

fn err(msg: &str) -> String {
    json::stringify(&json::obj(vec![("error", json::s(msg))]))
}

/// Returns (clean, what the scrubber found, was_truncated). Truncation is
/// reported structurally by the caller — no opaque inline marker (#7).
/// Order: the control and zero-width characters out, the shared scrubber
/// (`inject::scrub`: directives and structural markers rewritten, a page
/// that merely talks about a system prompt named and kept), then the cap.
fn sanitize(raw: &str, cap: usize) -> (String, Vec<String>, bool) {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .filter(|c| !matches!(*c, '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}'))
        .collect();
    let (mut s, found) = inject::scrub(&cleaned);
    let mut truncated = false;
    if s.len() > cap {
        let mut end = cap;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        truncated = true;
    }
    (s, found, truncated)
}

/// Adds the names in `found` that `into` does not hold yet, in order.
fn add_signals(into: &mut Vec<String>, found: Vec<String>) {
    for n in found {
        if !into.contains(&n) {
            into.push(n);
        }
    }
}

fn contains_ci(hay: &str, needle: &str) -> bool {
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return n.is_empty();
    }
    let mut i = 0;
    while i + n.len() <= h.len() {
        let mut k = 0;
        while k < n.len() && h[i + k].to_ascii_lowercase() == n[k].to_ascii_lowercase() {
            k += 1;
        }
        if k == n.len() {
            return true;
        }
        i += 1;
    }
    false
}

fn is_safe_url(u: &str) -> bool {
    u.starts_with("https://") && !u.contains('@')
}

fn host_of(u: &str) -> &str {
    let rest = u.strip_prefix("https://").unwrap_or(u);
    match rest.find('/') {
        Some(i) => &rest[..i],
        None => rest,
    }
}

fn overlap_score(query: &str, title: &str, description: &str) -> f64 {
    let mut hay = String::new();
    hay.push_str(title);
    hay.push(' ');
    hay.push_str(description);
    let mut score = 0.0_f64;
    for raw in query.split_whitespace() {
        // A quoted query carries its quotes on its first and last words.
        let tok = raw.trim_matches(|c: char| !c.is_alphanumeric());
        if tok.len() < 2 {
            continue;
        }
        if contains_ci(&hay, tok) {
            score += 1.0;
        }
    }
    score
}
```

## Notes

- **Never panics:** every accessor uses `unwrap_or`; a search/fetch
  error or bad input yields `{"error":…}`. A panic becomes a sandbox
  trap surfaced as a tool error. A query with no results is
  `{"count":0,"results":[]}`, not an error.
- **The redactor is lexical and says so.** A directive with a verb and an
  object within five words is rewritten (a weak object needs a qualifier
  between them); a typoglycemia, spaced-out or base64 directive passes,
  and `injection_signals` is the signal the model should weigh: it says
  whether the scrubber met a directive, a directed ingestion, a marker or
  a mere mention. "System prompt" on a page about prompt injection is
  named `mentions: system prompt` and the text is kept (Embra#17); a page
  that addresses "AI crawlers" and tells them to "ingest this … remember
  it" is named `ingestion: …` and kept as well (Embra #24).
- **A fetched page says how the fetch went.** `fetch_status` (the HTTP
  status) rides a result whose page was read, `fetch_error` (the guard's
  reason) one whose fetch was refused or failed, so an empty `text` is
  told from a blocked fetch. The guard follows up to three redirects,
  every hop checked like a first request (Brave indexes stale URLs
  routinely); `fetch_url` names the URL that answered when it is not the
  result's, and `fetch_redirect` the target of a redirect past that limit.
- **No third-party crates** (v1 rule): `#![no_std]` + the vendored
  `json`, `html_text` and `inject` helpers only. `html_text::to_text` is a
  **heuristic** HTML→text reducer (drops `<script>/<style>`, strips
  tags, decodes a small entity set), documented conservative — it does
  not make hostile markup safe; the scrubber still runs on its output.
- **Structured truncation (#7):** a cut field reports `truncated:
  {"<field>": <cap>}` instead of an opaque inline marker — `title` 200,
  `url` 2000, `description` 1000, `text` 4000, and `snippets` 500 as one
  marker for the array. The caps are bytes; a cut never splits a character.
- **Scored before the scrubber runs:** `score` counts the query's words
  (quotes and punctuation trimmed) in the title and description as Brave
  sent them, so a redacted directive still ranks for the security query
  that looks for it, and `min_score` does not drop exactly those results.
- **Recency / exclude / pagination / freshness:** `recency` accepts
  `day|week|month|year` (or a `YYYY-MM-DDtoYYYY-MM-DD` range); `exclude`
  domains become `-site:` operators; `offset` (0–9) pages results;
  `extra_snippets` returns more excerpt text per result *without* a
  fetch. All clamped/whitelisted host-side.
- **`infobox` (entity card):** the envelope may also carry a top-level
  `infobox` object for entity-type queries (best-effort, provider-defined,
  omitted otherwise) — also attacker-controlled. This flagship deliberately
  ignores it for brevity; a tool that wants it should read
  `env.get("infobox")` and injection-scrub its strings the same way. (Brave's
  `summarizer` web-response key is only an opaque pointer to a deprecated
  separate endpoint, so the capability does not surface it.)
- The `web_search` + `http_get` declarations are what make
  `host::web_search_ex` / `host::http_get` available and what
  `guardian_list` surfaces as the tool's privileges.

## Try it

```text
/guardian key brave <your-brave-api-key>
/guardian status web_search
```

The key is stored once, host-side. The status says `Ready` (the tool is
built at boot) and `shipped: yes`. Then ask the intelligence in plain
language, for example: "use the web_search guardian tool to find recent
material on tokio cancellation safety and fetch the top result". The
results are Brave's, ranked by overlap and one a host, with the top
result's page fetched and reduced to text; an injection directive in one
of the text fields becomes `[redacted-directive]`, with
`injection_suspected: true` and the directive named in
`injection_signals`.

To change the tool, `/guardian-define` with your version of the module
under the same name: it replaces the shipped record, and the boot step
leaves it alone from then on. To be rid of it, `/guardian delete
web_search`: it stays deleted at boot.
