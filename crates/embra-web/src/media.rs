//! `PUT /api/media` (upload) and `GET /api/media/{id}` (serve) — the
//! browser's door to the brain's MEDIA store, via apid's unary
//! `PutMedia` / `GetMedia` (same fresh-channel pattern as `/api/stop`).
//!
//! Upload is a raw body (no multipart — reqwest/axum multipart is not in
//! the tree and the browser can `fetch` a Blob body directly):
//!   headers `Content-Type: image/*` (a hint; the brain sniffs bytes),
//!           `X-Embra-Name: <percent-encoded filename>`,
//!           `X-Embra-Session: <session name>` (staging owner, optional).
//! Response JSON for an image: `{kind:"image", id, media_type, width,
//! height, bytes, name, origin, path, url}`; for a text file, which the
//! brain writes to `uploads/` by name: `{kind:"file", id:"", path, name,
//! media_type, bytes}`. The path is the handle a later message carries in
//! `file_paths`.
//!
//! Serving sets `Content-Type` from the store's sidecar, `nosniff`, a cache
//! policy under which a browser asks before each use of what it kept, and
//! an inline disposition with the sanitized name. Ids are validated here
//! BEFORE the RPC so a malformed path never reaches the brain.
//!
//! Trust model: the rest of `/api/*`'s — TLS, and the access token on every
//! request (`access.rs`; a write passes the Origin rule as well). What this
//! route adds is a disk-fill / decode vector, bounded by what is kept of a
//! body here (`whole_upload`) and the brain's size/dimension caps.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use embra_common::proto::apid::embra_api_client::EmbraApiClient;
use embra_common::proto::apid::{GetMediaRequest, PutMediaRequest};
use embra_common::proto::brain;
use embra_tools_core::{MEDIA_UPLOAD_MAX, upload_too_large};
use futures_util::StreamExt;
use prost::Message as ProstMessage;
use serde_json::{Value, json};
use tonic::transport::Channel;

use crate::state::AppState;

const NAME_MAX: usize = 120;

/// One of the hops that receive image bytes. Each of them raises tonic's
/// 4 MiB default to `GRPC_MAX_MESSAGE_BYTES`; left at the default, an image
/// above it fails on its way back to the browser.
pub(crate) fn client(gateway: &crate::gateway::Gateway) -> Result<EmbraApiClient<Channel>, String> {
    Ok(EmbraApiClient::new(gateway.channel(None)?)
        .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES))
}

/// Strict media-id grammar (mirror of the brain's `parse_media_id`):
/// `att-|gen-<YYYYMMDDTHHMMSSZ>-<8 hex>` or `view-<16 hex>`.
pub fn valid_media_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 40 {
        return false;
    }
    let Some((prefix, rest)) = id.split_once('-') else {
        return false;
    };
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match prefix {
        "view" => rest.len() == 16 && hex(rest),
        "att" | "gen" => {
            let Some((stamp, h)) = rest.split_once('-') else {
                return false;
            };
            stamp.len() == 16
                && stamp.as_bytes()[8] == b'T'
                && stamp.as_bytes()[15] == b'Z'
                && stamp[..8].bytes().all(|b| b.is_ascii_digit())
                && stamp[9..15].bytes().all(|b| b.is_ascii_digit())
                && h.len() == 8
                && hex(h)
        }
        _ => false,
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Strip anything that would break a `Content-Disposition` quoted string.
pub(crate) fn disposition_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\')
        .take(NAME_MAX)
        .collect()
}

pub(crate) fn json_error(status: StatusCode, msg: String) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

pub(crate) fn status_from_tonic(code: tonic::Code) -> StatusCode {
    match code {
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::ResourceExhausted => StatusCode::PAYLOAD_TOO_LARGE,
        tonic::Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_GATEWAY,
    }
}

pub fn media_json(m: &brain::MediaRef) -> Value {
    json!({
        "kind": "image",
        "id": m.id,
        "media_type": m.media_type,
        "width": m.width,
        "height": m.height,
        "bytes": m.byte_size,
        "name": m.name,
        "origin": m.origin,
        "path": m.path,
        "url": format!("/api/media/{}", m.id),
    })
}

