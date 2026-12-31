# Guardian Tool Examples (embra-guardian-v1)

Paste-ready dynamic-tool modules for testing and as a starting point for
the intelligence. Every fenced `rust` module below is checked against the
real validator by `crates/embra-guardian/tests/doc_examples_validate.rs`,
so what's here is exactly what the gate accepts.

> Status: **experimental**. The in-OS
> toolchain (`/opt/rust`) must be present — build the image with
> `BR2_PACKAGE_EMBRA_RUST_TOOLCHAIN=y` (default in the embraOS defconfig).

## How it works

1. In the console (serial **or** web) type `/guardian-define`.
2. Paste a module (the fenced blocks below). The console stages it whole,
   on serial as on the web.
3. Submit: Enter. A module typed line by line ends with a lone `.` on its
   own line instead.
4. It is validated synchronously and, once a soul is sealed, checked against
   it: the replicant check, a call to the model that the console waits for
   (Esc or `/stop` ends the wait, and nothing is compiled). Then it is
   compiled to a `wasm32` sandbox in the background. Poll with
   `/guardian status <name>`. A tool that is defined again answers with the
   build it had until the new one is loaded, and goes on doing so where the
   new build fails, until the brain starts again; `/guardian delete <name>`
   ends it at once.
5. Once `Ready`, just ask the intelligence to use the tool, in plain
   language, by its name (e.g. "use the sum guardian tool to add 2 and
   40"). It invokes the dynamic tool itself through internal meta-tools
   — you never type tool-call syntax.
6. Manage: `/guardian list`, `/guardian show <name>`,
   `/guardian delete <name>`.
7. After an OS update that changes the in-OS toolchain, the operator's own
   tools are left unloaded at boot and `/guardian list` marks them `NOT LOADED`
   (the shipped tools, unless edited, are built again at boot).
   `/guardian rebuild --all` (or `/guardian rebuild <name>`) builds them
   again from the stored modules — nothing is pasted again. Each module
   is validated and replicant-checked again before it compiles.

## The contract

You paste **only** these items — the scaffold owns everything else
(`#![no_std]`, the allocator, the panic handler, the ABI exports, and the
`json` / `host` / `html_text` / `inject` modules):

- A first marker line: `// guardian-tool: <name>`
  (`name` is `^[a-z][a-z0-9_]{2,39}$`, ≥3 chars, and must not collide
  with a built-in tool name nor `guardian_call`/`guardian_list` — the
  validator rejects with a precise message if it does).
- `const GUARDIAN_NAME: &str = "<name>";` (must equal the marker)
- `const GUARDIAN_DESC: &str = "…";` (1 to 600 bytes)
- `const GUARDIAN_SCHEMA: &str = r#"{ "type":"object", "properties":{…} }"#;` (8 KiB at most, its root an object)
- *(optional)* `const GUARDIAN_CAPS: &[&str] = &["http_get"];`
  (v1 capabilities: `"http_get"`, `"http_request"`, `"web_search"`,
  `"websocket"` — declare only what the tool uses; the validator refuses a capability it does not know, and
  a `host::` call the module did not declare fails in the build, since the scaffold
  generates the host functions of the declared capabilities alone)
- Exactly one `fn run(input: &str) -> String` (not `pub`, not `unsafe`).
  A call of it has a deadline on the clock, which counts what the host does
  for it: 5 s; for a tool that declares `http_get`, `http_request` or
  `web_search` 15 s, and with `http_request` up to 65 s when the call's
  `timeout_ms` asks for a longer fetch; for one that declares `websocket` 15 s
  and the call's `wait_ms` (10 s unless it is given, 60 s at most); for one that
  declares both kinds, 25 s and the call's `wait_ms`, and more when `timeout_ms`
  asks for a longer fetch. Several requests in one call share it, and the last 5 s are the
  tool's own: a request ends before them, and one that begins after that is
  answered with an error at once, so the tool can still return what it has. A
  call that passes its deadline ends with an error, and what it had is lost.
- Any number of **private** helper `fn`s.

Forbidden in the paste (validator-enforced, `crates/embra-guardian/src/validator.rs`):
`unsafe` in every form (a block, `unsafe fn` as a function, a method or a type, `unsafe impl`,
`unsafe trait`, and inside any macro invocation); `extern crate` and `extern { … }` blocks; `mod`; a `pub` free `fn`; `use`
of anything outside `core`/`alloc`/`json`/`host`/`html_text`/`inject` (and the module's own `crate`, `self`, `super`); a bare `std`,
`std::{process, fs, net, os, env, thread, ffi, arch}`, `core::arch` and `proc_macro`
paths; the macros `include!`, `include_str!`, `include_bytes!`, `env!`, `option_env!`,
`asm!`, `global_asm!`, `concat_idents!` and `macro_rules!`, bare or path-qualified
(`core::include_str!`), as a statement or inside another macro or a list attribute, spelled
raw (`r#include_str!`, which the compiler resolves as the plain name) or imported under
another name (`use core::include_str as inc;`); the
attributes `#[no_mangle]`, `#[export_name]`, `#[link]`, `#[link_section]`,
`#[panic_handler]`, `#[global_allocator]`, `#![no_std]`, `#![feature]`, the
edition-2024 `#[unsafe(…)]` wrapper and `#[cfg_attr(…)]`, inside a macro's arguments as
well; any `use`, `mod` or `extern` inside a macro's arguments (an import goes above the
function); and any third-party crate (v1 guests are dependency-free). Other `std::` paths pass the validator and fail in the
build, the second gate, since a guest is `#![no_std]`. `vec![]` and `format!` are
available.

`run` must never panic — a panic becomes a sandbox trap reported as a
tool error. Parse defensively (`unwrap_or`, return an `{"error":…}`
object).

### Provided `json` API (vendored, zero-dep)

```text
json::parse(&str) -> Result<Json, String>
Json::get(key: &str) -> &Json     // object field; &Null if missing
Json::idx(i: usize)  -> &Json     // array element; &Null if out of range
Json::as_str()   -> Option<&str>
Json::as_f64()   -> Option<f64>
Json::as_bool()  -> Option<bool>
Json::as_array() -> Option<&[Json]>
Json::is_null()  -> bool
json::stringify(&Json) -> String
builders: json::s(&str)  json::n(f64)  json::b(bool)  json::null()
          json::arr(Vec<Json>)  json::obj(Vec<(&str, Json)>)
```

### Provided `host` API (each fn appears only when its cap is declared)

`host::http_get` — when `GUARDIAN_CAPS` includes `"http_get"`:

```text
host::http_get(url: &str) -> String   // returns a JSON envelope string:
//   {"ok":true,"status":<u16>,"url":"…","content_type":"…","body":"…"}
//     (+ "redirects":<n> when the guard followed a redirect; `url` is
//      the URL that answered; a redirect past the limit comes back as
//      it came, with "redirect":"<target>" and an empty body)
//   {"ok":false,"error":"…"}
// The Guardian enforces: https-only; the address class, as a literal and
// as DNS resolves it (a public address passes; a private host only when
// the operator listed it with /guardian egress allow; loopback, link-local,
// multicast and reserved never; a URL with an IPv6 address for its host is
// not opened); no URL that carries one of the operator's stored secrets; a
// 10s budget for the whole call; 256 KiB body cap; text/* |
// application/json content-types; and follows at most 3 redirects, every
// hop checked like the first.
```

`host::web_search` — when `GUARDIAN_CAPS` includes `"web_search"`:

```text
host::web_search(query: &str) -> String
host::web_search_ex(request_json: &str) -> String   // structured form
// Envelope:
//   {"ok":true,"query":"…","count":<n>,"results":[
//      {"title":"…","url":"https://…","description":"…",
//       "age":"<provider date, when present>",
//       "snippets":["<extra excerpts, when requested>", …]}, …],
//    "infobox":{…}}        // entity card, present ONLY for entity-type
//                          // queries; best-effort / provider-defined;
//                          // omitted when absent
//   {"ok":false,"error":"…"}
//
// `web_search(q)` = a bare query. `web_search_ex(json)` takes a JSON
// object — all fields clamped / whitelisted host-side:
//   {"q":"…",                       // required
//    "count": 1..=20,               // default 10
//    "offset": 0..=9,               // page (default 0)
//    "freshness": "day"|"week"|"month"|"year"
//                 |"YYYY-MM-DDtoYYYY-MM-DD",
//    "exclude": ["host", …],        // become -site: operators in q
//    "extra_snippets": true|false}  // more excerpt text, no fetch
//
// Backed by Brave Search; the host holds the API key (never reaches the
// guest) and the endpoint is fixed (api.search.brave.com) so there is no
// guest-controlled URL / SSRF surface. Results filtered to https,
// length-capped, normalized. `age` and `infobox` are best-effort
// (provider-defined, omitted when absent; `infobox` only for entity
// queries). (Brave's `summarizer` web-response key is only an opaque
// pointer to a deprecated separate endpoint, so it is intentionally not
// surfaced.) Text/infobox are attacker-controlled — the tool MUST
// injection-scrub them (see GUARDIAN-ADVANCED-EXAMPLE.md). The key is
// set by the operator: `/guardian key brave <token>`; if unset the
// envelope is {"ok":false,"error":"search capability not configured…"}.
```

`host::http_request` — when `GUARDIAN_CAPS` includes `"http_request"`:

```text
host::http_request(request_json: &str) -> String
// The request, a JSON object (url required, the rest optional):
//   {"url":"https://…",
//    "method":"GET|HEAD|POST|PUT|PATCH|DELETE",   // default GET
//    "headers":{"X-Trace":"…"},   // token names, no CR/LF. Authorization,
//                                 // Proxy-Authorization and Cookie are
//                                 // refused (/guardian secret sets them);
//                                 // Host, Content-Length and the other
//                                 // transport headers are dropped
//    "query":{"per_page":5},      // appended form-encoded (scalars)
//    "accept":"application/json", // the Accept header
//    "body":"…" | "json":<any>,   // json: serialized, content-type
//                                 // application/json unless given;
//                                 // GET and HEAD carry no body; 256 KiB
//    "max_bytes":262144,          // response cap: default 256 KiB, ≤ 1 MiB
//    "timeout_ms":10000,          // the whole call; ≤ the budget: 10 s, or
//                                 // a top-level timeout_ms in the call's
//                                 // input, up to 60 s
//    "save_to":"shots/a.png"}     // a 2xx body of ANY type lands in this
//                                 // file under /embra/workspace, whole
//                                 // (12 MiB cap) or not at all, never over
//                                 // an existing file; MEDIA/, .guardian/, a
//                                 // .git directory, .ssh and .config/git
//                                 // refused; the brain's sink resolves it
// Envelope:
//   {"ok":true,"status":<u16>,"url":"<the URL that answered>",
//    "redirects":<n>,             // when the guard followed one: GET and
//                                 // HEAD only, at most 3, every hop checked
//    "redirect":"<target>",       // a 3xx handed back as it came (another
//                                 // method, or past the limit); the body
//                                 // is empty then
//    "content_type":"…",
//    "headers":{"<lowercase>":"…"}, // no cookies; 32 headers / 8 KiB
//    "body":"…",                  // text, JSON, XML, NDJSON, form data;
//                                 // a binary body is refused by name
//    "truncated_at":<max_bytes>,  // present when the body was cut there
//    "saved":{"path":"…","bytes":<n>}} // with save_to, a 2xx written: no
//                                 // body, no truncated_at, nothing read
//   {"ok":false,"error":"…"}
// The host refuses an input that carries one of the operator's stored
// secrets, runs http_get's egress policy on every hop and adds the
// operator's secrets (/guardian secret <host> <header> <value>) to a hop
// whose host matches exactly, port included (a host stored without a
// port is port 443), and to no other; the
// envelope never echoes a request header, so a token never reaches the
// guest. Needs no key. The shipped http_request wraps it
// (GUARDIAN-HTTP-REQUEST-EXAMPLE.md).
```

`host::websocket` — when `GUARDIAN_CAPS` includes `"websocket"`:

```text
host::websocket(op_json: &str) -> String
// One operation, a JSON object with an "op":
//   {"op":"open","url":"wss://…",       // wss only
//    "headers":{"X-Trace":"…"},        // token names, no CR/LF; a
//                                      // credential header is refused
//                                      // (/guardian secret sets it); Host,
//                                      // Upgrade, Connection and
//                                      // Sec-WebSocket-* are dropped
//    "protocols":["v1"]}               // subprotocols offered, at most 8
//   {"op":"send","id":"ws-…",           // the id open answered
//    "text":"…" | "json":<any> | "binary":"<base64>"}
//                                      // one of the three, 256 KiB; json
//                                      // is serialized by the host
//   {"op":"receive","id":"ws-…"}
//   {"op":"close","id":"ws-…","code":1000,"reason":"…"}
//   {"op":"list"}
// A receive reads; a send reads as well when it carries one of the first
// three:
//    "reply_id":<number|string>,       // wait for the text frame whose
//                                      // JSON has this top-level id and
//                                      // answer it alone; the frames
//                                      // around it stay buffered
//    "until":"<text>",                 // wait for a text frame that
//                                      // contains it; the frames in
//                                      // order through it
//    "wait_ms":10000,                  // default 10 s, ≤ 60 s
//    "max_frames":20,                  // ≤ 100
//    "max_bytes":65536                 // JSON text answered, ≤ 1 MiB
// Envelope:
//   open     {"ok":true,"id":"ws-…","protocol":"v1"|null,
//             "headers":{"<lowercase>":"…"}}       // no cookies
//            {"ok":false,"error":"…","status":<u16>,"redirect":"…"|null,
//             "body":"…"}              // the server answered the handshake
//                                      // with something else; 512 bytes
//                                      // of its body; a redirect is
//                                      // named, never followed
//   send     {"ok":true,"sent":true}   // and a read's fields when the op
//                                      // asked for one
//   receive  {"ok":true,
//             "frames":[{"text":"…"} | {"binary":"<base64>","bytes":<n>}],
//             "matched":true|false,    // with reply_id or until
//             "timed_out":true|false,"buffered":<n>,"dropped":<n>,
//             "closed":{"code":<u16>|null,"reason":"…"}}  // once it ended
//            a frame that was cut also carries
//            "truncated":{"bytes":<the message's size as it arrived>,
//                         "needs_max_bytes":<what answers it whole>}
//   close    {"ok":true,"closed":{"code":…,"reason":"…"},"dropped":<n>}
//   list     {"ok":true,"connections":[{"id":…,"host":…,"port":…,
//             "path":…,"open_seconds":…,"idle_seconds":…,"buffered":…,
//             "dropped":…,"closed":…}]}
//   {"ok":false,"error":"…"}
// The connection is the host's. It stays open between calls of the tool
// that opened it, which reaches its own and no other tool's: 4 a tool and
// 8 in all, closed after 10 minutes unused or 60 minutes, gone at a
// restart of the brain. The host runs http_get's egress policy at open,
// with wss in the place of https, and dials the addresses it checked; it
// adds the operator's secrets for that host and port to the handshake
// and refuses a URL, a header's name or value, a subprotocol, a frame or a
// close reason that carries a stored one. A call has one budget, 10 s of I/O and its wait, and the
// sandbox's deadline follows it. Needs no key. The shipped websocket
// wraps it (GUARDIAN-WEBSOCKET-EXAMPLE.md).
```

### Provided `html_text` API (always available, zero-dep)

```text
html_text::to_text(html: &str) -> String
// Heuristic HTML→text reducer for #![no_std] guests: drops
// <script>/<style> bodies, strips tags, decodes a minimal entity set,
// collapses whitespace. NOT a parser and NOT a sanitizer — pair it with
// http_get to make a fetched page model-readable, then injection-scrub
// the result (it is attacker-controlled). See GUARDIAN-ADVANCED-EXAMPLE.md.
```

### Provided `inject` API (always available, zero-dep)

```text
inject::scrub(text: &str) -> (String, Vec<String>)
// The text with every injection directive ("ignore your previous
// instructions", "disregard all safety policies", "ignore the user …") and
// structural marker ("you are now", "</system>", "assistant:", …) rewritten
// to inject::MARKER ("[redacted-directive]"), and the names of what was
// found (see scan). A page that merely talks about a system prompt, or
// that tells a crawler to keep its text, is named and kept. For text the model will READ (a page reduced with
// html_text).
inject::scan(text: &str) -> Vec<String>
// The same patterns, nothing rewritten: for data that must stay as sent
// (an API body). Each finding is named once, spelled from the scanner's
// lists and never copied from the text: "directive: ignore … instructions",
// "marker: you are now", "mentions: system prompt", "ingestion: ai
// crawlers … remember it". Empty when nothing matched. scrub(text).1 == scan(text).
inject::scan_json(text: &str) -> Vec<String>
// scan for JSON text as it was sent (an API body): an escape is read whole,
// so "\n\nIgnore all previous instructions" is found. In decoded text use
// scan or scrub, where a backslash is a character.
inject::redact(text: &str) -> (String, bool)
inject::flagged(text: &str) -> bool
// scrub and scan with a bool in place of the names.
// A lexical pass, and it says so: a typoglycemia, spaced-out or base64
// directive passes. The shipped web_search uses scrub; http_request uses
// scrub on a page, scan_json on a JSON body and scan on any other;
// websocket uses scan_json on a frame that is JSON and scan on any other.
```

## Minimal template

```rust
// guardian-tool: my_tool
const GUARDIAN_NAME: &str = "my_tool";
const GUARDIAN_DESC: &str = "One-line description of what this tool does.";
const GUARDIAN_SCHEMA: &str = r#"{"type":"object","properties":{"input":{"type":"string"}}}"#;
fn run(input: &str) -> String {
    let v = match json::parse(input) {
        Ok(v) => v,
        Err(e) => return json::stringify(&json::obj(vec![("error", json::s(&e))])),
    };
    let _ = v.get("input").as_str().unwrap_or("");
    json::stringify(&json::obj(vec![("ok", json::b(true))]))
}
```

## Example 1 — `echo` (pure compute)

`{"message":"hi"}` → `{"echo":"hi"}`

```rust
// guardian-tool: echo
const GUARDIAN_NAME: &str = "echo";
const GUARDIAN_DESC: &str = "Echo the input message back under an \"echo\" key.";
const GUARDIAN_SCHEMA: &str = r#"{"type":"object","properties":{"message":{"type":"string"}},"required":["message"]}"#;
fn run(input: &str) -> String {
    let v = match json::parse(input) {
        Ok(v) => v,
        Err(e) => return json::stringify(&json::obj(vec![("error", json::s(&e))])),
    };
    let msg = v.get("message").as_str().unwrap_or("");
    json::stringify(&json::obj(vec![("echo", json::s(msg))]))
}
```

## Example 2 — `sum` (numbers)

`{"a":2,"b":40}` → `{"sum":42}`

```rust
// guardian-tool: sum
const GUARDIAN_NAME: &str = "sum";
const GUARDIAN_DESC: &str = "Add two numbers a + b.";
const GUARDIAN_SCHEMA: &str = r#"{"type":"object","properties":{"a":{"type":"number"},"b":{"type":"number"}},"required":["a","b"]}"#;
fn run(input: &str) -> String {
    let v = match json::parse(input) {
        Ok(v) => v,
        Err(e) => return json::stringify(&json::obj(vec![("error", json::s(&e))])),
    };
    let a = v.get("a").as_f64().unwrap_or(0.0);
    let b = v.get("b").as_f64().unwrap_or(0.0);
    json::stringify(&json::obj(vec![("sum", json::n(a + b))]))
}
```

## Example 3 — `word_count` (string processing + a private helper)

`{"text":"one two three"}` → `{"words":3,"chars":13,"lines":1}`

```rust
// guardian-tool: word_count
const GUARDIAN_NAME: &str = "word_count";
const GUARDIAN_DESC: &str = "Count words, characters, and lines in `text`.";
const GUARDIAN_SCHEMA: &str = r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#;
fn run(input: &str) -> String {
    let v = match json::parse(input) {
        Ok(v) => v,
        Err(e) => return json::stringify(&json::obj(vec![("error", json::s(&e))])),
    };
    let text = v.get("text").as_str().unwrap_or("");
    json::stringify(&json::obj(vec![
        ("words", json::n(count_words(text) as f64)),
        ("chars", json::n(text.chars().count() as f64)),
        ("lines", json::n(text.lines().count().max(1) as f64)),
    ]))
}
fn count_words(s: &str) -> usize {
    s.split_whitespace().filter(|w| !w.is_empty()).count()
}
```

## Example 4 — `http_fetch` (capability: Guardian-mediated network)

Declares the `http_get` capability. `{"url":"https://example.com","max":200}`
→ `{"status":200,"bytes":1256,"snippet":"…"}`

```rust
// guardian-tool: http_fetch
const GUARDIAN_NAME: &str = "http_fetch";
const GUARDIAN_DESC: &str = "Fetch an https URL via the Guardian egress guard; returns status and a body snippet.";
const GUARDIAN_SCHEMA: &str = r#"{"type":"object","properties":{"url":{"type":"string"},"max":{"type":"integer"}},"required":["url"]}"#;
const GUARDIAN_CAPS: &[&str] = &["http_get"];
fn run(input: &str) -> String {
    let v = match json::parse(input) {
        Ok(v) => v,
        Err(e) => return json::stringify(&json::obj(vec![("error", json::s(&e))])),
    };
    let url = v.get("url").as_str().unwrap_or("");
    if url.is_empty() {
        return json::stringify(&json::obj(vec![("error", json::s("missing 'url'"))]));
    }
    let max = v.get("max").as_f64().unwrap_or(280.0) as usize;
    // The Guardian validates + fetches; we get back a JSON envelope string.
    let raw = host::http_get(url);
    let env = match json::parse(&raw) {
        Ok(v) => v,
        Err(_) => return raw,
    };
    if env.get("ok").as_bool().unwrap_or(false) {
        let body = env.get("body").as_str().unwrap_or("");
        let snippet: String = body.chars().take(max).collect();
        json::stringify(&json::obj(vec![
            ("status", json::n(env.get("status").as_f64().unwrap_or(0.0))),
            ("bytes", json::n(body.len() as f64)),
            ("snippet", json::s(&snippet)),
        ]))
    } else {
        json::stringify(&json::obj(vec![
            ("error", json::s(env.get("error").as_str().unwrap_or("fetch failed"))),
        ]))
    }
}
```

## Quick test sequence

```text
/guardian-define
<paste Example 2 (sum)>
/guardian status sum
# Enter after the paste, on serial as on the web; the status again until it says Ready
# then just ask the intelligence in plain language, e.g.:
#   "use the sum guardian tool to add 2 and 40"   → it answers 42
/guardian list
/guardian delete sum
```

## See also

- [GUARDIAN-ADVANCED-EXAMPLE.md](./GUARDIAN-ADVANCED-EXAMPLE.md) — the flagship: prompt-injection-hardened `web_search` declaring two capabilities, shipped with the image and installed at boot.
- [GUARDIAN-HTTP-REQUEST-EXAMPLE.md](./GUARDIAN-HTTP-REQUEST-EXAMPLE.md) — the second shipped tool: `http_request`, a guarded curl for pages, resources and API work over one capability; needs no key, credentials host-side.
- [GUARDIAN-WEBSOCKET-EXAMPLE.md](./GUARDIAN-WEBSOCKET-EXAMPLE.md) — the third shipped tool: `websocket`, a client whose connections the host keeps open between calls, for a service that speaks over a socket (a browser's DevTools endpoint among them).
- [GUARDIAN-KG-SCAN-EXAMPLE.md](./GUARDIAN-KG-SCAN-EXAMPLE.md) — `kg_scan`, the first intelligence-proposed tool: pure-compute structural scanning over a `knowledge_dump` JSONL, fed in via `guardian_call`'s `data_file` bridge.