/// The answer for a text or document upload: no id and no serving URL,
/// the path is what the next message names; a document's caption is what
/// its reader says of it ("PDF, 34 pages"), empty for a text file.
pub fn file_json(f: &brain::FileRef) -> Value {
    json!({
        "kind": "file",
        "id": "",
        "path": f.path,
        "name": f.name,
        "media_type": f.media_type,
        "bytes": f.byte_size,
        "caption": f.caption,
    })
}

/// The body of an upload, read to its last byte: an answer that is written
/// while the client still sends is lost (`backups::refuse`). What goes over
/// the limit is counted and not kept. An error is the refusal to answer.
async fn whole_upload(headers: &HeaderMap, body: Body) -> Result<Vec<u8>, (StatusCode, String)> {
    let declared = header_str(headers, "content-length").parse().unwrap_or(0);
    if let Some(why) = upload_too_large(declared) {
        crate::backups::take_what_is_sent(headers, body).await;
        return Err((StatusCode::PAYLOAD_TOO_LARGE, why));
    }
    let (mut kept, mut bytes) = (Vec::new(), 0u64);
    let mut frames = body.into_data_stream();
    while let Some(frame) = frames.next().await {
        let frame = frame.map_err(|e| (StatusCode::BAD_REQUEST, format!("the upload broke off: {e}")))?;
        bytes += frame.len() as u64;
        if bytes > MEDIA_UPLOAD_MAX as u64 {
            kept = Vec::new();
        } else {
            kept.extend_from_slice(&frame);
        }
    }
    match upload_too_large(bytes) {
        Some(why) => Err((StatusCode::PAYLOAD_TOO_LARGE, why)),
        None if kept.is_empty() => Err((StatusCode::BAD_REQUEST, "empty upload".into())),
        None => Ok(kept),
    }
}

pub async fn api_media_put(State(st): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let data = match whole_upload(&headers, body).await {
        Ok(data) => data,
        Err((status, why)) => return json_error(status, why),
    };
    // Percent-encoded: a header cannot carry a UTF-8 name as it is.
    let name: String = embra_tools_core::percent_decode(header_str(&headers, "x-embra-name"))
        .chars()
        .filter(|c| !c.is_control())
        .take(NAME_MAX)
        .collect();
    let session = header_str(&headers, "x-embra-session").to_string();
    let media_type_hint = header_str(&headers, "content-type").to_string();
    let mut client = match client(&st.gateway) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::BAD_GATEWAY, e),
    };
    let resp = client
        .put_media(PutMediaRequest {
            session_name: session,
            name,
            media_type_hint,
            data,
        })
        .await;
    match resp {
        Ok(r) => match brain::PutMediaResponse::decode(r.into_inner().payload.as_slice()) {
            Ok(decoded) => match (decoded.media, decoded.file) {
                (Some(m), _) => Json(media_json(&m)).into_response(),
                (None, Some(f)) => Json(file_json(&f)).into_response(),
                (None, None) => json_error(StatusCode::BAD_GATEWAY, "brain returned no media meta".into()),
            },
            Err(e) => json_error(StatusCode::BAD_GATEWAY, format!("decode brain response: {e}")),
        },
        Err(status) => json_error(status_from_tonic(status.code()), status.message().to_string()),
    }
}

pub async fn api_media_get(State(st): State<AppState>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if !valid_media_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, format!("invalid media id '{id}'"));
    }
    if browser_has(&headers, &id) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        ask_each_time(resp.headers_mut(), &id);
        return resp;
    }
    let mut client = match client(&st.gateway) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::BAD_GATEWAY, e),
    };
    let resp = match client.get_media(GetMediaRequest { id: id.clone() }).await {
        Ok(r) => r,
        Err(status) => return json_error(status_from_tonic(status.code()), status.message().to_string()),
    };
    let decoded = match brain::GetMediaResponse::decode(resp.into_inner().payload.as_slice()) {
        Ok(d) => d,
        Err(e) => return json_error(StatusCode::BAD_GATEWAY, format!("decode brain response: {e}")),
    };
    let Some(meta) = decoded.media else {
        return json_error(StatusCode::BAD_GATEWAY, "brain returned no media meta".into());
    };
    media_response(&meta, decoded.data)
}

/// The image's tag, its id: the bytes behind an id do not change.
fn tag_of(id: &str) -> String {
    format!("\"{id}\"")
}

/// Whether the browser says that it has this image (`If-None-Match`).
fn browser_has(headers: &HeaderMap, id: &str) -> bool {
    let tag = tag_of(id);
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|named| named.trim())
        .map(|named| named.strip_prefix("W/").unwrap_or(named))
        .any(|named| named == tag || named == "*")
}

/// A browser may keep an image and asks before each use of it whether it
/// still may: the request goes through the token and the login like any
/// other, so an image it was sent this way is not shown on a console that is
/// locked.
fn ask_each_time(headers: &mut HeaderMap, id: &str) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    if let Ok(tag) = HeaderValue::from_str(&tag_of(id)) {
        headers.insert(header::ETAG, tag);
    }
}

/// The bytes with the type the store declares, never sniffed, and asked for
/// before each use ([`ask_each_time`]).
pub fn media_response(meta: &brain::MediaRef, data: Vec<u8>) -> Response {
    let media_type = if matches!(
        meta.media_type.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        meta.media_type.clone()
    } else {
        "application/octet-stream".to_string()
    };
    let mut resp = (StatusCode::OK, data).into_response();
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&media_type) {
        h.insert(header::CONTENT_TYPE, v);
    }
    ask_each_time(h, &meta.id);
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    let disposition = format!("inline; filename=\"{}\"", disposition_name(&meta.name));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_upload_answer_carries_its_path_and_kind_and_an_image_answer_says_image() {
        let f = file_json(&brain::FileRef {
            path: "/embra/workspace/uploads/notes.md".into(),
            name: "notes.md".into(),
            byte_size: 1234,
            media_type: "text/markdown".into(),
            origin: "attached".into(),
            caption: String::new(),
            tool_use_id: String::new(),
            replay: false,
        });
        assert_eq!(
            f,
            json!({
                "kind": "file",
                "id": "",
                "path": "/embra/workspace/uploads/notes.md",
                "name": "notes.md",
                "media_type": "text/markdown",
                "bytes": 1234,
                "caption": ""
            })
        );
        // A document's answer carries what its reader said of it, for the
        // card the page shows.
        let d = file_json(&brain::FileRef {
            path: "/embra/workspace/uploads/paper.pdf".into(),
            name: "paper.pdf".into(),
            byte_size: 512 * 1024,
            media_type: "application/pdf".into(),
            origin: "attached".into(),
            caption: "PDF, 34 pages".into(),
            tool_use_id: String::new(),
            replay: false,
        });
        assert_eq!((d["kind"].as_str(), d["caption"].as_str()), (Some("file"), Some("PDF, 34 pages")));
        let m = media_json(&brain::MediaRef {
            id: "att-20260820T153012Z-1a2b3c4d".into(),
            media_type: "image/png".into(),
            width: 2,
            height: 2,
            byte_size: 70,
            name: "px.png".into(),
            origin: "attached".into(),
            path: "/embra/workspace/MEDIA/att-20260820T153012Z-1a2b3c4d.png".into(),
            caption: String::new(),
            tool_use_id: String::new(),
            replay: false,
        });
        assert_eq!(m["kind"], "image");
        assert_eq!(m["url"], "/api/media/att-20260820T153012Z-1a2b3c4d");
    }

    #[test]
    fn media_id_grammar_mirrors_the_brain() {
        assert!(valid_media_id("att-20260820T153012Z-1a2b3c4d"));
        assert!(valid_media_id("gen-20260820T153012Z-deadbeef"));
        assert!(valid_media_id("view-0123456789abcdef"));
        for bad in ["", "../x", "att-20260820T153012Z-1A2B3C4D", "att-20260820T153012Z-1a2b3c4d.png", "x-y", "view-0123"] {
            assert!(!valid_media_id(bad), "{bad}");
        }
    }

    /// An image's bytes are its id's for good, and the console is asked for
    /// them each time all the same: what a browser keeps of one is not
    /// shown again after a lock, a new passphrase or a new token.
    #[test]
    fn media_get_headers_are_nosniff_and_the_console_is_asked_each_time() {
        let meta = brain::MediaRef {
            id: "att-20260820T153012Z-1a2b3c4d".into(),
            media_type: "image/png".into(),
            width: 1,
            height: 1,
            byte_size: 4,
            name: "a \"quoted\".png".into(),
            origin: "attached".into(),
            path: String::new(),
            caption: String::new(),
            tool_use_id: String::new(),
            replay: false,
        };
        let resp = media_response(&meta, vec![1, 2, 3, 4]);
        assert_eq!(resp.status(), StatusCode::OK);
        let h = resp.headers();
        assert_eq!(h.get(header::CONTENT_TYPE).unwrap(), "image/png");
        assert_eq!(h.get(header::CACHE_CONTROL).unwrap(), "private, no-cache");
        assert_eq!(h.get(header::ETAG).unwrap(), "\"att-20260820T153012Z-1a2b3c4d\"");
        assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(h.get(header::CONTENT_DISPOSITION).unwrap(), "inline; filename=\"a quoted.png\"");
        // An unexpected type from the store never becomes an active MIME.
        let mut svg = meta.clone();
        svg.media_type = "image/svg+xml".into();
        let resp = media_response(&svg, vec![]);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "application/octet-stream");
    }

    #[test]
    fn the_largest_upload_fits_a_message_to_the_brain() {
        // Checked when this test is compiled: a limit outside the window
        // stops the build.
        const { assert!(MEDIA_UPLOAD_MAX + 64 * 1024 < embra_common::GRPC_MAX_MESSAGE_BYTES) };
    }

    /// The page asks before it sends, and the terminal's script by a limit
    /// of its own: a file over it, once sent, is refused after its last byte.
    #[test]
    fn the_terminals_script_has_the_uploads_limit() {
        let script = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/assets/embra-term.js")).expect("the script");
        assert!(script.contains(&format!("const UPLOAD_MAX = {} * 1024 * 1024;", MEDIA_UPLOAD_MAX >> 20)), "the same limit");
        assert!(script.contains("if (f.size > UPLOAD_MAX) {"), "asked before the file is sent");
    }

    /// The attach list lives in three places of the UI: the picker's
    /// `accept` (`app::ACCEPT`), the composer's check (`chat.rs`
    /// `ATTACH_EXTENSIONS`) and the terminal's drop handler (`embra-term.js`
    /// `ATTACH_EXT`). A browser leaves the text extensions untyped and types
    /// a document as neither image nor text, so a name missing from one copy
    /// is refused on that surface and taken on the others. The three name
    /// the same extensions, in the same order.
    #[test]
    fn the_three_copies_of_the_attach_list_name_the_same_extensions() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui");
        let read = |rel: &str| {
            std::fs::read_to_string(ui.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
        };
        fn line_with<'a>(src: &'a str, needle: &str) -> &'a str {
            src.lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no line holds {needle}"))
        }
        fn quoted(line: &str) -> Vec<String> {
            line.split('"').skip(1).step_by(2).map(str::to_string).collect()
        }
        let accept = quoted(line_with(&read("src/app.rs"), "pub const ACCEPT: &str"));
        let picker: Vec<String> = accept[0]
            .split(',')
            .filter(|s| s.starts_with('.'))
            .map(str::to_string)
            .collect();
        let composer = quoted(line_with(&read("src/chat.rs"), "const ATTACH_EXTENSIONS: &[&str]"));
        let terminal = quoted(line_with(&read("assets/embra-term.js"), "const ATTACH_EXT = ["));
        assert_eq!(picker, composer, "the picker and the composer");
        assert_eq!(composer, terminal, "the composer and the terminal");
        assert!(composer.iter().any(|e| e == ".jsonl"), "a knowledge dump part attaches");
        // Every extension of a file the brain's readers take, by the content
        // types and the OpenDocument media types they name
        // (`embra-brain/src/media/documents/office.rs`: the macro-enabled
        // twins, the templates and the slide shows among them), and the two
        // it refuses by name: a name the list lacks is skipped by the page.
        for e in [
            ".pdf", ".docx", ".docm", ".dotx", ".dotm", ".xlsx", ".xlsm", ".xltx", ".xltm", ".xlsb", ".xls", ".pptx", ".pptm",
            ".ppsx", ".ppsm", ".potx", ".potm", ".odt", ".ott", ".ods", ".ots", ".odp", ".otp", ".doc", ".ppt",
        ] {
            assert!(composer.iter().any(|c| c == e), "{e} attaches, read or refused by the brain");
        }
    }
}

#[cfg(test)]
mod door_tests {
    use super::*;

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Whatever is sent is read to its end before it is answered, or the
    /// browser is shown a connection that broke in place of the reason. A
    /// client that waits for the go-ahead is answered at once.
    #[tokio::test]
    async fn an_upload_over_the_limit_is_answered_with_the_reason_after_its_last_byte() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let read = std::sync::Arc::new(AtomicUsize::new(0));
        let sends = |frames: usize| {
            let read = read.clone();
            read.store(0, Ordering::SeqCst);
            Body::from_stream(futures_util::stream::iter(0..frames).map(move |_| {
                read.fetch_add(1, Ordering::SeqCst);
                Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![0u8; 1024 * 1024]))
            }))
        };
        let named = |headers: &[(&'static str, &str)]| -> HeaderMap {
            headers.iter().map(|(name, value)| (header::HeaderName::from_static(name), HeaderValue::from_str(value).unwrap())).collect()
        };
        for (headers, frames, taken) in [
            (named(&[]), 20, 20),
            (named(&[("content-length", "20971520")]), 20, 20),
            (named(&[("content-length", "20971520"), ("expect", "100-continue")]), 20, 0),
        ] {
            let (status, why) = whole_upload(&headers, sends(frames)).await.expect_err("over the limit");
            assert_eq!((status, read.load(Ordering::SeqCst)), (StatusCode::PAYLOAD_TOO_LARGE, taken), "{headers:?}");
            assert_eq!(why, "the file is 20.0 MiB, and the chat takes up to 12 MiB");
        }
        assert_eq!(whole_upload(&HeaderMap::new(), sends(12)).await.expect("the limit itself").len(), MEDIA_UPLOAD_MAX);
    }

    /// The door's own checks answer before any RPC — an empty or oversize
    /// upload, a malformed id — and a brain that cannot be reached is a 503
    /// with the reason, never a hang or a panic (#54).
    #[tokio::test]
    async fn the_media_door_checks_before_the_rpc_and_says_when_the_brain_is_away() {
        let (st, _input) = AppState::stub();

        let resp = api_media_put(State(st.clone()), HeaderMap::new(), Body::empty()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(resp).await["error"], "empty upload");

        let resp = api_media_put(State(st.clone()), HeaderMap::new(), Body::from(vec![0u8; MEDIA_UPLOAD_MAX + 1])).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let resp = api_media_get(State(st.clone()), Path("../x".to_string()), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(resp).await["error"], "invalid media id '../x'");

        // An image the browser has: it is told so, with none of its bytes and
        // no question to the brain. Another one's name is none of its.
        let named = |value: &str| HeaderMap::from_iter([(header::IF_NONE_MATCH, HeaderValue::from_str(value).unwrap())]);
        for value in ["\"att-20260820T153012Z-1a2b3c4d\"", "W/\"att-20260820T153012Z-1a2b3c4d\"", "\"view-0123456789abcdef\", \"att-20260820T153012Z-1a2b3c4d\"", "*"] {
            let resp = api_media_get(State(st.clone()), Path("att-20260820T153012Z-1a2b3c4d".to_string()), named(value)).await;
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED, "{value}");
            assert_eq!(resp.headers().get(header::CACHE_CONTROL).unwrap(), "private, no-cache");
            assert_eq!(resp.headers().get(header::ETAG).unwrap(), "\"att-20260820T153012Z-1a2b3c4d\"");
            assert!(axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().is_empty());
        }
        let resp = api_media_get(State(st.clone()), Path("att-20260820T153012Z-1a2b3c4d".to_string()), named("\"view-0123456789abcdef\"")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "the brain is asked for it");

        // Well-formed requests with no apid behind the door.
        let resp = api_media_get(State(st.clone()), Path("att-20260820T153012Z-1a2b3c4d".to_string()), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(body_json(resp).await["error"].as_str().is_some_and(|e| !e.is_empty()));
        let resp = api_media_put(State(st), HeaderMap::new(), Body::from(&b"\x89PNG\r\n"[..])).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
